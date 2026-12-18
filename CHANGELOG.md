# Changelog

All notable changes to bookrack are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); the project
follows [semver](https://semver.org/spec/v2.0.0.html). Each release
section is the source of truth for the GitHub Release notes — the
release workflow extracts the matching section verbatim from this file.

## [Unreleased]

### Added

- **mcp: `translate.fetch_segment` by corpus leaf.** The segment
  package can now be addressed by the `node_id` the read tools report
  for a passage, together with the target language it was planned
  into, instead of only by `segment_id`. The reply is the first
  segment covering that leaf in document order, and a new
  `matching_segments` list names every segment covering it with its
  span and status, so a leaf cut into several segments, or one inside a
  segment spanning several leaves, is fetched one by one rather than
  mistaken for done. A leaf whose section has not been planned into
  that language is refused with the `translate.plan` call that would
  cover it; a leaf a plan excludes or skips, an organizing node, and a
  leaf added after its section was planned each get their own reason.
  The tool still never plans.

- **mcp: the translation memory.** Sealing a segment now embeds its
  source text with the library's embedding model and keeps the sealed
  pair in a memory of its own under the data root, apart from the book
  index. `translate.tm_search` answers from it: sealed segments whose
  source resembles the text, in the same language pair, scored by
  cosine similarity weighted by where the rendering came from, a
  person's above a machine's, confinable to one book. A fetched
  segment package carries the nearest such segments as `tm_hits`,
  itself excluded, and a `tm_status` that says whether the memory was
  consulted, is absent, or was unavailable. The memory is stamped with
  the model, width and row layout that wrote it; a memory built with
  another model is refused by search and seal, and reported as
  unavailable by fetch, until it is rebuilt. A seal needs the embed
  backend, refuses a segment whose source text has drifted from its
  fingerprint, and reports in its receipt whether the memory took the
  row.

- **mcp: `translate.tm_rebuild`.** The translation memory is derived,
  and this is the tool that derives it: from every sealed segment of
  the library, or of one book, it drops the rows, embeds each source
  text again with the library's model, and stamps the memory once
  every row is written. It is the way to index segments sealed before
  the memory existed and the way back after an embedding-model switch.
  A rebuild of one book needs a memory this build already stamped,
  checked before anything is deleted; a rebuild cut short leaves a
  memory without stamps that every read refuses until a whole rebuild
  runs. Segments whose source text has drifted are counted and left
  out. One audit row.

- **mcp: `translate.plan` and `translate.resegment`.** The translation
  store gains its first writes. `translate.plan` turns one book into
  units and segments for a target language: a unit per chapter or
  section that directly holds text, a segment per paragraph, heading,
  footnote or caption, quotations and poems kept whole, formulas, code
  and tables skipped and listed with the reason, and a paragraph past
  the per-script threshold cut at sentence boundaries, where a closing
  quotation mark of any convention stays with the sentence it closes. It
  can be narrowed to one subtree, anchors witness books on the planned units,
  and is idempotent. `translate.resegment` replaces the virgin segments
  of one unit with spans the agent chooses, so adjacent short
  paragraphs can be merged or a long one split differently. Every call
  is one transaction and one audit row, attributed to the MCP caller.

- **mcp: `translate.propose`, `translate.seal` and `translate.import`.**
  A segment is translated in three recorded stages, draft, reflection
  and final, each a `translate.propose` call checked against the
  version the caller fetched, so two writers cannot silently overwrite
  one another. `translate.seal` locks a proposed segment's final text,
  stamping where it came from (derived from the segment's history
  unless stated) and, when a person approved it, attributing the audit
  row to them. `translate.import` fills a unit's empty segments with an
  existing translation in one all-or-nothing batch; the filled
  segments read as review work. Every call leaves one audit row with
  the caller's rationale and token cost.

- **mcp: `translate.glossary_propose`.** The glossary takes proposals
  over MCP in three modes: a new source term with its first rendering,
  made active and primary; a further candidate rendering of a known
  term; and a change of primary rendering, which activates the chosen
  one and leaves the previous one on record. A term already on the same
  key, or an identical rendering already recorded, is named in the
  reply instead of refused, so an agent can resolve the collision
  itself. The reply lists the term's renderings afterwards, and every
  call leaves one audit row.
- **mcp: the translate write tools take the daemon's write mutex.**
  `translate.plan`, `translate.resegment`, `translate.propose`,
  `translate.seal`, `translate.import`, `translate.tm_rebuild`, and
  `translate.glossary_propose` each run inside a write session, as the
  metadata write tools do. While another write holds the mutex the
  tool answers `-32001` with `retryable: true` and creates nothing;
  `translate.seal` and `translate.tm_rebuild` hold it while the embed
  backend answers. A translate write pauses MCP for its duration and
  announces no library. A translate tool naming a library the registry
  does not serve answers `-32010`, and a reference-store failure met
  while resolving a glossary citation takes the code the reference
  tools answer with. The tools answer with their JSON text alone and
  publish no output schema.

- **translate: prompt skeletons and the dispatcher brief.** The crate
  ships four translator skeletons, one per task mode (draft, review)
  and prompt kind (with glossary, clean), and the brief that drives the
  book loop: plan, work the pending units one agent session each, apply
  the review tier at the end of a unit, and stop when the token budget
  for a chapter or the book is spent; the brief states the defaults of
  650,000 tokens per chapter and 2,000,000 per book. The skeletons are
  English, with the ten rules of the prompt contract as fixed headings;
  a translation prompt is written in its target language, so the
  dispatcher's first task for a language is to render them into it
  under the library's data root, where a person may edit the rendering.

- **translate: new crate with the `translate.db` schema.** The
  translation working store arrives as a schema-only foundation:
  seven tables (immutable units, mutable segments, the two-layer
  glossary, witness anchoring, append-only audit, and a key/value
  meta table) with closed-set `CHECK` constraints, in-database
  foreign keys, and soft cross-database references. Opening migrates
  to the baseline revision, verifies the live schema against the
  table specs, and enforces the reader-version stamp. Read and write
  surfaces land in later milestones.

- **translate: read model and pending-work aggregation.** The store
  gains typed readers for units, segments, and witness pointers, the
  server-side task-mode inference (imported text not yet sealed is
  reviewed, everything else drafted), the canonical span fingerprint,
  and a per-book, per-language pending-work listing with totals. A
  read-only open refuses a missing, unmigrated, or newer file instead
  of creating or migrating it, and a probing variant reports a library
  that has never been translated into as having no translation data.

- **translate: glossary hit resolution with injection profiles.**
  A segment's source text is scanned for the glossary terms visible to
  its book (the book's own, the library's, and every authority's, most
  specific scope winning), each hit resolved through the
  `prose` / `default` / `academic` matrix to an injection mode and
  joined to its active and candidate renderings for the target
  language, with the primary choice held apart from the alternatives.
  Matching is case-folded and respects word edges in any non-CJK
  script, so a term does not hit inside a longer or accented word
  while CJK neighbours never block a hit. Hits that the profile does
  not inject are dropped from the package; an unknown profile name is
  refused with the known names listed.

- **mcp: three `translate.*` read tools.** `translate.list_pending`
  lists the units of one book and target language that still carry
  draft or proposed segments, with their pending segment ids and
  totals over the whole book. `translate.fetch_segment` assembles the
  package a translation prompt for one segment needs: the source text
  read from the corpus and checked against the segment's recorded
  fingerprint, neighbouring segments, the texts already recorded,
  witness pointers, the sealed history of the unit, glossary hits
  under the effective injection profile (overridable per call) with
  the reference entries they cite, and whether to use the glossary or
  the clean prompt. `translate.tm_search` fixes the translation-memory
  contract, which the memory entry above fills in. All three open the
  stores read-only per call and never create
  one: a library that has never been translated into reads as having
  no translation data.

- **config: `translate.db` path helper.** The data-root layout gains
  the translation store's canonical location beside the other
  per-library databases; no new environment knob.

- **`bookrack verify` and `bookrack doctor` report derived data whose
  intake is gone.** A removal that ran alongside an ingest of the same
  item could leave its corpus partition, its pipeline-state row, and its
  envelope behind after the intake row was deleted: no listing showed
  them, no removal reached them, and every store still opened, so
  nothing reported them. `verify.run` gains `orphan_corpus_partitions`,
  `orphan_item_states`, and `orphan_envelopes` on each pipeline — the
  intake ids, ascending — with `orphan_scan_error` when a list could not
  be built; `bookrack verify` draws them under an `orphans:` heading and
  exits `1` when any is non-empty. `bookrack doctor` gains an
  `orphaned data` row, a `WARN` naming each side, kind, and id. No
  command removes such data yet. See
  [control-plane.md](docs/control-plane.md).
- **`bookrack find` and `bookrack papers find` take the title as a
  positional argument.** `bookrack find "Sample Title"` is `bookrack
  find --title "Sample Title"`: the two spellings are one filter, and an
  invocation passing both is refused.
- **The control plane's `metadata.reopen` returns a book's review row
  to `pending`.** The paper side's `papers.metadata.reopen` had no book
  counterpart: a book once acknowledged, approved, or rejected could
  not be put back on the review queue. `metadata.reopen` takes
  `{ book, reason?, library }`, the params of `metadata.approve`, and
  answers as the other review writes do; the reason, when given, lands
  on the audit row. It is reached with `bookrack rpc call`; MCP does not
  carry it. See [control-plane.md](docs/control-plane.md).
- **`daemon.methods` lists the host paths each method takes.** Every
  row gains `locations`, an array of `{ key, access }`: the params keys
  through which the caller names a path on the daemon's host, and
  whether the method reads (`read`) or writes (`write`) there. It is
  empty for a method that takes none; seven methods take one —
  `library.create` and `library.fork` the root they write,
  `ingest.submit` and `glean.submit` the files they read, `dryrun` and
  `papers.dryrun` the source they read and the report they write, and
  `diagnose.run` the bundle it writes. `bookrack rpc list` prints the
  keys after each such method, as `(out:write)`. The reference now
  defines `kind`: a `read` opens no write session and opens the
  library's stores read-only, though it may still record its call and
  write its own artifacts; whether a method touches the host's files is
  what `locations` says. See [control-plane.md](docs/control-plane.md).
- **`bookrack init --name <name>` names the library it creates.**
  Without it the library takes the data root's directory name, which an
  interactive run offers on Enter. A library name is a letter or a
  digit followed by letters, digits, `-`, `_`, and `.` (any Unicode
  letter or digit counts), so a command naming it runs as typed; `init`
  refuses any other name, and one the registry already gives to another
  root, with exit `2` and `--name` in the hint. The closing screen
  reads `Registered "<name>" in <registry>`, and the first steps it
  prints name that library.
- **`library.create` creates a library on a running daemon.** A
  control-plane write taking `name`, an absolute `root`, and an optional
  `index_profile`. It judges the root, the name, and the profile the way
  `bookrack init` does, before anything is written, and refuses with
  `-32602` and the next step; then it creates the skeleton and the
  identity manifest, registers the library in the registry the daemon
  reads, and mounts it. The reply carries `name`, `data_dir`, `uuid`,
  `registry`, and `mounted`; a mount that fails leaves the library
  created and registered, with `mounted: false` and the `reason` the
  mount gave, which a call naming the library reads too. A write that
  fails takes back what the call wrote. No MCP tool is added. See
  [control-plane.md](docs/control-plane.md).
- **`bookrack init` with a daemon running creates the library through
  it.** The wizard sends `library.create` once its checks and its smoke
  run pass, so the library is served before the wizard closes; with no
  daemon running it creates the library itself, as before, and the
  library mounts at the next start. The closing screen says which —
  `The running daemon serves it now.` or `The daemon is not running; it
  serves the library once started.` — and with a daemon running, its
  next steps start from the first ingest instead of `bookrack run`. The
  close of a library beside the binary registered by the wizard reads
  the same way.
- **`libraries add --repoint` moves a registered library to a new
  root.** `bookrack libraries add <name> <path> --repoint` points the
  entry `<name>` at `<path>` when the root's identity manifest records
  the uuid the entry caches. Only the entry's data root changes, with
  `mount_at_start` when `--mount-at-start` or `--no-mount-at-start`
  names it; every other field, and every key this build does not know,
  stays. A name the registry does not carry, an entry that caches no
  uuid, a root with no manifest, and one recording another uuid are each
  refused with exit `2` and the condition that does not hold, and so is
  a library a running daemon serves, with `libraries unmount` in the
  hint. Answering `move` to a uuid clash moves the entry the same way.
- **`libraries add --mount` asks a running daemon to serve what it
  registered.** With a daemon running, the library is mounted once the
  entry is written, and the command says `the running daemon serves it
  now`; with none, it says when the library is served — at the next
  start, or through `libraries mount` when `mount_at_start` is off. A
  mount the daemon refuses leaves the library registered and exits with
  the daemon's refusal.
- **`bookrack libraries reissue <name>` writes a lost identity manifest
  back.** For a data root that still holds the library's data and no
  longer carries `bookrack-library.toml`: the manifest is rewritten from
  the registry entry — the uuid it caches, so the library keeps its
  identity, with its kind, description, creation time, and index
  profile — and the entry caches what the manifest now records. An
  entry that caches no uuid gets a new one, asked first unless `--yes`;
  a creation time it does not cache is the first intake's; a profile it
  does not cache is read off the stored vectors, and the command is
  refused with `--index-profile <name>` in the hint when that does not
  settle one. On a root that carries its manifest, `--index-profile`
  names back a profile the manifest lost, when the stored vectors match
  it; anything else is refused. Runs with no daemon in between, under
  the root's lock; a library a running daemon serves, a root holding no
  library data, and a read-only root are refused with exit `2`. See
  [operating.md](docs/operating.md), *A library whose manifest is gone*.
- **A registry entry carries `mount_at_start`.** `bookrack libraries
  add` and `libraries register` take `--no-mount-at-start`, which writes
  `mount_at_start = false` on the entry, and `--mount-at-start`, which
  removes it; an entry without the key reads as `true`. Running either
  command again on the entry with neither flag, and every other registry
  write, keeps the entry's value. `libraries list` shows a
  `mount_at_start` column, and `--json` carries the field on every
  entry. A daemon started with no library named mounts the entries
  whose `mount_at_start` is on.
- **`bookrack setup` installs the native components this build
  manages.** `bookrack setup pdfium` and `bookrack setup reranker`
  download, verify, and place the pinned PDFium library and the pinned
  llama-server and reranker model; `bookrack setup` alone lists each
  component and whether it is installed (`--json` for a machine-readable
  listing). `setup pdfium` downloads nothing when the library is already
  installed. `setup pdfium --from <ARCHIVE>` installs from a local copy
  of the pinned release archive, for a host with no network: the archive
  passes the same checksum, and one that fails it is refused with
  nothing written. The command needs no library and no daemon.
- **`daemon.config` reports the configuration a running daemon uses.**
  A read-only control-plane method returning the process-scoped knob
  rows as the daemon resolved them at start, the library-scoped rows of
  each mounted library as resolved when it was mounted, the retired and
  unread variables its environment carried, the libraries mounted at
  start, and whether the queue is paused. A library's rows change only
  when it is unmounted and mounted again. See
  [control-plane.md](docs/control-plane.md).
- **`BOOKRACK_RERANKER_CTX` and `BOOKRACK_RERANKER_THREADS`** set the
  context size and thread count of the rerank server the daemon
  supervises. Each takes a positive integer; anything else reads as
  unset.
- **A daemon reports its identity on every surface that names it.**
  `daemon.version`, `daemon.status`, the `daemon.version` event
  snapshot, and the MCP `session.info` tool carry the same six fields
  with the same values: `instance_id`, `version`, `pid`, `runtime_dir`,
  `control_sock`, `started_at`. `instance_id` is a UUIDv7 drawn at
  start, so a restart is told apart from the daemon it replaced even on
  the same pid. Every field these surfaces already carried is
  unchanged. `bookrack status` shows `daemon.instance_id` and
  `daemon.runtime_dir`, and asks the daemon one question fewer to draw
  its card.
- **`bookrack ingest --rule <RULE>` ingests a book kept as plain-text
  files.** A rule file, written in TOML and kept beside the text, names
  the member files, says how they are cut into units — one per file, at
  a marker line, or all as one — and where headings and the
  bibliographic fields come from. The book is listed with the format
  `rule-text`, and its page count is the number of units. The rule is
  checked when it is submitted: one that does not parse, or matches no
  file, is refused with exit `2`, naming the key and its line, and
  nothing is queued. Submitting a rule again skips a book whose text and
  rule are unchanged, and runs it again on the same id when the rule
  changed what it produces. [operating.md](docs/operating.md) describes
  the format. On the control plane the rule is a second form of
  `ingest.submit`, taking `rule`, `source` and `allow_partial`.
- **`--source <PDF>` brings in the text of a scan.** With `--rule`, it
  names a scan the library holds as waiting for text. Each unit of the
  rule stands for a page of the PDF; the job fails when a page has no
  unit, unless `--allow-partial` accepts the text with pages missing,
  and a unit numbered past the last page is refused either way. The
  book is recorded as derived from the scan.
- **`ingest --rule <RULE> --dry-run` previews a rule without a
  daemon.** It reads the members in the calling process and reports the
  units and their numbering, the title, the counts of blocks,
  table-of-contents entries and chunks, and the audit verdict, as text
  or with `--json`. It queues nothing and writes nothing, and needs no
  library.
- **`bookrack find --scope book --awaiting-text` lists the scans still
  without text.** A row carries the page count and the reason the text
  layer was rejected, and under `--json` an `awaiting_text` object with
  the path to read the scan from and its SHA-256. A scan leaves the list
  once a book derived from it is in the library; `--status needs_ocr`
  still lists it. `library.find_books` takes the same filter as
  `awaiting_text`, on the control plane and as an MCP tool argument.
- **A running daemon reports its open file descriptors against its
  limit.** `daemon.status` carries an `fds` object with the open count,
  the soft limit (`null` for none), and a `pressure` that reads `high`
  once the count reaches 75% of the limit. `bookrack doctor`, answered
  by a daemon, prints the count on its `fd limit` row
  (`412 of 8192 open`) and warns at the same share; the `bookrack
  status` card prints it on a `daemon.fds` row and, at high pressure,
  turns its hint to a restart. Descriptors can
  accumulate across a long session of ingests into a library with a
  vector index; restarting the daemon releases them. See
  [control-plane.md](docs/control-plane.md).

- **`reference.overlay_set` is a control-plane method.** It layers a
  user edit on one reference entry and takes the params the MCP tool of
  the same name takes — `library`, `book_slug`, `entry_key`, `overlay`,
  `reason` — answering with the same receipt. `library` is required,
  as it is for the tool. An overlay key outside the property catalog is
  `-32602`, judged before the write mutex is asked for; while another
  write holds the mutex the call answers `-32001`. An edit that lands
  announces `library.changed`. See
  [control-plane.md](docs/control-plane.md).
- **MCP tools whose answer is always an object publish an output
  schema and answer with structured content.** Twenty-seven tools, the
  four session tools among them, list an `outputSchema` in `tools/list`
  and carry their answer as `structuredContent` beside the text block,
  which is unchanged. A tool whose answer may be `null` carries
  structured content only when it found the item, and publishes no
  schema; the searches and the trails answer with the text alone. See
  [control-plane.md](docs/control-plane.md).

### Changed

- **`papers.metadata.reaudit` answers busy while a glean runs on the
  library.** It used to take the daemon's write mutex and then wait for
  the running glean to end, which paused MCP and refused every other
  write for as long as the glean took. It now answers `-32001` with
  `retryable: true` at once, holding nothing and pausing nothing, and
  runs once the glean has ended; `bookrack papers metadata reaudit`
  exits `4`. See [control-plane.md](docs/control-plane.md).
- **An id that names no item is refused in one wording, with a hint
  that lists the side's items.** A control-plane method or MCP tool
  that refuses a book or paper id the catalog does not hold answers
  `no intake registered for id <n>`, where the book pipelines said
  `no intake with id <n>`, the paper pipelines `unknown intake: <n>`,
  and `remove` and `papers.remove` `no intake registered for book <n>`.
  The hint is `bookrack list --scope book --library <name>` or
  `--scope paper`, by the side the call addressed; only the removals
  had a hint before, and it listed both sides. An unknown `sha` on a
  removal takes the same hint. A paper removal whose target moved
  since its dry run answers `plan target for paper <n> …`, and a
  contributor row a paper does not own
  `no contributor row <m> on paper <n>`; both said `book`.
- **A registry names no default library — breaking.** A registry's
  `default = "<name>"` selects nothing any more: a command that acts on
  one library and names none is refused, whatever the key says. The
  commands that act on one library in the calling process are refused
  the way the daemon-routed ones are — `runs`, `retrieval`, `distill
  build`, `verify` and `list`, `index-profile current` and `apply`
  (`--dry-run` included), and the `doctor` repairs
  `--close-abandoned-runs` and `--rename-envelopes` — with exit `2`,
  `this command names no library`, and `--library` in the hint, before
  anything is installed or a daemon is probed. `ingest --rule --dry-run`
  and `distill lint` still run without one, and `doctor` and `config
  effective` report on the process, as before. Every reader of the
  registry reports the key as one it ignores: `libraries list` on
  stderr, `config effective` in a new `registry_notices` section (always
  present in `--json`, as `kind`, `key`, `help`), `bookrack doctor` in a
  `registry` warning row, and the daemon in its log when it starts.
  Every registry write keeps the key as written, for an older build that
  shares the file, and `libraries remove` drops one that names the
  removed entry. `libraries add`, `register`, `fork`, and `bookrack
  init` no longer make the first library the default, and `libraries
  scan --register` no longer asks for one. Two
  entries on one root are claimed in name order at start, where the
  default used to claim its root first (`docs/UPGRADE.md`, *A registry
  names no default library*).
- **The backup directory is settled when a library is resolved.**
  `BOOKRACK_BACKUP_DIR` is read once, as the library is resolved — by
  the daemon at mount, by an offline command at its start — instead of
  at every snapshot, so the `backup_dir` row of `config effective` and
  `daemon.config` is the value the snapshots use; its `read_at` reads
  `during_resolution`.
- **A hint that gives a command acting on one library names the
  library.** Where the message knows the library, it is the library's
  own name; where it does not, `--library <name>`. A hint pointing at a
  command by name alone is unchanged.
- **Every library-level call names its library — breaking.** A control
  plane method or MCP tool that acts on one library requires it —
  `library`, or `name` for the control plane's `library.info` — and a
  call whose params lack it, carry `null`, or carry an empty string is
  answered `-32602`, `this call names no library`, the mounted libraries
  in the hint, before the method runs. One mounted library is no
  exception. Each library
  tool's input schema lists `library` as required. A CLI command that
  acts on one library is refused without `--library` in the same terms,
  exit `2`, before it connects, asks for a confirmation, or subscribes
  to events, so the refusal comes whether or not a daemon is running;
  `libraries info` takes `--name` too. `doctor.gather` is the one
  method whose library is optional: named, it reports that library;
  unnamed, the process alone. `daemon.methods` lists its selection as
  `optional`. The first-run steps, the wizard's closing screen, and the
  examples in `--help` name the library (`docs/UPGRADE.md`, *Every
  library-level call names its library*).
- **`bookrack init` offers to register a library already beside the
  binary.** When the `bookrack-data/` directory next to the binary
  carries an identity manifest, the interactive wizard offers to
  register it under the name the manifest carries; accepting writes the
  registry entry, asks a running daemon to mount it, and ends the
  wizard, with no probe, smoke run, or new library. A name that already
  registers another root, or an identity the registry records under
  another name, is refused with exit `2` and the command that resolves
  it, and the registry is left as it was. Declining goes on to the root
  question, and the directory is no longer its default. A run with
  `--non-interactive` or `--data-dir` is never offered the registration.
- **`libraries add`, `libraries register`, and `libraries fork` hold a
  name to the library-name rule `bookrack init` keeps.** A name that
  breaks it — given, or taken from the root's manifest or its directory
  — is refused with exit `2`, the rule in the detail, and a way to name
  the library in the hint, before a manifest or an entry is written;
  `libraries scan --register` skips such a root with a warning, and the
  wizard's registration of a library beside the binary refuses one with
  `libraries register --name` in the hint. `libraries fork` used to
  refuse only a blank name. An entry an earlier build wrote under such
  a name still reads, and `libraries add` or `register` run at its own
  root updates it.
- **`libraries add` no longer rewrites an entry that names another root
  — breaking.** A name the registry gives to another root is refused
  whether it is given (`add <name>`, `register --name`) or derived from
  the root, where only a derived name used to be. A root carrying the
  uuid the entry caches is a uuid clash, offered as a move (`libraries
  add <name> <path> --repoint`) or a copy registered under another name
  with `--new-uuid`; any other root — another uuid, or none on either
  side to compare — is refused with exit `2` and `the name "<name>"
  already registers another library`, before a manifest is written. A
  script that moved a library with `libraries add <name> <new path>`
  adds `--repoint` (`docs/UPGRADE.md`, *A moved library is
  repointed*). `--new-uuid` under a taken name is refused before
  the root's manifest is re-minted. The commands a uuid clash prints
  take the form of the verb that was run, and run as printed; a root
  the registry already records under another name is refused as
  already registered, with no offer to re-mint its identity.
- **A registered root reached by another path is the library registered
  there.** `libraries add` and `register` compare roots as the daemon
  does, through symlinks and mount aliases: another spelling of a
  registered root updates that entry in place and keeps the path it
  records, where a derived name used to be refused as taken.
- **What `libraries add`, `register`, and `remove` say about a running
  daemon follows what it serves.** `add` and `register` name `libraries
  mount` only when a running daemon does not serve the library, and
  `remove` says a daemon keeps serving it only when one does; with no
  daemon running, neither says anything about one.
- **A hint that points a moved library at its new root gives
  `--repoint`.** The reasons for a library whose root is not a
  directory, the wizard's refusal of a library beside the binary whose
  identity is registered, and `doctor`'s note on a root inside the
  application bundle name `libraries add <name> <path> --repoint`.
- **A root that has lost its identity manifest is told apart from a
  volume that is not connected.** A registered root with no manifest is
  judged by what else it holds. With no library data — no `catalog.db`
  and no `papers_catalog.db` — it is refused as before, its hint now
  only to reconnect the volume; holding library data, it is refused as
  `its identity manifest is missing`, with `bookrack libraries reissue
  <name>` in the hint. The daemon, `libraries mount`, the commands that
  write to a library with no daemon, and `doctor`'s registry rows all
  judge it so. A library's name is double-quoted in all three identity
  refusals.
- **An entry's cached uuid no longer decides whether a root with no
  manifest is checked — breaking.** An entry caching no uuid over a
  writable root with no manifest used to be served as it was, an empty
  root as an empty library; it is now judged like any other. A root
  holding library data and no manifest that the process cannot write —
  a read-only volume registered without one — passes the identity
  check whether or not the entry caches a uuid, where a cached uuid used
  to refuse it, and `doctor --library <name>` reports it with an
  `identity: unverified` row.
- **A library that lost its index-profile reference is refused as
  such.** A library whose manifest and registry entry name no profile,
  and whose stored vectors were built with another model or width than
  a library with none embeds at, is refused naming the profiles that
  match the vectors and `bookrack libraries reissue <name>
  --index-profile <profile>`, where it used to be refused as a stamp
  mismatch pointing at a rebuild. A default library behind on a chunk
  or normalize stamp is a stamp mismatch as before.
- **A root registered under another name is refused by every registry
  writer.** `libraries add` and `register` refuse it with or without
  `--new-uuid`, which used to re-mint the registered library's
  identity; `libraries scan --register` skips it as `already registered
  as '<name>'`; and the setup wizard refuses to register a library
  beside the binary that is registered under another name, naming it,
  where it used to offer `--repoint` and `--new-uuid`.
- **`bookrack init` refuses a root it cannot create a library at
  before it probes anything.** A root carrying an identity manifest,
  readable or not, or the catalog of either side (`catalog.db`,
  `papers_catalog.db`) is refused with `bookrack libraries register
  <root>` in the hint, and a root a registry entry already names, under
  any name, with `libraries remove` in the hint. These refusals and the
  name refusals exit `2` once the data root and the name are settled,
  before the PDFium step, and leave the root and the registry as they
  were; the same judgement runs again just before the writes. A root
  that already carried a manifest used to keep it and be registered as
  `default`, a root holding only a papers catalog was taken as new, and
  the name `default` was overwritten whatever root it named. A host
  where neither `BOOKRACK_REGISTRY` nor the platform config directory
  names a registry is refused before the first question, where `init`
  used to create the library and then warn that it was not registered.
- **Each library takes its own reranker backend when it mounts.** The
  daemon brought up one reranker stage for the whole mounted set, from
  the registry default's profile: a library whose profile declared
  another stage was skipped, and a reranker that could not start
  refused the whole start. A library whose profile declares a reranker
  now takes its backend when it is mounted, at start or through
  `library.mount`, and gives it back when it is unmounted; one whose
  backend cannot be had is skipped with the reason and the daemon
  serves the rest. The reason reads `cannot mount library "<name>"`
  when the model or `llama-server` is not installed, with `bookrack
  setup reranker` in the hint, or when the supervised server serves
  another model, with the library holding it in the hint; it reads
  `could not mount library "<name>"`, retryable, when the backend does
  not come up or the operator's server does not answer. Libraries with
  and without a reranker are served together, libraries declaring one
  model share its server, and each is reranked to its own profile's
  window. The supervised `llama-server` starts when the first library
  declaring its model mounts and stops once the last is unmounted, and
  it serves one model at a time. `library.unmount` replies once the
  library's hold on its backend is given back. `bookrack doctor`,
  answered by a daemon, reports the server serving the library's model.
- **A daemon starts with the libraries marked to mount, or with
  none.** `bookrack run` with no library named mounts every registry
  entry whose `mount_at_start` is on, and `bookrack --library <name>
  run` mounts that library alone; each registered library a start
  leaves out is listed as not mounted, reading `this start mounted only
  "<name>"` or `mount_at_start is off for "<name>"` with `bookrack
  libraries mount <name>` as its hint, and a queued job against it is
  failed with that reason. No library stops a start any more: a start
  whose every library fails, or whose registry lists none, comes up
  serving none, each failed library on the record with its reason and
  the mount, and when nothing is registered the line after the ready
  line says how to add a library. Two starts are refused instead, in
  three parts at exit `2`: one whose registry file cannot be read, and
  one naming a library the registry does not carry — both exited `1`
  with a bare error chain. With no registry file, `bookrack run` offers
  the setup wizard only on a terminal, then starts whatever the answer;
  off a terminal it used to exit `1`. Any library unmounts now, the one
  the daemon was started with and the last one included, which leaves
  the daemon serving none. A queued job that names no library, written
  by a build before jobs carried one, is failed at start with `this job
  names no library; submit it again with --library <name>` instead of
  being routed to the registry default.
- **`bookrack status` reports the libraries a daemon serves, not one
  library.** The card lists every served library under
  `library.served`, a single one included, beside the libraries it does
  not serve; a daemon serving none
  shows `(none)`, with `libraries register` and `libraries mount` in
  the hint. A daemon too old to report the served set gets a card
  without the `library` section and a hint naming both versions.
- **`bookrack doctor` and `config effective` report on the process
  when no library is named.** With no `--library`, `doctor` used to
  fail on
  a `data root (none configured)` row and judge the embed model of a
  library nobody chose. It now leaves out every library-level row — the
  data root and its stores, `config.toml`, open runs, free disk, the
  embed model — and reports the process and the registry: the Ollama row
  says only whether the address answers, and warns rather than fails
  when it does not. A registry that does not exist yet, or lists no
  library, is one `OK` row naming `bookrack init`. The report exits `0`
  unless a process row fails. The `retired variables` row now appears
  whether or not a library resolved. `config effective` prints its
  report with no problem at its head, a `data_dir` row noted `no library
  named`, and exits `0`; a library that is named and does not resolve
  is still exit `2`.
- **The `library.show_metadata_report` and
  `library.show_paper_metadata_report` reports grade under the
  library's overlays, on both surfaces.** The book report graded
  against the shipped audit profile and data lists on the control plane
  and over MCP, and the paper report did over MCP, while the re-audits
  store under the library's `audit-rules/` overlays, so a report could
  show a flag the re-audit it recommends would not store. Both now read
  the overlays when the call arrives. The MCP
  `library.show_paper_metadata_report` tool takes the optional
  `audit_profile` the control-plane method takes.
- **An MCP tool answers a `library` it cannot serve with `-32010`.** A
  name the registry does not carry, a library bring-up skipped, and an
  unnamed call the registry cannot route were `-32602` over MCP and
  `-32010` on the control plane; both surfaces now answer `-32010`, with
  the same message and hint.
- **An MCP tool refuses params that do not fit its schema with
  `-32602`.** Such a call was answered with a tool result flagged as an
  error, its text `failed to deserialize parameters: ...`; it is now a
  JSON-RPC error worded as the control plane words the same refusal,
  `invalid <tool> params: ...`.
- **The MCP pending-review tools no longer list filters they ignore.**
  `library.list_pending_reviews` and `library.list_paper_pending_reviews`
  listed `title_substring`, `confidence_in`, and `review_status_in` in
  their schemas and never applied them; they now list `limit`, `offset`,
  and `library` alone.
- **`config fixed` lists `mcp.queue_status_recent` under `runtime`.**
  The MCP session tools' bodies live in the daemon's runtime, which owns
  the cap on the recent jobs `session.queue_status` returns; the value
  is unchanged.
- **The `reference.overlay_set` MCP tool takes the daemon's write
  mutex.** While another write holds it, the tool answers `-32001` with
  `retryable: true` and writes nothing, instead of writing alongside it.
  Its arguments are still judged first, so a malformed overlay is
  `-32602` whatever else is running. Like a control-plane write, it
  pauses MCP for its duration and announces `library.changed` once the
  overlay is on disk. Each call now leaves a row in the tool-call log,
  as the other write tools do, attributed to `mcp`.
- **The MCP `library.metadata.*` write tools take the daemon's write
  mutex.** While another write holds it — a control-plane write or
  another write tool — the tool answers `-32001` with `retryable: true`
  and writes nothing, instead of writing alongside it. A write that lands pauses
  MCP for its duration and announces `library.changed` for its
  library, as a control-plane write does.
- **Calls over the control socket are recorded as the control
  plane's.** The audit rows a control-plane write leaves, and the
  `actor_detail` its reply reports, carry `control_plane` instead of
  `cli`, and each control-plane call's row in the tool-call log carries
  `source = control_plane`. Rows an earlier build wrote keep `cli` and
  are read back as written. See [UPGRADE.md](docs/UPGRADE.md).
- **A busy refusal says it is retryable.** The `-32001` a write gets
  while another holds the write mutex carries `retryable: true` in
  `data`, with a detail and a hint, instead of a bare message. The CLI
  stacks the detail and the hint under the summary on stderr, and its
  `--json` error object carries them with `retryable: true`.
- **`library.fork` announces the clone it mounted.** Beside the source
  library, the fork now publishes `library.changed` for the clone when
  it is served on the same call, so a subscriber sees the library set
  grow without waiting for something else to change.
- **A queue job announces the library it worked on.** The queue worker
  publishes `library.changed` for a job's library once it settles the
  job, whatever the outcome, ahead of the `queue.tick` that closes it,
  so a subscriber refreshes after an ingest or a glean as it does after
  a control-plane write. The announcement does not pause MCP. A job
  cancelled while still pending announces nothing.
- **`bookrack doctor` names a PDFium library a build before 0.14.0 left
  behind.** Those builds installed the library file directly under
  `<platform data dir>/bookrack/pdfium/`, where no later build looks.
  While that file is there, the `PDFium library` row says what it is
  and that it can be deleted once no such build is left — the file
  alone, not the directory.
- **`config effective` shows what a running daemon is using.** The
  command reported what the calling shell would resolve, which is not
  what a daemon started elsewhere, or earlier, runs under. With a daemon
  running, the table now shows the daemon's values under a line naming
  its pid and version; a row this shell would resolve differently adds
  a `from this shell a restart would resolve …` line; a row the daemon
  does not report is marked `(this shell)`; and a closing section shows
  the libraries mounted at start and now, and whether the queue is
  paused. With no daemon a first line says so. In `--json`, `rows` are
  unchanged — still this shell's — and a new `daemon` object carries
  the daemon's rows, each mounted library's rows, and the `differences`
  between the two. A daemon from before 0.15 is reported as reachable
  with no snapshot. The command still needs no daemon and exits the
  same either way; `--library` selects what this shell resolves and is
  not sent to the daemon.
- **Where the backends are is the machine's setting; a library's
  search preferences are its own.** The Ollama endpoint and the
  reranker deployment are resolved once, from the daemon's environment,
  and are the same for every library it serves. `search.top_k` and
  `search.weak_threshold` are read from the library's `config.toml`
  alone. In `config knobs` and `config effective`, `ollama_url` and
  `reranker.url` now have reach `machine`, `reranker.ctx` and
  `reranker.threads` reach `process`, and all four no longer carry a
  `scope_instance`; these four and the four `embed.*` pacing rows are
  `read_at: before_resolution`; none of them lists a `file` layer, and
  the two `search.*` rows list no environment layer. `libraries config`
  accepts `search.top_k`, `search.weak_threshold`, and `index_profile`,
  and no longer notes that a variable overrides a value it wrote.
- **`bookrack init` writes no `config.toml`.** The file's one key was
  `ollama_url`. A new library has none and runs on the defaults.
- **The registry and a library's manifest keep what another build
  wrote.** A `kind` this build does not know used to make the whole
  registry unreadable, and the manifest of that library with it; it is
  now carried as its token and shown as written by `libraries list`.
  Rewriting a registry entry — refreshing its cached `index_profile`,
  re-adding a name — updates the fields this build knows and leaves any
  other key of the entry in place. Setting or clearing a manifest's
  `index_profile`, and regenerating its uuid, edit that one key and
  leave the rest of the file, comments and key order included, as it
  was. `--kind` on the command line still takes only `prod`, `test`,
  and `scratch`.
- **A `config.toml` key this build does not resolve is reported, not
  refused.** A library whose `config.toml` carries a retired key
  (`embed_model`, `index_profile`, `mcp_addr`, `log_directive`) or a key
  this build does not know used to fail every command that resolved its
  data root, and a daemon skipped it at start. It now opens: the key is
  ignored, `bookrack doctor` warns in a new `config.toml` row naming
  each such key and the way out, `bookrack config effective` lists them
  in a `config_notices` section (always present in `--json`, as `kind`,
  `key`, `help`), `libraries config <name>` annotates each on stderr,
  and `libraries config <name> --json` carries them in a `notices`
  array beside the keys. A notice never carries the value the key was
  set to. Writing is as strict as before: an unknown key cannot be set
  or unset, and a retired key can only be unset. A known key holding a
  value of the wrong type is still an error. `--unset` now also removes
  a key written inside an inline table.
- **Catalog schema 18 keys an intake row by item kind and source
  hash.** The migration runs when the library is mounted, after the
  usual snapshot; `intake_id` values are kept. An earlier release
  cannot open a migrated catalog.
- **A catalog holding rows of the OCR intake path is refused.** A
  catalog below schema 18 with a row written by `bookrack intake ocr`
  is not migrated and not changed: every open names the retired labels
  it found with their row counts. The daemon skips such a library at
  bring-up, a daemon started on it alone exits `2`, and the hint names
  `bookrack libraries remove <name> --purge`, since nothing repairs
  the catalog in place. [UPGRADE.md](docs/UPGRADE.md) gives the two
  ways forward.
- **The queue document moves to schema 10, and a job row holds its
  operation under `op`.** `path`, `force` and `audit_profile` moved
  from the row into `op`, beside an `input` that says whether the path
  is a source file or a rule file; `hold_for_metadata` is not part of
  it. Beside `ingest`, `op` can name a maintenance operation on a
  library's derived layers, which reads no file, and a finished
  maintenance job carries `result`. `queue.list` and `bookrack queue
  list --json` report the row in that shape. An earlier document is
  converted as it loads. A job
  queued by `bookrack intake ocr` that had not finished loads as
  `failed`, with a hint naming `bookrack ingest --rule`, and so does a
  pending or running job queued with the metadata hold, with a hint
  naming `bookrack queue retry`. An earlier release refuses a schema 10
  document.
- **The diagnose bundle manifest moves to schema 8**, because
  `queue/queue.json` inside it carries the schema 10 rows.
- **The vector writes, the corpus rebuilds, the stamps reconciles, and
  the removals run on the queue worker, one job at a time with the
  ingests and gleans.** `vectors rebuild`, `vectors reembed`,
  `vectors reset`, `vectors drop`, `corpus rebuild`,
  `stamps reconcile`, `remove`, and their `papers` peers ran on the
  control-plane call, beside whatever job the worker was running: a
  re-embed of a book whose forced ingest was running could store its
  chunks twice, a reset sent while an ingest embedded could fail both
  and leave the index without its build stamps, and a removal sent
  while its item was being ingested could leave the item's corpus
  nodes and vectors behind with no intake. Each now queues a
  maintenance job at normal priority and runs when its turn comes; a
  removal also holds the write mutex while it runs, so a curation
  write sent then answers busy rather than leaving catalog rows of an
  item that no longer exists. The control-plane methods answer
  `{ job_ids: [id], library }` at once; the job's `result` is the
  report they used to answer with, and a failed job's row carries the
  error they would have answered with, in `problem` and the new
  `error_code`. The commands wait for the job and print what they
  printed before, and fail with the same exit code. While the queue is
  paused the methods are refused with `-32018`, and `index-profile
  apply` is refused before it writes the declaration; on a busy queue
  its note says where its actions queue, where it said they ran
  alongside the jobs.
  `papers.metadata.reaudit` answers busy while a paper maintenance
  job runs, as while a glean runs. A search after one of these jobs reads
  the store it left without a restart, unless a reset moved it to
  another model. See [control-plane.md](docs/control-plane.md).
- **A maintenance job the daemon was running when it stopped is not
  run again on its own.** At the next start the queue worker marks it
  `failed`, where a running ingest goes back to `pending`: a
  maintenance job may have stopped halfway through dropping or
  rewriting a store. The hint names the step that finishes the work —
  a fresh `vectors reset` on that side, a fresh `remove` of the same
  item, or `bookrack queue retry --job <id>` for the rest.
- **`bookrack queue retry` without `--job` leaves maintenance jobs as
  they are.** They are listed as held, apart from the rows held for a
  library that is not mounted, with the retry by id that runs each;
  `queue.retry` gives each held row a `reason`, `maintenance` or
  `library_not_mounted`. A maintenance job failed at bring-up because
  its library was not mounted names that retry in its hint.
- **A queue row names what its job works on.** `bookrack queue list`
  heads its last column `target`, the source file name of an ingest
  or the method a maintenance job runs, and the rows of MCP
  `session.queue_status` carry `op`, the operation's name.
- **A dependency's source location is shown as the dependency printed
  it.** A LanceDB error names the source file it was raised in by its
  absolute path on the machine that built the binary. Since 0.13.0
  that path was rewritten crate-relative in control-plane and MCP error
  replies, in the failure text and `problem` of queue jobs, in
  `logs.tail` and the `log` event, and in the catalog's error columns
  as they were read. The rewriting is removed: those surfaces carry
  the text unchanged. `bookrack diagnose` is the one place paths are
  redacted, and its rules are unchanged.
- **Reading a catalog that is behind this build names the versions.**
  A read never migrates. A `catalog.db` or `papers_catalog.db` whose
  schema is older than the build used to be refused as a table-shape
  mismatch; it is now refused as `catalog schema is behind this build`,
  with the version found and the version this build reads, and the
  control plane answers `-32018` with a hint to start the daemon, whose
  mount backs the catalog up and migrates it. A catalog one revision
  behind whose tables happened to match was read; it is refused too. A
  directory sitting where the catalog file belongs is an error rather
  than "no catalog yet".
- **A store this build cannot serve is reported in three parts when no
  daemon is in between.** A command that opens a store itself, such as
  `runs`, `retrieval`, or `doctor`'s offline fallback, and finds a
  schema or stamp from another build prints the summary, the detail,
  and the hint the daemon would send, and exits `2`. It used to print a
  debug cause chain and exit `1`. Every other failure keeps its chain.
- **`corpus.db` is checked against its table declarations on every
  write open.** The check ran in debug builds only. The schema stamp
  and the reader stamp are now compared before any table is created, so
  a corpus left by another build is refused with the rebuild hint
  before this build's tables and indexes reach it.
- **`bookrack config fixed` lists the backup retention as
  `db.backups_kept`**, formerly `catalog.backups_kept`. The value is
  unchanged.
- **`vectors rebuild` and `vectors drop` refuse a library whose vector
  table is missing.** When the corpus records a vector dimension and
  the table is not on disk, the two commands and their `papers`
  counterparts used to create an empty table and go on. They now
  create nothing and answer `-32018` (exit `2`) with a hint naming
  `vectors reset`. A library with nothing ingested is still answered
  `-32602`, and no longer gets a `corpus.db` created for the answer.

- **`reference.db` moves to schema 2 and is migrated when its library
  is mounted, after a snapshot.** The new revision adds the
  reader-version stamp the other stores carry. A store an earlier
  release wrote is brought forward by mounting the library, by
  `distill build`, or by the `reference.overlay_set` tool; each writes
  `reference-<timestamp>-from-v1.bak` into the backup directory first,
  because the overlay edits cannot be rebuilt. A read never migrates:
  `distill list` and `distill verify` answer a store that is behind
  with `reference.db schema is behind this build`, both versions and a
  hint, and exit `2`. An earlier release cannot open a migrated store;
  [UPGRADE.md](docs/UPGRADE.md) describes the way back.
- **A `reference.db` this build cannot serve keeps its library from
  mounting.** A store from a newer schema, or stamped for a newer
  reader, used to leave the library mounted and fail only the
  reference reads. The library is now skipped at bring-up, and
  `libraries mount` answers `-32018` with the build to run, as for a
  catalog in the same state. `reference.lookup` and
  `reference.overlay_set` answer a store stamped for a newer reader
  with `-32018` as well.
- **`reference.db` is checked against its table declarations on every
  open.** The book registry, the overlay table and the new meta table
  are verified; the entry table is not, because each book's
  `[[indexes]]` grow it.
- **A diagnostic bundle redacts more ideographs.** The scrubber hashed
  runs of the common CJK Unified Ideographs, kana, and Hangul
  syllables, and let the compatibility ideographs and the
  supplementary-plane extensions (B through F) through as written. It
  now hashes those too.
- **The paper audit counts supplementary-plane ideographs as CJK.**
  The check that compares a paper's declared language with the script
  of its body counted an ideograph of Extensions B through F as
  neither CJK nor Latin. It now counts as CJK, so a body written in
  such characters agrees with a CJK language tag and disagrees with a
  Latin one.
- **Log events of the book and paper pipelines carry new targets, and
  `ingest.ann_rebuild_floor` a new owner.** Both pipelines moved into
  the `bookrack-ops` crate: their events are now logged under
  `bookrack_ops::pipeline::book` and `bookrack_ops::pipeline::paper`
  where they were under `bookrack_ingest` and `bookrack_glean`. A
  `BOOKRACK_LOG` directive that names an old target, such as
  `bookrack_ingest=debug`, still parses and now matches nothing; write
  `bookrack_ops=debug`, or `bookrack_ops::pipeline::book=debug` for one
  pipeline alone.
  `bookrack config fixed` reports `ops` as the owner of
  `ingest.ann_rebuild_floor`; the key and its value are unchanged.
- **`dryrun.reports_kept` and `dryrun.paper_reports_kept` have a new
  owner.** The book and paper dry runs share one command body in the
  `bookrack-ops` crate: `bookrack config fixed` reports `ops` as the
  owner of both keys, where it reported `runtime`; the keys and their
  values are unchanged.
- **`dryrun` and `papers.dryrun` are reads, and register no pipeline
  run.** Neither takes the daemon's write mutex any more: a dry run
  answers while another write is in flight, where it was refused with
  `-32001 busy`, pauses no MCP write tool, and is served on a host
  without a queue worker, where it was refused with `-32002`.
  `daemon.methods` reports both as `read` and not queue-bound. A dry
  run no longer registers a `pipeline_runs` row, so `bookrack runs
  list` lists only runs that wrote; the rows an older build registered
  under `dryrun` and `papers_dryrun` remain, and `--command` still
  selects them. The reply no longer carries `library`, which the write
  methods and the dry-run legs that plan one add, and a failure no
  error type explains, such as a report directory that cannot be
  created, reads as its cause chain, without the `dryrun failed:` or
  `papers.dryrun failed:` prefix. See
  [control-plane.md](docs/control-plane.md).
- **The dry-run legs of the two-step writes take no write mutex.**
  `remove`, `corpus.rebuild`, `vectors.reembed`, and their `papers.*`
  peers called with `dry_run = true` answer while another write is in
  flight, where they were refused with `-32001 busy`, and pause no MCP
  write tool: a subscriber sees no `mcp.availability` pair around them.
  Each still registers its plan, answers as before, and names the
  library it planned against. The window between the two legs was never
  locked; what keeps an execute leg off a target that moved is the check
  it makes before it writes, now documented: a removal whose target
  changed is refused with `-32016`, and a rebuild or re-embed whose
  pinned intake left the states it acts on with `-32602`. See
  [control-plane.md](docs/control-plane.md).
- **The paper-side curation writes are served from the method table.**
  The ten `papers.metadata.*` methods run through the same body as the
  book-side `metadata.*` writes. A call whose params do not parse — a
  missing `reason` on `ack` or `reject`, an unknown parameter, a value
  of the wrong type — is still refused with `-32602` and the same
  message, and now carries `data` with `retryable: false`, as every
  other refusal does. `daemon.methods` and `bookrack rpc list` list the
  ten methods after the host's own rows, following `metadata.reject`;
  each row reads as before. See
  [control-plane.md](docs/control-plane.md).
- **A dry-run report's `error` carries its cause.** For a file that
  could not be extracted, the `error` of a `dryrun` or `papers dryrun`
  report held only the top-level message, such as `I/O error` for a
  file that could not be read; a book whose later stages failed held
  only `corpus error` or `catalog error`. It now holds the whole cause
  chain, such as `I/O error: No such file or directory (os error 2)`,
  as a paper's failed structure step already did.
- **A dry run's progress is logged.** The line naming how many files a
  `dryrun` or `papers dryrun` walk found, a line per file, and a count
  every twentieth of the walk were written to the standard error of the
  daemon serving the call, where no client saw them. They are now log
  events under the `bookrack_ops::pipeline::dryrun` target: the walk
  and the count at `info`, each file at `debug` with its stem, format,
  and outcome.
- **Papers go through the embedding stage books use.** After a paper
  is embedded its vector table is compacted, and the papers store gets
  an ANN index declared in its own `vectors_meta.json`, built under the
  library's index profile like the book store's. The first
  `bookrack glean` into a papers store that has no such file builds the
  index and writes it; `library.info` and `bookrack index-profile
  current` then report it for papers. With the default `ivf-flat`
  profile a search still reads every partition, and so returns what an
  exhaustive scan would, while the store holds no more partitions than
  the profile's `nprobes` (40, reached near ten thousand chunks); past
  that, or under a profile with fewer probes or a quantized index, paper
  search is approximate. Later rebuilds wait for
  `ingest.ann_rebuild_floor` chunks of churn, as for books.
- **A paper job reports its embedding progress.** `worker.progress`
  carries the `embed` stage for a paper job as it does for a book job,
  when the paper has chunks to embed; a paper in which no abstract was
  found, and a job that ends as a no-op, report `processing` only.
- **Running an item again keeps the vectors of its unchanged text.**
  When `bookrack ingest` or `bookrack glean` runs the pipeline for a
  source already in the library — with `--force`, after an
  `extractor_version` bump, or after a run that failed part-way through
  embedding — a chunk whose text is byte-for-byte what the store
  already holds for that item keeps its stored vector, and only the
  rest are sent to the embedding backend. An item whose chunks all come
  out unchanged sends no request and leaves its rows as they are; such
  a job completes even while the backend is unreachable. `--force`
  therefore no longer recomputes vectors: `bookrack vectors reembed`
  and `bookrack papers vectors reembed` do, as before. A text that
  several chunks of one item share is sent to the backend once.
  `worker.progress` counts a kept chunk like an embedded one.
- **An ingest refused for mismatched index stamps no longer contacts
  the embedding backend first.** A book or paper whose embedding model,
  chunk version, or normalize version differs from the store's is
  refused before any embedding request is sent; it used to send one
  request and then refuse. A vector width that differs from the store's
  is refused before anything is stamped or deleted: against a store
  whose table was built at another width, the run used to clear the
  item's stored rows before it failed. The errors and their codes are
  unchanged.
- **A write refused for mismatched index stamps no longer deletes
  `vectors_meta.json`.** An ingest whose embedding model, vector width,
  chunk version, or normalize version differs from the store's is
  refused before it writes, as before; it used to remove the book
  store's `vectors_meta.json` on the way out, dropping the index
  declaration and churn count of a table that was left in place. The
  file is now removed only with the table itself.

- **A native component is found beside the executable or in this
  build's managed directory, and nowhere else.** The PDFium library,
  the llama-server executable, and the reranker model file each had a
  variable that replaced the whole search with one path, for every
  build on the machine at once. The search is now the release-archive
  layout first, then the directory `bookrack setup` installs this
  build's pin into (the model file has only the second). In
  `config effective --json` every `native_dependencies[].override_site`
  is `null`, and in `config knobs --json` every
  `native_dependencies[].variable` is `null`; the human tables print
  `-` in that column. Both keys go in the next minor release.
- **A reranker model with no pinned download is served only by an
  operator-run server.** `BOOKRACK_RERANKER_MODEL` was the one way to
  hand the supervised llama-server a model file the installer does not
  know. A profile naming such a model now needs a rerank server the
  operator runs, named by `BOOKRACK_RERANKER_URL`; the reason a library
  declaring it is not mounted, the `reranker model` row of `bookrack
  doctor`, and the note `index-profile` prints all say so.
- **A source build finds PDFium through `bookrack setup pdfium`.** The
  test suite follows the same search: a test that needs PDFium reads
  the managed directory, skips visibly when the library is absent, and
  fails instead when `CI` is set. No variable of its own makes the
  library mandatory or optional.

- **`metadata approve` records the review and nothing else.** On a book
  an earlier build parked at the metadata gate it no longer runs CHUNK
  and EMBED, and the `metadata.approve` reply drops `resumed`,
  `chunks_written`, and `batches`: it carries the edit fields, as `ack`
  and `reject` do. The book-side `approve` and the MCP
  `library.metadata.approve` tool now mean the same thing. A parked
  book is finished by ingesting its source again; `docs/UPGRADE.md`
  covers it.
- **`ingest.submit` refuses `hold_for_metadata: true`.** The parameter
  is retired in both submission forms: `true` is `-32602` before a job
  is queued, and `false`, which every earlier client sends, is accepted
  and ignored. A job queued with the hold before the upgrade loads as
  `failed`, and `bookrack queue retry` runs it without the hold.
- **An MCP client asking for prompts, resources, or completions is
  answered method-not-found.** The server advertises the tools
  capability alone, yet through `rmcp` 3.6.0 `prompts/list`,
  `resources/list`, `resources/templates/list`, and
  `completion/complete` answered with empty results, which a client
  could read as support. `rmcp` 3.11.0 answers each with JSON-RPC
  `-32601`. A client that reads the capabilities `initialize` returns
  does not send them.

### Deprecated

- **`bookrack init --force`** has no effect: a root that already holds
  a library is refused with or without it, and `bookrack libraries
  register` brings such a library in. The flag is hidden from `--help`,
  prints a warning saying so, and is removed in the next minor release.
- **`bookrack libraries default`** is refused: exit `2`, `there is no
  default library any more`, with `--library` and `--mount-at-start` in
  the hint, and the registry is left as it was. The subcommand is hidden
  from `--help` and removed in the next minor release.
- **`bookrack doctor --install-pdfium` and `--install-reranker`** are
  replaced by `bookrack setup pdfium` and `bookrack setup reranker`.
  Each still runs the same install before the report, and prints a
  warning naming its replacement; both are removed in the next minor
  release. Every message that pointed at one of them now points at
  `setup`.
- **A library's `config.toml` no longer sets the Ollama endpoint.**
  A library whose file names another Ollama than the daemon's
  environment does is embedded through the daemon's from this release
  on; if nothing answers there, the library is skipped at start. `init`
  wrote `ollama_url` into every library it created, so most files carry
  the key: `bookrack doctor` reports it in the `config.toml` row, as a
  line to delete when it names the endpoint already in use and as a
  warning stating both addresses when it does not. Set
  `BOOKRACK_OLLAMA_URL` for the daemon, then `bookrack libraries config
  <name> --unset ollama_url`.
- **`reranker.url`, `reranker.ctx`, and `reranker.threads` are retired
  from `config.toml`**, and reported the same way. Their homes are
  `BOOKRACK_RERANKER_URL`, `BOOKRACK_RERANKER_CTX`, and
  `BOOKRACK_RERANKER_THREADS`.
- **`BOOKRACK_SEARCH_TOP_K` and `BOOKRACK_SEARCH_WEAK_THRESHOLD` are
  retired.** A set one is ignored and listed under `retired_variables`.
  Set the value per library with `bookrack libraries config <name>
  search.top_k=<n>` or `search.weak_threshold=<x>`.
- **`BOOKRACK_DATA_DIR` is retired.** A library is selected by its
  registry name: a set variable selects nothing, is listed under
  `retired_variables`, and is reported by `bookrack doctor` and in the
  daemon's log at start. A root it used to select is registered once
  with `bookrack libraries register <path>`, then named with
  `--library <name>` (`docs/UPGRADE.md`, *A library selected by its
  path*).
- **`BOOKRACK_PDFIUM_LIB`, `BOOKRACK_LLAMA_SERVER_BIN`,
  `BOOKRACK_RERANKER_MODEL`, and `BOOKRACK_REQUIRE_PDFIUM` are
  retired.** A set one is ignored and listed under `retired_variables`;
  none of the first three redirects a search any longer. A deployment
  that pointed `BOOKRACK_PDFIUM_LIB` at a library, or the other two at
  a llama-server or a model file, installs the pinned build instead:
  `bookrack setup pdfium` (`--from <ARCHIVE>` with no network) and
  `bookrack setup reranker`. Until it does, PDF ingest fails and a
  library whose profile enables the reranker is skipped at start; unset
  the variable afterwards.
- The retired keys and variables stay recognised, with their notices,
  for this release, and are dropped from the tables in the next.

### Fixed

- **`bookrack diagnose` warns about a partially redacted bundle.** The
  stderr warning for a `home_dir` or `home_dir_unverified` gap, which
  0.11.0 describes, sat in an in-process runner the command had stopped
  calling once it went through the daemon: the command printed the
  `diagnose.run` reply, `scrub_gaps` included, and nothing on stderr.
  It now prints the warning after the reply whenever the reply names a
  gap.
- **A control-plane call with params it cannot read names the method
  called.** The `-32602` refusal read `invalid papers.stamps.reconcile
  params` for `papers.stamps_reconcile` and `invalid verify params` for
  `verify.run`, and `library.create`, `library.fork`, `library.mount`,
  `library.unmount`, and `diagnose.run` dropped the word `invalid`.
  Every method now answers `invalid <method> params: ...` with its own
  name.
- **A paper's failures leave the trace a book's do.** Three paper paths
  recorded less than their book counterparts. A `papers vectors
  reembed` or `papers vectors reset` that failed on a paper wrote an
  audit row whose error held only the outermost wrapper, `embed error`;
  it now holds the whole cause chain, down to the embedding backend's
  own message. A `glean` that failed in its embed stage wrote no row for
  that stage and left the paper's state at `structure` with no error;
  it now writes an `embed` row with outcome `fail` and records the
  stage as `embed` with the error, as `ingest` does. A `papers vectors
  reset` that could not read a paper's tree to re-chunk it stopped
  without a row; it now writes a `chunk` row with outcome `fail` first,
  as `vectors reset` does.
- **A re-embed is recorded on each item it rewrites.** `vectors
  reembed` and `papers vectors reembed`, and `corpus rebuild
  --include-vectors` and `papers corpus rebuild --include-vectors` after
  their rebuild, rewrote an item's vectors but left the item recording
  the model and time of its last ingest or reset. They now record the
  model and the time of the re-embed, as `vectors reset` does. An item
  that a `vectors reset` in 0.14.0 or earlier left recording the model
  it was first embedded with records the library's model once
  re-embedded.
- **The hint for a missing vector table names the library.** On a
  library whose corpus records a vector width but whose vector table is
  gone, `vectors rebuild` and `vectors drop`, and their `papers vectors`
  counterparts, answer `-32018` with a hint to run `bookrack vectors
  reset` or `bookrack papers vectors reset`. The client refuses either
  command without `--library`; the hint now reads `bookrack vectors
  reset --library <name>` or `bookrack papers vectors reset --library
  <name>`, as the other reset hints do.
- **A re-embed with nothing to do changes nothing.** The execute leg of
  `vectors reembed` and `papers vectors reembed` opened the library's
  catalog and corpus for writing and registered a run even when its
  plan selected no item — an empty library, or `--stale-only` with
  nothing stale. On a library holding no stores of that kind it
  created `catalog.db` and `corpus.db` (`papers_catalog.db` and
  `papers_corpus.db` on the paper side), and each such call added a
  `reembed` or `papers_reembed` row to `runs list`. An empty plan now
  returns zero counts without opening a store, reading the embedding
  configuration, or registering a run.
- **A re-embed refused for a changed item registers no run.** When an
  item the dry run of `vectors reembed` or `papers vectors reembed`
  confirmed was removed, or was no longer embedded, by the time the
  execute leg ran, the execute leg refused with `-32602` and wrote no
  vector, but it read the embedding configuration and registered a run
  first, so `runs list` showed a failed `reembed` or `papers_reembed`
  row for a pass that never started. The execute leg now checks the
  confirmed items first, as the one of `corpus rebuild` does.
- **`papers dryrun` extracts with the library's overlays, as `glean`
  does.** A paper dry run extracted every file with the shipped audit
  profile and heading patterns, while a glean of the same file reads
  the library's `audit_profile.local.toml` and `headings.toml` under
  `<data_root>/audit-rules/`. On a library carrying either overlay the
  report's block, heading, and node counts could differ from what the
  glean then wrote. A paper dry run now reads both overlays; the book
  dry run already did.
- **`papers vectors reset` no longer embeds body text as the abstract
  of a paper that has none.** The reset took the first leaf of each
  paper's tree for its abstract. In a paper with no abstract that leaf
  is body text: when it was a paragraph, the reset embedded it and a
  search cited it as the paper's abstract; when it was a heading or a
  caption, the paper was left at `Extracted`, and `--resume` never
  brought it back. Such a paper now ends the reset as `glean` left it,
  `Embedded` with no vector rows, and the reply's `skipped_empty` lists
  only papers with no corpus tree at all. Rows already written this way
  are removed by running `bookrack papers vectors reset` again.
- **A source submitted again after a vector reset is recognised as up
  to date.** `vectors reset` and `papers vectors reset` re-embedded every
  item under the library's model but left each item recording the model
  it was first embedded with. After a reset that changed the model, an
  `ingest` or `glean` of a file already in the library, without
  `--force`, ran the whole pipeline again instead of reporting
  `skipped_duplicate`. The reset now records the model on each item it
  brings back.
- **A stamp mismatch names a step that repairs it.** The `-32018` a
  library answers when its index stamps differ from this build's told
  the operator to run `bookrack stamps reconcile`, which checks a
  stamped corpus first and answers the same mismatch. The hint now
  names the refresh: for `embed_model` or `vector_dim`, `bookrack
  index-profile apply <profile>` with the profile the library is to
  use; for `chunk_version` or `normalize_version`, `bookrack vectors
  reset` or `bookrack papers vectors reset`. A failure met in an
  `ingest` or `glean` job, or a refusal by `stamps reconcile` or
  `papers stamps reconcile`, names that pipeline's command; elsewhere
  the hint names both and points at `bookrack index-profile current` to
  tell them apart. The hints for a vector store built at another
  dimension, a sidecar naming an unknown ANN kind, a corpus at another
  schema or without stamps, and a store too small for its index name the
  paper commands too, and the ANN one now passes `--library`.
- **A vector reset that stopped while clearing the library asks for
  the whole reset again.** Any failure of `vectors reset` or `papers
  vectors reset` after it began told the operator to rerun it with
  `--resume`. A reset that stopped while it was still clearing the
  library — clearing the stamps, dropping the vector table, putting the
  items back to `Extracted` — leaves no item waiting, so the resume did
  nothing and reported success while the library stayed without stamps.
  Such a failure's hint now asks for the whole reset again; one that
  stopped while re-embedding still offers `--resume`. An interrupted
  `index-profile apply` whose reset stopped names that pipeline's reset
  command, with `--resume` only when the error offers it.
- **`library.info`, `index-profile current`, and `doctor` say why a
  catalog or corpus could not be opened.** The `catalog_error` and
  `corpus_error` fields in the book and paper sections of
  `library.info`, the `built_stamps_error` of `bookrack index-profile
  current`, and the `doctor` row for a corpus it cannot open carried
  only the outer message — `catalog database error`, `corpus error`,
  `corpus database error` — while SQLite's own reason was the error's
  source and was dropped. They now carry the flattened chain, the way `vectors_error`
  and `bookrack verify` already did.
- **Reading a vector directory that holds nothing leaves it empty.** A
  read-only look at a `lancedb/` or `lancedb_papers/` directory that
  existed but was empty — `library.info`, a search, a vector
  maintenance plan — had LanceDB lay out a `__manifest/` inside it.
  Such a directory now reads as holding no vector table and is left as
  it was.
- **A library the daemon stopped serving is named as not mounted, with
  why.** A library taken out with `bookrack libraries unmount`, or one
  a runtime `libraries mount` refused, was answered as an unknown name
  (`no library named "<name>"`) by every call naming it, and was missing
  from the `unmounted` list of `bookrack status` and `session.info`.
  Both are now recorded like a library bring-up skipped: a call naming
  one answers `-32010` with the reason — `unmounted by the operator`, or
  the refused mount's own reason and hint, replacing any recorded
  before — and the `libraries mount` command. A library removed from
  the registry while the daemon runs no longer stays on that list until
  a restart; a registry file that cannot be read leaves the list as it
  was. The `status` card's hint for such a library no longer asks to
  fix something first.
- **A search reports its own embed round trip and its stores with the
  code each failure takes elsewhere.** Every failure a search met while
  embedding its query, recalling, or citing answered `-32603` and
  `bookrack search` exited 1, with the wrappers' names
  (`search error: embed error: …`) leading the message. An Ollama that
  did not answer, or answered that it is overloaded, now answers
  `-32017` on the control socket and over MCP, with `retryable: true`,
  and the CLI exits 4; a model the backend does not hold answers
  `-32602` with the `ollama pull` step in the hint, and the CLI exits
  2; and a vector store, corpus, or catalog this build cannot serve
  answers `-32018` with its next step. The message is the failing
  layer's own wording.
- **An empty search query is refused the same way in every state.**
  `library.search`, `library.search_in_book`, `library.search_in_paper`,
  their MCP tools, and `bookrack search` refuse a query that is empty
  or only whitespace with `-32602` and a hint, and the CLI exits 2. It
  answered `-32603` where the search reached its embed step, and an
  empty result where it did not — a side with no vector store, or an
  intake id no catalog registers. The summary no longer carries the
  remedy, which moved to the hint.
- **A reranker that does not answer is a backend the caller may retry.**
  A search whose rerank stage could not reach its server, or was told
  the server is overloaded or still loading its model, answered
  `-32603` and `bookrack search` exited 1, although the error itself
  said the call may succeed later. It now answers `-32017` on the
  control socket and over MCP, with `retryable: true`, and the CLI
  exits 4. A request the reranker refused, or a reply it could not
  parse, stays `-32603`.
- **A book-side re-audit grades under the library's overlays.**
  `bookrack metadata reaudit` and the control-plane `metadata.reaudit`
  honoured the library's audit profile but graded against the shipped
  data lists, ignoring `audit-rules/audit_data.toml`, so a placeholder
  word, a whitelisted imprint, or a watermark token the operator had
  added counted at ingest and not on re-audit. The MCP
  `library.metadata.reaudit` tool ignored both overlays and ran the
  shipped profile. Both overlays are now read when the re-audit runs,
  on either surface.
- **`doctor --rename-envelopes` no longer overwrites an envelope that
  already has its kind-prefixed name.** When an item's legacy envelope
  and its prefixed one were both present, the legacy file was renamed
  over the other. It is now left in place beside it and reported as
  skipped: on a `SKIPPED` line of the text report, and under
  `target_exists` in `--json`, the dry run included.
- **`config effective` reports the embed model the library's index
  profile declares.** The `embed.model` row always showed the
  compiled-in default, whatever profile the selected library referenced.
  It now carries the profile's model at the `manifest` layer, with the
  default as the value it eclipsed. A profile reference that does not
  resolve leaves the row at the default and says why, in a `note` field
  on the row and a `!` line under it, and the report is still printed.
- **The MCP `session.shutdown` tool tells subscribers the daemon is
  stopping.** A control-plane client subscribed to `daemon.state` saw
  its connection close with no `stopping` event when the shutdown came
  from the MCP tool, unlike `daemon.shutdown` or a signal. The tool now
  publishes the transition before it fires the shutdown, as the other
  two do.
- **A session lock is trusted only for its own control socket.** A
  client used to dial whatever path the lock's `control_sock=` line
  named. It now connects only to `control.sock` in the lock's own
  directory, and only when that entry is a socket rather than a
  symbolic link or a regular file. A lock naming anything else is
  refused without dialing: routed commands exit 2, and `bookrack run`,
  `bookrack status`, and the offline `doctor` repairs exit 1, each
  saying the lock `records an invalid control socket` and why. A lock
  left behind by a stopped daemon, whose socket is gone, reads as no
  daemon running.
- **The daemon records an absolute control socket.** Started with a
  relative runtime directory, or one that climbs through `..`, the
  daemon wrote the path as given into the session lock and the ready
  line, so a client in another working directory dialed a different
  path. The runtime directory is now made absolute before the lock is
  written; a directory reached through a symbolic link keeps the
  spelling it was given.
- **Dropping a control-plane client closes its connection.** The
  connection used to stay open until the daemon closed it or the
  client process exited.
- **`library.read_context` and `library.read_span` refuse
  `kind: "reference"`.** The two reads accepted the kind and then
  failed without answering: the control-plane connection closed with no
  response, and the MCP tool call stayed open until the client gave up.
  Both now answer `-32602`, `cannot read passages of kind "reference"`,
  with a hint naming `reference.lookup`.
- **`reference.overlay_set` judges its arguments before it opens the
  store.** A call refused for a payload that is not an object, or for
  a key outside the property catalog, used to create `reference.db` on
  a library that had none. A store the tool cannot open is now reported
  with its cause chain and the code the lookup gives it.
- **A `reference.db` failure names the store and prints its cause
  once.** The SQLite, migration and JSON failures of the reference
  store printed their cause twice in a flattened message and did not
  say which store failed; they now read `reference.db database error`,
  `reference.db migration failed` and `reference.db json error`,
  followed by the cause.
- **A dry run, a plan, and the execution of an empty plan no longer
  create or migrate a store.** `corpus rebuild --dry-run` and
  `vectors reembed --dry-run`, their `papers` counterparts, and a
  rebuild confirmed over an empty plan used to create `catalog.db`,
  `corpus.db` and an empty vector table on a library that had none, and
  to migrate a catalog that was behind. They now read what is there. A
  dry run naming an intake the library does not hold reports that
  intake as before, without creating anything.
- **Recording a call and `doctor --close-abandoned-runs` no longer
  migrate a catalog.** The call log row written after a read, and the
  repair's own write, moved a catalog that was behind this build
  forward without a snapshot. Both now leave such a catalog alone. The
  repair also reports every catalog it could not read on an `UNREAD`
  line and exits `1`; it used to print `0 closed` and exit `0`.
- **`vectors reset` creates nothing when it has nothing to do or
  refuses.** A `--resume` with no intake waiting, and a reset refused
  because the backend does not produce the profile's dimension, used
  to create `catalog.db` and `corpus.db` first.
- **Removing an intake that never reached the corpus no longer creates
  one, and a re-embed no longer creates an empty vector table.**
  `remove` and `papers remove` created `corpus.db` to drop a partition
  that was not there; `vectors reembed` on a library without a vector
  table left an empty one behind.
- **A metadata write and `distill build` snapshot a catalog before
  migrating it.** Both migrated a catalog that was behind without the
  snapshot [UPGRADE.md](docs/UPGRADE.md) describes. A metadata write
  whose arguments are refused no longer creates `catalog.db`.
- **`library.search_in_book` on a library with no catalog reports the
  unknown intake**, as `library.search_in_paper` does, instead of
  failing to open the catalog file.
- **Submitting an unchanged paper again is no longer reported as
  unchanged after the chunking or normalization version moved.**
  `bookrack glean` skipped a paper already on file whenever its
  extractor version and embedding model were current, without reading
  the `chunk_version` and `normalize_version` the papers store is
  stamped with, so a paper whose chunks an earlier build had cut
  finished as `skipped_duplicate`. It now compares both stamps, as
  `bookrack ingest` does for a book, and runs the pipeline when either
  differs; the run then stops at the stamp check with the same error a
  book gets, until `bookrack papers vectors reset` has rebuilt the
  store. One consequence: a paper with no abstract, in a library where
  no paper has been embedded yet, is run again on every submission,
  because nothing has stamped the store; it sends no embedding request.
- **The MCP `library.show_paper_metadata_report` tool no longer points
  at a write MCP does not carry.** Its description named the
  control-plane method `papers.metadata.reaudit` as the write that
  brings a paper's stored audit row back in line, a call no MCP client
  can make. It now states that no tool writes paper metadata and names
  the operator's `bookrack papers metadata reaudit` instead.

### Removed

- **The registry default.** The control plane loses
  `library.set_default` (`-32601`, as for any method this build does
  not serve). `daemon.status` and `status`'s `served` rows lose
  `default`, `library.list` its `default`, and the MCP `session.info`
  tool `default_library` and each library's `default`. `bookrack status
  --json` loses `library.default_library`, its human card the
  `(default)` mark, and the card a stopped daemon gets replaces
  `registry.default` with `registry.registered` and
  `registry.mount_at_start`, the counts of registered libraries and of
  those a daemon mounts when it starts. `libraries list` loses its
  `default` column and `--json` its `is_default`, `libraries add
  --json` its `default`, and `index-profile current --json` its
  `registered`, which every library a command can name now is.
- **Routing a call that names no library.** No call goes to the
  registry default or to the only mounted library on its own: the
  refusal that named the mounted libraries with `-32010` when a call
  naming none could not be routed is gone with the route, and a call
  naming none is `-32602` (see *Changed*).
- **The library a daemon came up under.** `daemon.status` loses
  `library` and `data_dir`, and its `served` rows lose `primary`: a
  daemon is not identified by a library it serves, and which daemon
  answers is its identity fields. `bookrack status --json` loses
  `library.name`, `library.data_dir`, `library.chunks`,
  `library.books_ready`, `library.disk`, and `library.unreadable`;
  `bookrack libraries info --name <name>` reports one library's counts
  and stores. `library.info` loses `resolution_source`. The
  `events.subscribe` snapshot bundle loses `library.changed`, which
  stays an event: the mounted set arrives as `library.list`. A queue
  file an earlier build kept under a library's root as
  `.bookrack-queue.json` is no longer moved into the daemon state
  directory (`docs/UPGRADE.md`, *A queue file under a library's root*).
- **Selecting a library by its path.** The global `--data-dir` flag is
  gone: given before or after a subcommand it is an unknown argument
  (exit `2`). `bookrack init --data-dir` and `bookrack libraries fork
  --data-dir` keep their own flag, which names the root they create. A
  `bookrack-data/` directory beside the binary is no longer served
  without being registered. A daemon no longer registers the root it
  was started on, so `daemon.status` loses `auto_registered` and the
  `bookrack status` card its `registered_at_startup` row; `library.info`
  no longer carries `shadowed_default` or `library_identification`,
  which only a root selected by path produced. A root an earlier build
  reached by path and that is not registered is registered once with
  `bookrack libraries register <path>`.
- **`BOOKRACK_VECTORS_BYPASS_ANN`, `BOOKRACK_VECTORS_NPROBES`, and
  `BOOKRACK_VECTORS_REFINE_FACTOR` are retired.** The ANN search
  overrides travel on a search request (`bypass_index`, `nprobes`,
  `refine_factor`) and nowhere else; the searches a daemon serves
  already took them from the request alone. The three `vectors.*` rows
  are gone from `config knobs` and `config effective`. A retired
  variable that is still set is ignored and reported by name:
  `config effective` lists it in a new `retired_variables` section
  (always present in `--json`, as `key`, `source`, `help`) instead of
  among the variables no knob reads, `bookrack doctor` shows a
  `retired variables` row, and the daemon logs a warning when it
  starts.
- **The `pdfium.required` row of `config knobs` and `config
  effective`.** It reported `BOOKRACK_REQUIRE_PDFIUM`, which only the
  test suite read; the variable is retired and the suite reads `CI`.
- **The `bookrack intake` command group; use `bookrack ingest --rule`
  and `bookrack find --awaiting-text`.** `intake ocr` and
  `intake list-ocr-pending` are no longer part of the grammar: typing
  either is a usage error (exit `2`), and nothing is submitted. Text
  recognised from a scan comes in through a rule file with `--source`,
  and the scans waiting for it are a filter of `find`. The control
  plane loses `intake.ocr` and `library.list_ocr_pending` with them,
  and a queue row no longer carries `intake_ocr`. An OCR page directory
  ingested by an earlier release is not carried over: see the catalog
  entry under *Changed*.
- **`bookrack doctor --backfill-ocr-derivation`.** The repair wrote the
  derivation edge of rows the OCR intake path had produced, and no
  catalog this build opens holds such a row.
- **`bookrack papers ingest`; use `bookrack glean`.** Deprecated in
  0.14.0, the command is no longer part of the `papers` namespace:
  invoking it is now a usage error (exit `2`) that names the unknown
  subcommand, and nothing is submitted. `glean` takes the same
  arguments and runs the same pipeline. An `ingest` typed under any
  namespace opens its error with a tip naming the two submission
  verbs, `bookrack glean` and `bookrack ingest`.
- **`bookrack metadata advance` and the control-plane method
  `metadata.advance`.** Typing the subcommand is a usage error (exit
  `2`); calling the method is `-32601`. A book parked at the metadata
  gate is finished by ingesting its source again (`docs/UPGRADE.md`,
  *Retiring the metadata hold*).
- **`bookrack ingest --hold-for-metadata`.** A book is embedded as it
  is ingested; typing the flag is a usage error (exit `2`). To see a
  source's audit verdict before it enters the library, run
  `bookrack dryrun` on it.

### Security

- **The MCP listener serves only requests addressed to this machine.**
  Every route it mounts, `/mcp` and the `/session/logs` log stream,
  checks two headers first. `Host` must be `localhost` or a loopback
  address literal at the port the listener holds; any other `Host` is
  answered `403`, and a missing one `400`. An `Origin`, which only a
  browser sends, must be the listener itself (`http://127.0.0.1:<port>`,
  `http://localhost:<port>`, or `http://[::1]:<port>`), or the request
  is answered `403`. Before, `/session/logs` checked neither header: a
  web page whose host name was re-pointed at `127.0.0.1` (DNS
  rebinding) could read the log stream and the titles and paths it
  carries, and `/mcp` accepted any browser origin. MCP clients send no
  `Origin` and connect at `http://127.0.0.1:<port>/mcp` or
  `http://localhost:<port>/mcp` as before; a client that reaches the
  listener under another host name, or through a forwarded port, is
  refused.
- **A non-loopback MCP address refuses the start.** `BOOKRACK_MCP_ADDR`
  and `bookrack run --mcp-addr` are resolved before anything is bound,
  and unless every address they resolve to is in `127.0.0.0/8` or is
  `::1`, `bookrack run` exits `2` with `cannot serve MCP on "<addr>":
  the address is not a loopback address`, the addresses it resolved to,
  and a loopback address to use instead. Before, `0.0.0.0:8765` or a
  LAN address was bound as given, and `/session/logs` answered every
  machine that could reach it, although `.env.example` already said
  "Loopback only". `BOOKRACK_MCP_ADDR` may still name a host that
  resolves to loopback, such as `localhost:8765`.
- **deps: `zstd` moves from 0.13.3 to 0.13.5 and `zstd-safe` from 7.2.4
  to 7.4.1, clearing RUSTSEC-2026-0391, -0398, and -0403.** The two
  releases carry the fixes back to the 0.13 and 7 series that LanceDB's
  Arrow IPC and Lance encoding paths pull in. None of the affected APIs
  is called or compiled on those paths, so this clears lockfile
  advisories rather than fixing anything that reaches a binary, and the
  three exceptions `deny.toml` held for them go.
- **deps: `rustix` moves from 1.1.4 to 1.1.6, clearing
  RUSTSEC-2026-0486.** The advisory covers the extended-attribute reads
  given a zero-length buffer. bookrack calls `rustix` for process
  signals and waits only, and the `tar` reader the installers use reads
  no extended attributes, so nothing here reaches it.
- **deps: `rmcp` moves from 3.6.0 to 3.11.0, clearing RUSTSEC-2026-0457
  and -0462.** Both sit in the client half of the SDK: the OAuth
  client's address filter, behind the `auth` feature the workspace does
  not enable, and unbounded response buffering in the streamable-HTTP
  client, which compiles into the binary but which only the `mcp`
  crate's tests construct. Neither reaches the server bookrack runs, so
  this clears lockfile advisories. The move also changes what the
  server answers for an unadvertised capability (see *Changed*).
- **deps: the bundled SQLite moves from 3.53.2 to 3.54.1, through
  `rusqlite` 0.41.1, clearing RUSTSEC-2026-0459 (CVE-2026-119375).**
  SQLite before 3.54.0 could return uninitialized page-cache memory to a
  query when a database was opened with a sibling `-wal` file of a
  different page size. bookrack opens only the databases under a
  library's data root, which it writes itself, so a crafted pair could
  reach it only through a data root copied in from elsewhere.
  `rusqlite_migration` moves to 2.7.0, the release that takes
  `rusqlite` 0.41. The database file format is unchanged and no
  migration runs.
- **deps: `serde_json` moves from 1.0.154 to 1.0.157, clearing
  RUSTSEC-2026-0649, -0650, and -0659.** Two concern `RawValue`: one
  deserialized from a map skipped validation, and the token key it
  answers to let a crafted document overflow the stack while parsing a
  `Value`. Both live behind the `raw_value` feature, which nothing in
  the dependency graph enables. The third is an error message that
  could carry invalid UTF-8 when a map with `bool` keys is
  deserialized; bookrack deserializes no such map. This clears lockfile
  advisories rather than fixing anything that reaches a binary.

## [0.14.0] - 2026-11-07

### Known issues

- **An OCR page directory of more than 999 pages is read out of page
  order when its file names are not padded to one width.** `intake ocr`
  reads a directory's `page_*.md` files in file-name order, and so does
  `distill build` with its `*.md` files, so `page_1000.md` sorts between
  `page_100.md` and `page_101.md`. Each chunk keeps the page number its
  page marker states; only the reading order across pages is wrong, and
  nothing reports it. Renaming the page files to one zero-padded width
  (`page_0001.md`) before the intake avoids it.

### Added

- **`reference.lookup` on the control plane.** The keyed reference-book
  read the MCP tool of that name offers is now a control-plane method
  with the same parameters, body and error codes, reachable as
  `bookrack rpc call reference.lookup '{"book": "<slug>", "entry_key":
  "<key>"}'`.
- **`bookrack show reference:<slug>/<key>` reads one reference-book
  entry.** The key is tried as written and then in its latin form, a
  single redirect is followed, and the card says how the key was
  resolved; `--json` prints the `reference.lookup` body. A `reference:`
  id without a key still refuses, now saying that `show` reads one
  entry and naming the keyed form.
- **Skipped libraries are reported.** `daemon.status` and the MCP
  `session.info` tool carry `unmounted` — each registered library
  bring-up did not mount, with its root and three-part reason — and
  `bookrack status`, `bookrack libraries list` (a `skipped` mark, the
  reasons under the table, `unmounted` on the JSON entry), and the
  `bookrack run` ready output show them. A successful
  `bookrack libraries mount` takes the library off the list.
- **`config effective` lists the `BOOKRACK_` variables no knob reads.**
  A misspelt variable, or one only another build reads, used to pass
  without a trace. The report now names each one the process carries,
  by name only, with whether the environment or `.env` set it — in a
  section after the `.env` one, and as `unclaimed_variables` under
  `--json`. The exit status is unchanged.

### Changed

- **MCP `reference.lookup` answers a library without reference books
  with no hits**, where it used to report an internal error. A store
  at a schema this build does not read is now `-32018` with the
  direction of the mismatch in the hint, no longer `-32603`; and the
  request is validated before the store is looked for, so a bad
  argument on an unreadable store is reported as the argument error.
  `reference.overlay_set` reports a store at a newer schema the same
  way, `-32018` where it was `-32603`, and leaves the store unwritten.
- **`show` and `papers show` cards name the item by its typed id.** The
  card's first row is `id` with `book:12` or `paper:101`, the form the
  listings print and `show` reads, where it was a bare `intake_id`
  number. `--json` is unchanged.
- **`show` and `papers show` exit `2` for an id the library does not
  hold**, with a three-part message naming the id, the library and the
  listing command for the kind, and nothing on stdout. They used to
  print an empty card, or `null` under `--json`, and exit `0`.
- **An unnamed call reaches the registry default only when it is
  mounted.** A call that names no library used to go to the daemon's
  default pointer, which was seeded from the library the daemon came
  up under when the registry declared none. On a daemon serving the
  registry, it now goes to the registry default when that library is
  mounted, to the only mounted
  library when the registry declares no default, and is otherwise
  refused — `-32010` on the control socket, invalid params (`-32602`)
  from the MCP tools — with the mounted names in the detail and how to
  name one (`--library <name>` or the `library` argument) in the hint.
  A registry default that names no registered library counts as
  declared, so it refuses rather than falling back. A daemon started on
  a data root no registry entry claims comes up with no default: an
  unnamed call reaches that root while it is the only library mounted,
  and is refused once another is mounted beside it. `served[].default`,
  `library.list`, and `session.info` mark the library an unnamed call
  reaches, and mark none when it is refused.
- **`libraries unmount` takes the registry default and refuses the last
  mounted library.** The library the daemon came up under is still
  refused, now including a root selected by path.
- **A library that cannot come up no longer stops the daemon.**
  `bookrack run` used to refuse to start when any registered library
  failed to come up. Such a library is now skipped with its reason: its
  data-root lock is released, its queued jobs are marked failed with the
  reason, and a call naming it is refused — `-32010` on the control
  socket, invalid params (`-32602`) from the MCP tools — with
  `bookrack libraries mount <name>` in the hint. The reason recorded for
  it closes its own hint with the same command, word for word as the
  mount answers while the library is still broken. Two failures still stop
  bring-up: the library the daemon is started under cannot be resolved
  (for example, its data root is missing), or the reranker cannot start.
  When no library comes up and there was only one to try, its error
  reads as before; when there were several, the daemon refuses (exit 2)
  and names each one, with hints that end in starting the daemon again
  rather than in a mount no daemon is left to take. Index profiles that
  disagree on the reranker now skip the libraries that disagree with
  the reference — the registry default, or the first library to pass
  the earlier checks when the default does not — instead of refusing
  the whole set. A queue row
  written before jobs carried a library name is pinned at start to the
  library it would have been routed to, and a row the worker still
  finds unnamed fails instead of being routed.
- **`queue retry` leaves a job whose library is not mounted as it
  was.** A retry used to flip every selected row back to pending,
  including rows against a library bring-up skipped or
  `libraries unmount` removed; each failed again on its next pull, and
  a row bring-up had failed with the mount step lost that message to a
  registry error with no next step. Such a row is now held, its error
  and problem untouched, and `queue.retry` lists it in a new `held`
  field, one `{ id, library }` per row; `bookrack queue retry` lists
  them under their library with the mount and the retry to run.
  `--job` naming such a row is refused with `-32010`: the message names
  the job and the library, the detail carries the bring-up reason when
  there is one, and the hint gives the mount and the retry to run.
- **`extractor_version` moves from 6 to 8.** The PDF, EPUB, and text
  adapters move to PDFium `chromium/8125` with `pdfium-render` 0.9.5,
  `rbook` 0.7.12, and `encoding_rs` 0.8.44; the PDFium and `rbook`
  moves are listed under Security.
  `chromium/8125` reads the weight a font descriptor declares
  (`/FontWeight`), where earlier builds estimated it from the stem
  width, so a PDF whose fonts declare a weight can carry different bold
  flags on its paragraphs. Re-ingesting such a book runs the full
  pipeline and re-embeds its chunks, although their text is unchanged.
  Books extracted at version 6 or 7 stay searchable with the content
  they already have; re-ingesting a book's original file refreshes it,
  so a library can be brought up to date a few sources at a time. Run
  with `--stale-only --dry-run`, `bookrack corpus rebuild` and
  `bookrack vectors reembed` each list the intakes behind version 8,
  at version 6 or 7, within their own target set, as *Re-ingesting a
  source file* in `docs/UPGRADE.md` describes.
- **Re-ingesting a book whose extraction has not changed only advances
  its stamp.** A book whose `extractor_version` is behind ran the whole
  pipeline when its original file was ingested again, re-embedding
  every chunk even when the new extractor read the file exactly as the
  old one had. The new extraction is now compared with the envelope the
  intake store holds; when the two match apart from the version, the
  envelope is rewritten and the stamp advances, and the corpus tree,
  chunks, and vectors are kept. A book whose extraction differs, or
  whose envelope is missing, unreadable, or older than its stamp, runs
  the full pipeline as before, and so does any re-ingest with
  `--force`. The job ends `done` whether the stamp alone advanced or
  the full pipeline ran; the book's pipeline trail records an
  `extract` / `compare` row naming which. Papers are re-gleaned in
  full.

  An ingest now advances a book's stamp and writes its envelope only
  once the corpus tree has been built. A re-ingest that fails while
  building the tree leaves the stamp and the envelope as they were, so
  a stale book stays on the `--stale-only` lists; a new book that fails
  there is listed too, since it has no stamp yet. Writing an envelope
  also removes the copy under the unprefixed name that
  `doctor --rename-envelopes` migrates from. When the envelope cannot
  be written, the one it would have replaced is removed instead of
  being left to describe an older extraction, so `corpus rebuild`
  reports that book's envelope as missing rather than rebuilding it
  from stale content.
- **EPUB files are opened more strictly.** A package document holding a
  byte that is not valid UTF-8, even inside an XML comment, is now
  rejected as a corrupt file, and an archive entry larger than the
  uncompressed size its headers declare is rejected as a malformed
  package. Both used to be read as they were.
- **A PDFium library of the previous build no longer loads, and each
  build keeps its own managed copy.** The binaries bind the
  `chromium/8125` API. The release archives ship the matching library
  beside the executables, which is searched first.
  `bookrack doctor --install-pdfium` now installs into a directory named
  for the pinned build, `<platform data dir>/bookrack/pdfium/chromium/8125/`,
  and the search reads that directory only, so two builds on one
  machine no longer replace each other's library. The copy an earlier
  release installed is not read: run `doctor --install-pdfium` once
  after upgrading. A `BOOKRACK_PDFIUM_LIB` directory holding the
  previous build has to point at the new one; the daemon then needs a
  restart. *A moved PDFium build* in `docs/UPGRADE.md` covers each case.
- **The extractor's version stamp covers every parser under it.**
  `extractor_version` was tied to `rbook`, `scraper`, `encoding_rs`,
  and `pdfium-render`. It now also moves with the crates under them
  that parse or decode (`quick-xml`, `zip`, `percent-encoding`,
  `html5ever`, `markup5ever`, `tendril`, `web_atoms`, `selectors`,
  `cssparser`) and with the PDFium binary, by release tag and archive
  digest.
- **A command that needs the daemon, run while none is, says so in
  three parts.** The summary is `no daemon is running` and a `hint:`
  line names `bookrack run`, where a single line used to fold the
  remedy into the summary; `--json` carries the hint in the problem
  object. The exit code is still `2`.
- **`--no-wait` reports the submission in one line.** `bookrack
  ingest`, `glean` and `intake ocr` print `Queued <file> as <id>` for
  one job, with the short id the `queue` commands accept, or `Queued <n>
  jobs for <name>` for several, where they used to print the daemon's
  JSON reply. `--json` still prints the reply, and `--quiet` prints
  nothing.

### Deprecated

- **`bookrack papers ingest`; use `bookrack glean`.** The two take the
  same arguments and run the same pipeline. `papers ingest` keeps
  working through this release: its summary in `--help` starts with
  `Deprecated:`, and it prints a warning naming `glean` on stderr before
  it runs. It is removed in the next minor release. The documentation,
  the `papers` summary, and the `bookrack doctor` row for a library
  with no papers name `glean` instead.

### Removed

- **`index-profile validate --allow-unknown-model`.** The flag has had
  no effect since 0.13.0, when a model outside the registry stopped
  being a validation error; passing it is now a usage error (exit `2`).

### Fixed

- **`daemon.status` marks the root a daemon was started on by path as
  `primary`.** A daemon brought up on a data root no registry entry
  claims serves it as `default`, and that row of `served` carried
  `primary: false`, so no row named the library the daemon came up
  under.
- **`config effective` shows the `BOOKRACK_DATA_DIR` a flag outranked.**
  With `--data-dir` or `--library` deciding the root, the `data_dir` row
  said nothing about the variable, whether the shell or `.env` set it,
  so a root an operator had configured looked unset. The row now lists
  it as a layer that lost, with the value it held and the environment or
  the `.env` file as its site. The resolved root is unchanged.
- **`libraries mount` of a library that is still broken explains
  itself.** A registered library whose data root is not there, or
  whose stores this build cannot read, used to be refused with an
  internal error and no hint. The mount now answers with the reason
  and hint bring-up records when it skips the same library — `-32018`
  for a missing root or an unreadable store, the classified code for
  any other failure to open it — so repairing and remounting follow one
  set of instructions.
- **A submit racing `libraries unmount` no longer queues work against
  the library being unmounted.** The unmount refuses a library with
  queued jobs, but it counted them and removed the library in two
  separate steps, and a submit resolved its library before writing the
  row; an `ingest`, `glean`, or `intake ocr` landing in between
  was accepted and its job failed on the next pull. The submit now
  confirms the library again as it writes the row, and the unmount
  counts and removes in one step, so one of the two is refused: the
  submit with `-32010` when the unmount landed first, the unmount for
  queued work when the row did.
- **Commands that write to a library without a daemon refuse a root that
  does not carry its identity.** The daemon already refused to serve a
  registered library whose root holds no identity manifest, or one
  recording another uuid; the commands that write from the CLI process
  did not check. With the volume disconnected they wrote into the empty
  mount point, and with another library's volume mounted there they
  changed that library under this one's name. `distill build`,
  `index-profile apply`, `libraries config` with an edit, the three
  `doctor` repairs, and `libraries remove --purge` now refuse such a root
  before they read or write anything in it, dry runs included (exit 2),
  whether the library is selected by name or its root by path, with the
  hint the daemon gives, ending in running the command again.
  `libraries remove --purge` no longer deletes another library's data
  root, `libraries config` no longer creates a missing one, and setting
  an index profile no longer mints a new identity for a library the
  registry already knows.
- **`bookrack logs` stops following once the daemon goes away**, after
  printing the events that arrived before it did, and exits `0`. It
  used to keep waiting on a connection nothing would write to again.
- **A wait whose daemon goes away says so, at once.** `bookrack
  ingest`, `glean` and `intake ocr` while they wait, and `bookrack
  queue wait`, print what the wait had seen — the jobs that had ended,
  and the rest as still queued — then `the daemon disconnected while N
  jobs were still awaited`, with the cause in the detail and a hint to
  start the daemon again and run `bookrack queue wait`; the exit code
  is `2`. The wait used to sit until its stall timeout ran out and then
  print an unclassified cause chain, exiting `1`.

### Security

- **PDFium moves from `chromium/7763` to `chromium/8125`, fixing
  CVE-2026-9957 and CVE-2026-9958 (High, use-after-free in the page
  tree and the name tree), CVE-2026-121113 (High, buffer overflow in
  the JPEG scanline decoder, reached while a page's content stream is
  parsed), and CVE-2026-17875 (use-after-free in the name tree).**
  PDFium parses every PDF source, book or paper, inside the ingesting
  process, so any PDF could reach all four. The fixes apply to every
  PDF parsed after the upgrade, without re-ingesting. Chromium rates
  CVE-2026-17875 Medium, counting on the sandbox Chrome runs PDFium
  in; bookrack parses PDFs with no sandbox around them. The same move
  clears eleven more advisories, none of which bookrack reaches.
  CVE-2026-18012, CVE-2026-121166, and
  CVE-2026-113022 belong to the JavaScript and XFA layers, which the
  non-V8 archives do not compile or leave as empty stubs, as does
  CVE-2026-10002 (`cjs_field`). CVE-2026-87585, CVE-2026-93381,
  CVE-2026-93382, CVE-2026-95338, CVE-2026-110155, CVE-2026-118345, and
  CVE-2026-121179 sit on the rendering, bitmap, printing, and
  form-event paths, which bookrack does not drive.
- **deps: `rbook` 0.7.12 brings `quick-xml` 0.42, clearing
  RUSTSEC-2026-0194.** rbook iterates start-tag attributes, so a crafted
  EPUB could slow its own ingest. The same move clears
  RUSTSEC-2026-0195, in the `NsReader` that rbook never constructs, and
  `zip` 9 clears RUSTSEC-2026-0367, -0368, and -0369, in archive
  extraction APIs that rbook never calls.
- **deps: `zstd-sys` moves from 2.0.16 to 2.1.2, clearing
  RUSTSEC-2026-0410.** The advisory covers the allocator shim on
  `wasm32`, a target bookrack does not build, so this clears a lockfile
  advisory rather than fixing anything that reaches a binary. The
  lockfile moves alone. Three advisories against `zstd` 0.13 and
  `zstd-safe` 7, which LanceDB's Arrow IPC and Lance encoding paths
  pull in, stay excepted in `deny.toml`: none of the affected APIs is
  called or compiled, and the fixed releases arrive only with a LanceDB
  on Arrow 60.

## [0.13.0] - 2026-10-24

### Added

- **An error the control plane could not classify is logged on the
  daemon side.** A handler failure matching no known error type, and
  an ops error wrapping an untyped report, were answered as `-32603`
  and recorded nowhere but in the client's reply. The daemon now emits
  one warning for each — `unclassified handler error` with the method
  name and the flattened chain, `unclassified ops error` with the chain
  — so it reaches the rolling log, `bookrack logs`, the `log` event
  channel and the diagnose bundle. The reply is unchanged, and a
  failure the classifier judged a fault is not logged.
- **A failed queue job records why, in parts.** The queue worker runs
  the failure through the classifier the control plane uses for a write
  RPC, and keeps the result on the row as `problem`: summary, detail,
  hint, and `retryable`, the same four parts the error envelope carries.
  `queue.list`, the `last_finished` of `queue.tick`, and the `recent`
  rows of MCP `session.queue_status` carry it; `error` stays as it was.
  The queue document moves to schema 7; a document from an earlier build
  loads unchanged, and an earlier build refuses one this build has
  written, naming both versions. On the command line, `ingest --wait`,
  `papers ingest --wait`, `intake ocr --wait` and `queue wait` name a
  failed job by the recorded summary instead of the whole chain and
  print each distinct hint under the summary line; `queue list --state
  failed` prints the hints under each cause header. Under `--json`, a
  record whose failure was classified carries `problem`.
- **MCP `session.queue_status` says why a job failed, and can list one
  state.** A `recent` row carries `finished_at` once the job has ended
  and `error` when it failed, with a dependency source location
  crate-relative as on the error envelope. The new optional `state`
  argument lists only jobs in that state, under the same cap of ten,
  newest enqueued first; the counts still cover the whole queue, so
  `{"state": "failed"}` reaches a failure that has scrolled out of the
  unfiltered window. A state no row can be in is refused as invalid
  params, with the accepted names in the hint.
- **`bookrack queue wait` re-attaches to queued work.** It waits on
  every job that is pending or running when the queue is read — jobs
  submitted later are not waited on — and ends with the summary and
  exit code `ingest --wait` uses: `5` when any job failed or was
  cancelled. `--job <id>` names jobs instead, by any part of their id,
  and may repeat; a named job that has already finished is reported as
  it ended, so `queue retry` followed by `queue wait --job` reports a
  failure even when the retried job finished first. A paused queue
  with selected pending jobs, or a daemon without a queue worker, is
  refused up front with exit `2` instead of waiting on work nothing
  will run. Both are checked once, when the wait attaches;
  `docs/operating.md` lists what a wait does not see after that.
- **Terminal queue jobs can be retried.** The new control-plane method
  `queue.retry` flips `failed`, `needs_ocr`, or `cancelled` rows back
  to `pending` in place — one row by its id or any part of it, or
  every row in one state — clearing the previous run's error and
  timestamps, so the
  worker re-runs them as fresh submissions. Nothing else in the queue
  document moves, and a paused queue holds the rows until `resume`.
  `bookrack queue retry` is the verb: with no flag it retries every
  `failed` row, `--state needs-ocr` or `--state cancelled` picks another
  state, `--job <id>` picks one row, and the human output lists the
  ids it flipped.
- **`queue list` can show one state, capped, with failures grouped by
  cause.** `--state <s>` keeps the rows in that state and `--limit N`
  shows at most N of them, oldest first; the per-state footer still
  counts the whole queue, and a capped listing says `showing N of M`.
  `--state failed` groups its rows under one header per cause with the
  group's size, so a long failed set reads as a handful of reasons
  instead of a wall of rows. Under `--json` the `jobs` array carries the
  selected rows and the rest of the reply is the daemon's.
- **`distill build` shows which stage of which book is running.** The
  build ran each book's pipeline without a word until the book's stage
  table printed. It now draws `2/5 <slug> [3/7] <stage>` on stderr,
  naming a stage as it starts; with stderr not a terminal it appends
  one such line per stage, and under `--json` or `--quiet` it draws
  nothing. `distill lint` and `distill verify` are unchanged.
- **A book's embedding pass reports how far it has got.** While the
  queue worker embeds a book, `worker.progress` carries `stage: embed`
  with `stage_progress` set to the fraction of the book's chunks
  written to the vector store — always for the first and the last
  batch, throttled in between — so `ingest` and `intake ocr` show a
  percentage during the longest stage instead of a bare spinner. Paper
  jobs report `processing` only.
- **A write's reply names the library it acted on.** Every control-plane
  method that takes the write mutex — the `vectors`, `stamps`,
  `corpus`, `metadata`, `remove`, and `dryrun` writes on both sides,
  and `library.fork` / `mount` / `unmount` — answers with `library`:
  the registry name the call resolved to, which for an unnamed call is
  the default pointer at that moment. The reply kept no trace of it, so
  an operator had nothing but memory to tell which library a write had
  landed on once `library.set_default` had moved the pointer. A reply
  that already carried fields keeps all of them; `library.fork`
  reports the source library. `papers metadata` writes end their
  sentence with `Library: <name>.`
- **`ingest.cancel` returns the full id of the job it cancelled.** The
  method takes a prefix and answered `{ ok: true }`, so the caller
  could not tell which job the prefix had matched; the reply now
  carries `job_id`.

### Fixed

- **Book-side reads on a library that has not ingested yet answer
  instead of failing.** The book catalog is created by `init` or the
  first ingest, so a root that `libraries add` registered and nothing
  wrote to has none; the book reads opened it read-only and surfaced
  the SQLite open failure as an internal error. That took down
  `bookrack list`, `find`, `stats`, `categories`, `ocr-pending`, the
  per-book `show` family, the metadata listings and the audit trails,
  and the matching control-plane methods and MCP tools, while
  `search` and `doctor` on the same root already read it as empty.
  Those reads now probe for the catalog first, the way the paper-side
  reads have since 0.12: listings return an empty page, stats and
  categories count zero, and a per-book read reports the intake as
  unknown. Nothing is created on disk by looking.

- **A registered library whose root carries no identity manifest is
  refused, not served empty.** With a library's root on a volume that
  was not connected, the mount point was an empty directory that
  passed the existence check, and the daemon came up serving it as an
  empty library: searches answered nothing, `status` showed no counts,
  and an ingest wrote a second catalog, corpus, and vector store into
  the mount point, where the volume covered them the moment it came
  back. A registry entry that caches a `uuid` is now served only from
  a root whose `bookrack-library.toml` records that uuid. A root with
  no manifest is refused at bring-up and by `libraries mount`, with
  the hint to reconnect the volume first or re-register the library
  where it now is; a manifest recording another uuid is refused naming
  both. Nothing is locked or written to a refused root. An entry with
  no cached uuid is served as before, and `doctor`'s `registry` row for
  a cached uuid without a manifest now says to reconnect the volume
  before re-registering, since re-registering against an empty mount
  point would mint a new identity for a directory that is not the
  library.
- **An unknown library name is refused with the names that would
  resolve as the hint.** `-32010 invalid library` carried the
  registry's names inside the message, `no library named "x"
  (available: a, b)`, and nothing in `error.data`. The message now
  states only the failure, and `error.data.hint` reads `Use one of: a,
  b.`; against an empty registry it names `bookrack libraries
  register`. The command line prints the hint under the summary line,
  so the names are still shown. The MCP tools' refusal of an unknown
  `library` argument carries the same parts.
- **A dry run no longer announces a library change.** `dryrun`,
  `papers.dryrun`, and the `dry_run` legs of `remove`, `papers.remove`,
  `corpus.rebuild`, `papers.corpus_rebuild`, `vectors.reembed` and
  `papers.vectors_reembed` ended with a `library.changed` event, so a
  subscriber refreshed a library that had not changed. They still take
  the write mutex for the length of the preview — `daemon.state` reads
  `writing`, `mcp.availability` pauses and resumes, and a concurrent
  write sees `-32001 busy` — but the event is published only by the
  writes themselves.
- **A session or data-root lock that the filesystem refuses is no
  longer reported as held by another process.** `bookrack run` and the
  daemon's data-root lock read every failure of the non-blocking lock
  call as a conflict: on a filesystem whose `flock` fails for some other
  reason (a network mount, some FUSE drivers) the error said `bookrack
  session already running` or `bookrack data root already in use`,
  quoted whatever pid the lock file last recorded, and the callers that
  branch on that verdict — the second-instance handoff, the daemon's
  "serve the root unlocked" fallback, `libraries remove --purge` — took
  the conflict branch. Only a lock held elsewhere is a conflict now; any
  other failure surfaces as an I/O error naming the lock file and its
  cause. The conflict message itself no longer ends with the operating
  system's own text for a contended lock.
- **The queue document is written at the binary's schema version.** A
  document an earlier build wrote kept its own `schema_version` through
  every write: the daemon loaded it, added the fields it knows, and
  saved it still labelled as the older version, so an earlier build then
  loaded it and dropped those fields without the refusal the version
  gate exists for. Every write now records the writing binary's version,
  and `queue.list` reports the two versions as equal from the first
  write on — with a queue worker, from the worker's start-up save.
- **A wait no longer reports a daemon that stopped answering when the
  queue merely stopped.** `bookrack ingest`, `papers ingest`,
  `intake ocr` and `queue wait` took a minute without events for a
  daemon that had gone unresponsive and exited `1` with an internal
  error — after `queue pause`, after the worker paused the queue on a
  process-level failure, after `queue cancel` or `queue clear` ended
  one of their jobs without an outcome event, or after a completion was
  dropped because one side fell behind on the stream; and while the
  daemon kept logging they waited forever. A wait now reads the queue
  again about a minute after the last event about one of its own jobs
  (other jobs' events no longer postpone it), at once when either side
  reports dropped events, and at once when the daemon reports itself
  degraded: jobs that ended meanwhile are counted as they ended, and a
  queue found paused with jobs still pending ends the wait with exit
  `2`, the report so far on stdout and the hint to resume on stderr.
  Only a `queue.list` that fails ends a wait as an error now, classified
  as that failure is.
- **The stale-session-lock message no longer tells you to delete the
  lock.** `bookrack run`, `bookrack status` and the offline `doctor`
  repairs ended their advice with `rm <lock>` once the recorded pid
  was gone — but the recorded pid is only the last writer's word, a
  lock still held stays held whoever holds it, and deleting the file
  releases nothing: the next daemon locks a new file and runs beside
  the holder. The message now says the daemon may still be starting,
  points at `lsof <lock>` to list the processes that have the lock
  open, and prints in three parts with a shell-quoted path; `--json`
  carries the detail, the hint and `retryable: true`. The "within 2s"
  it quoted is gone too: the probe allows up to twice that. Exit code
  3 is unchanged.
- **An event subscription no longer drops what arrives as it starts.**
  `events.subscribe` answered before the daemon registered the
  connection for events, and the control client registered its
  receiver only after that answer, so an event published in either gap
  was lost: on the client side the snapshot bundle that follows the
  answer, on the daemon side any `log` or `worker.progress` event, which
  no snapshot replays. `bookrack logs --follow` could miss lines logged
  as it attached. Both ends now register first, and every event
  published after the answer reaches the subscriber, behind the
  snapshot bundle.
- **Paper hits in a long abstract point at the passage they matched.**
  An abstract longer than one chunk — about 1000 characters — is split
  into overlapping chunks, and every chunk after the first recorded a
  `start_char_offset` / `end_char_offset` that counted neither the
  overlap nor the whitespace between chunks, so the span drifted further
  into the abstract with each chunk and could run past its end. Papers
  ingested from now on record the right span. Rows already in a papers
  store keep the old offsets, and `papers vectors reembed` copies them as
  they are: run `bookrack papers vectors reset` once to re-chunk every
  paper from the corpus.
- **Errors, job failures, and logs no longer carry the build machine's
  paths.** A LanceDB error printed the absolute path of the dependency
  source it was raised in, which named the machine that built the
  binary; it reached control-plane and MCP error replies, the failure
  text of queue jobs, `logs.tail`, and the `log` event. Such locations
  now appear crate-relative, and failure text recorded by an older
  build — in the queue document and in the catalog's error columns —
  is shown the same way when it is read. A book's text is left as it
  is.
- **A rebuild on a store too small for the index keeps the index it
  had.** `vectors rebuild`, `papers vectors rebuild`, and the rebuilds
  `index-profile apply` runs now check the table against the index's
  training floor — at least one vector per partition, and `2^num_bits`
  vectors for a PQ codebook — before touching the existing index, and
  refuse with exit `2` and a hint that names what can work on that
  many vectors. Previously the old index was dropped first and the
  build then failed as an internal error carrying LanceDB's own
  message.
- **`index-profile apply` converges in one run when a `brute-force`
  profile changes the model or dimension.** The reset's re-embed builds
  an ANN index on a library that records none, while the plan took the
  reset to leave an exhaustive scan, so apply ran the reset, reported
  that the library "still diverges", and exited `1`; a second apply
  then dropped the index. The plan now follows the reset with `vectors
  drop`, and the self-check passes.
- **A reset refuses a dimension the backend does not produce.** When
  the library's index profile declares `embed.dim`, `vectors reset`,
  `papers vectors reset`, and the resets `index-profile apply` runs
  check the backend's output dimension against it before clearing
  anything — confirming a mismatch with a fresh request — and refuse
  with exit `2` when they differ. The hint names a dimension only when
  the profile would validate at it. Previously the reset re-embedded
  the whole library at the backend's dimension and `apply` then
  reported that the library "still diverges", on every run; that
  report now names both dimensions, and an interrupted `apply` no
  longer offers `--resume` unless the error does.
- **A missing reranker model is no longer always sent to
  `--install-reranker`.** The installer downloads only the pinned
  model into the managed directory, so for a model with no pinned
  download, or a `BOOKRACK_RERANKER_MODEL` naming a file that is not
  there, `bookrack run` and `doctor` used to point at a command that
  could not help. Bring-up now refuses with exit `2` and the route that
  does: fix or unset the explicit path, or point it at the model's GGUF
  file, or serve the model and set `reranker.url`. The model is checked
  before the `llama-server` binary, so this refusal is not hidden behind
  the binary's.
- **`doctor` compares a library's stamps even when its profile fails
  validation, and words the consequence by stamp.** A profile with a
  validation error used to get only that row, with the index never
  compared; both rows now appear, as `index-profile current` shows them.
  The row no longer says the daemon will refuse to start for every
  difference: a different model, algorithm version, or missing stamp
  keeps the daemon from serving a non-empty index, while a different
  declared dimension does not, and the row says a reset checks it
  against the backend first.
- **Profile validation catches three structural mistakes on its own.**
  `index-profile validate`, `index-profile apply`, and `libraries config
  <name> index_profile=<p>` refuse `embed.dim = 0`, an empty embed or
  cross-encoder model name, and an embed backend other than `ollama`.
  The first two were caught only by the model-registry check, so
  `--allow-unknown-model` let them through; the backend was never
  checked, and the daemon embedded through Ollama whatever it said.
- **`index-profile apply` executes on a library named by `--library`,
  `--data-dir`, or `BOOKRACK_DATA_DIR`.** Before running a plan that
  has actions, apply reads the daemon's `status` for the worker flag
  and the queue depth, and that read carried the selection; `status`
  refuses one, so every selected apply with work to do exited `2`
  with `cannot run this command against library` before rendering the
  plan, and only the registry default could be reconciled. The read
  now carries no selection; each action still names the plan's own
  library.
- **`queue.pause`, `queue.resume`, and `queue.clear` answer with
  `ok: true`.** The three replies carried only `paused` (and `cleared`),
  so a client branching on the `ok` field every other write reply
  carries read `null`; `queue.clear` also reports `paused`, which the
  reply always included and the control-plane document now lists.
- **A one-job wait says why the job failed.** `ingest`, `papers
  ingest`, and `intake ocr` on a single source ended with `(failed)`
  and nothing else: the per-job outcome line that carries the error
  is printed only for a batch of several, and the one-job summary
  named the state alone, so the reason was reachable only through
  `--json` or `queue list`. The summary now names the reason:
  `(failed: <reason>)`.
- **`--audit-profile` is refused on `doctor`, `init`, `run`, and
  `rpc`.** The gate that rejects the global flag on a subcommand that
  does not consume it ran after those four had already dispatched, so
  `bookrack --audit-profile strict doctor` printed its report with the
  flag silently discarded, and `bookrack --audit-profile strict run`
  started a daemon that ignored it. The gate now runs ahead of every
  dispatch, and the refusal exits `2` as operator input instead of `1`.
- **The offline `doctor` repairs fail closed on a session lock they
  cannot read.** `--backfill-ocr-derivation` and
  `--close-abandoned-runs` open the catalog for writing, so they are
  refused while a daemon serves the library. The guard read every
  error on the way to the daemon as "no daemon": a lock file that
  could not be read, and a held lock whose daemon did not answer, both
  let the repair open the catalog beside a session that may still hold
  the write handle. The guard now reads the lock the way `bookrack
  status` does. A lock nobody holds still lets the repair proceed; an
  unreadable lock, or a held one naming no control socket, exits `1`;
  a held lock whose daemon does not answer exits `3` with the stale-
  lock remedy; and a daemon that answers refuses as operator input,
  exit `2` where it was `1`. The guard also runs before
  `--install-pdfium` / `--install-reranker`, so a refused repair no
  longer downloads first.
- **A queue submit resolves its library through the registry before the
  job is written.** `ingest.submit`, `glean.submit`, and `intake.ocr`
  took a missing `library` as the library the daemon was brought up
  under, so on a daemon started under a non-default library an unnamed
  submit landed on the primary while every other unnamed call reached
  the registry's default, and a `library.set_default` moved at run time
  never reached the queue. The three also wrote an explicit name into
  the job unchecked, so a misspelt library was accepted with a job id
  and failed at the worker. An unnamed submit now resolves to the
  registry's current default pointer at enqueue time, the row carries
  that name from then on, and a name the registry does not hold is
  refused with `-32010` before any row exists.
- **A tool's `invalid params` reaches a 2026-07-28 client as a
  JSON-RPC error, not an HTTP 400.** A client that negotiates protocol
  version 2026-07-28 is served one request at a time, and on that path
  `rmcp` 3.5.0 answered every `-32602` with HTTP status 400, including
  the ones a tool raises for the caller's input such as an unknown
  `library` selector, so a client that treats a 4xx status as a
  transport failure never read the error. `rmcp` 3.6.0 sends those with
  status 200 and keeps 400 for a request whose `_meta` lacks the
  protocol version or client capabilities. Clients that open a session
  with `initialize` see no change.
- **A `POST /mcp` that is not `initialize` and names no session is
  answered HTTP 400, not 422.** The streamable-HTTP transport asks a
  server that requires a session for 400 here, and `GET` and `DELETE`
  without a session already answered it; through `rmcp` 3.6.0, `POST`
  agrees. A client that initializes first, or that negotiates
  2026-07-28 and carries its protocol metadata on each request, never
  takes this path.

### Changed

- **A refused wait reports what it saw, and a submission's wait is
  judged like `queue wait`.** `bookrack ingest`, `papers ingest` and
  `intake ocr` now read the queue once their jobs are submitted and
  refuse to wait up front, with exit `2`, when the queue is paused
  with their jobs pending or the daemon has no queue worker — instead
  of waiting a minute for the event stream to stall and exiting `1`.
  The jobs stay queued. Every refused wait, `queue wait` included,
  still prints its report: the jobs that had ended as records, and
  the rest by id under a new `unfinished` array in the `--json` shape,
  which a completed wait leaves out. The human summary of a wait cut
  short reads `Ingested 0 of 1 sample.epub in 0.2s (1 still queued)`.
  The hint after a paused refusal now points at `bookrack queue wait`.
- **Re-ingesting a book or paper keeps its review verdict.** An item
  that is `approved`, `acknowledged`, or `rejected` keeps that status,
  its reviewer, and its review time through `ingest` and `papers
  ingest`, with or without `--force`; the run replaces only the audit
  report in the review row's notes. Every ingest used to write the row
  back to `pending`, attributed to the ingest, so a re-ingest — the
  refresh `docs/UPGRADE.md` prescribes after an extractor change — put
  every reviewed item back in the queue. The verdict is not checked
  against the new extraction; `papers metadata reopen` returns a paper
  to the queue.
- **A vector search cannot use fails the ingest instead of being
  stored.** When the embedding backend returns a vector with an
  infinite component, or one whose length is zero or overflows, the
  ingest, re-embed, or reset fails with an error naming the vector's
  position and the backend as the fault, and the batch carrying it is
  not written; batches written before it stay. Such vectors used to be
  stored silently and could not be retrieved by cosine search. A NaN
  component, which the store already refused with an internal error,
  now gets the same reason.
- **Index profiles and `vectors rebuild` refuse more ANN settings no
  build accepts.** `index-profile validate` now rejects zero
  `num_partitions`, zero `nprobes`, a `refine_factor` of zero, a PQ
  `num_bits` other than 4 or 8, and an odd `num_sub_vectors` with
  4-bit codes; a profile carrying one is refused by `index-profile
  apply` and `libraries config <name> index_profile=<p>` as well. `vectors
  rebuild` and `papers vectors rebuild` refuse the same settings, plus
  a `num_sub_vectors` that does not divide the embedding dimension,
  with exit `2` and the field to correct. Previously a zero probe count
  built an index whose searches returned no results, a zero refine
  factor one whose searches failed, and zero partitions crashed the
  build.
- **Models outside the built-in registry can be applied.** The offline
  model registry records what is known about the qualified models, not
  which models may be used. A profile naming an embed model or a
  cross-encoder model it does not list validates on its structure
  alone, and `index-profile apply` and `libraries config <name>
  index_profile=<p>` accept it instead of refusing with `has validation
  errors` and a pointer to a flag neither command takes. The declared
  dimension of such a model is checked against the backend before a
  reset. A listed model must still be declared at the dimension it
  emits, and validation findings no longer name a command-line flag.
  Each write notes what the registry does not know in a `note:` line,
  once per library: a note already shown is not repeated until what it
  says changes, and a `--json` or `--quiet` write neither prints nor
  records it. The record is `advice-seen.toml` beside the registry.

- **Human output prints a job id's last eight characters, and
  `queue cancel` takes any part of an id.** The short id in
  `queue list`, the `ingest --wait` progress lines, and the one-job
  summary was the id's first eight characters, which in a UUIDv7 are
  the high bits of the millisecond timestamp: every job queued within
  the same minute or so printed the same short id, a batch's progress
  lines could not tell its jobs apart, and pasting a listed id into
  `queue cancel` was refused as ambiguous whenever a neighbour was
  still queued. The short form is now the id's random tail, and
  `queue cancel` and `queue retry --job` — `ingest.cancel` and
  `queue.retry` on the control plane — match a fragment anywhere in the
  id, so the full id, its head, and the printed tail all locate a job.
- **A waiting command draws one progress line, about what it waits
  on.** `ingest`, `papers ingest`, and `intake ocr` drew progress by
  rewriting stderr with carriage returns: the queue counts and the job
  stage overwrote each other on one row, any job's progress was shown —
  another terminal's batch included — and a wait that ended in an error
  left the row behind. The line now counts this batch's finished jobs
  against its size, shows the stage of this batch's running job, prints
  a line for each job that finishes when the batch has more than one,
  and is cleared on every exit. Long writes such as `vectors rebuild`,
  `stamps reconcile`, and `dryrun` show their method beside a spinner
  instead of unrelated queue jobs. With stderr not a terminal, the line
  becomes appended lines — one per stage and per finished job — with no
  carriage returns. Nothing is drawn for a wait shorter than half a
  second, or under `--json` or `--quiet`.
- **`worker.progress` no longer names stages the worker cannot see.**
  The event announced `extract` when the worker pulled a job and
  `embed` once the job had succeeded — neither a real stage boundary,
  and a paper job was shown under the same two book-pipeline names.
  It now carries the job's `kind` and announces `processing` once, on
  pull; the job's outcome is read from the `queue.tick` that closes
  it. `extract` is gone, `embed` now arrives only while a book is
  being embedded (see Added), and `ingest` was never emitted.
- **Book-side `metadata` writes return what they recorded.** Each
  answered `{ ok: true }` and printed its sentence on the daemon's own
  stdout, while the same ops call handed an MCP agent the audit row it
  wrote. The control-plane reply now carries the same fields the MCP
  write tools return — `audit_id`, `actor_kind`, `actor_detail`,
  `changed` — plus `book`, the edited `field`, a new contributor's id,
  a re-audit's verdict and confidence, and for `advance`, or an
  `approve` that resumed a parked book, the chunk and batch counts with
  `resumed` saying which. `bookrack metadata` words each as one line
  naming the library, and shows a reply without those fields as it
  came.
- **The vector and stamp writes report what they did.** `vectors
  rebuild`, `drop`, and `reset` and `stamps reconcile`, on both sides,
  answered `{ ok: true }` and printed their result on the daemon's own
  stdout, where a background daemon has nobody reading it. The reply
  now carries it: the index configuration a rebuild built, the kind a
  drop left, the counts a reset re-embedded — this pass's own, so a
  resume reports what it picked up — and the stamps a reconcile wrote.
  The CLI words each as one line naming the library, and shows a reply
  without those fields as it came. A reset that fails partway adds the
  `--resume` rerun to the error's hint instead of printing it on the
  daemon's stderr; one that fails before it changed anything does not
  suggest it.
- **`doctor`'s repair flags are mutually exclusive.** `--rename-envelopes`,
  `--backfill-ocr-derivation`, and `--close-abandoned-runs` each
  return before the report, so two at once resolved by statement order
  with the loser silently dropped; the grammar now refuses the pair
  (exit `2`). `--dry-run` requires one of them: alone, it printed the
  ordinary report as if the flag were absent.
- **`doctor --json` reports its installs.** `--install-pdfium` and
  `--install-reranker` printed nothing under `--json`, so a caller
  could not tell an install from a no-op. Each artifact now prints one
  JSON object ahead of the report: `{ "install": "pdfium" |
  "reranker", "path", "downloaded" }`.
- **`bookrack doctor` and `bookrack diagnose` honour `--library` on a
  running daemon.** `doctor.gather` and `diagnose.run` take an
  optional `library` and are routed like every other library-level
  method: the data root, store, open-runs, backup-dir, and disk rows of
  the doctor report, and the catalog snapshot, audit overlay, and
  landing place of the diagnose bundle, are the named library's. Absent
  a name they follow the registry's current default rather than the
  library the daemon was brought up under. Both commands reported on
  the bring-up library whatever `--library` said: `doctor` because its
  own connection path never settled the flag into a name, `diagnose`
  because the method was filed as process-level. The doctor report's
  daemon-level rows and the bundle's logs and crash reports are the
  process's whichever library is named. The `diagnose.run` result
  echoes the resolved name as `library`.
- **Diagnose bundle schema 5.** `manifest.json` and `env.txt` name the
  library the bundle describes, and the scrubber folds the roots of
  every library the daemon serves and the daemon state directory to
  placeholders, not only the selected library's root — a shared log
  line about one library carries that library's root into another's
  bundle. See `docs/UPGRADE.md` for what an older bundle may carry.
- **`doctor` writes nothing to stderr when it falls back.** A session
  lock that could not be read, or a daemon that did not answer,
  produced a line of prose on stderr before the in-process report. The
  report's own reporter row already says which path produced it and
  what it found at the lock, so the prose is gone and `--json` output
  is the report alone.
- **The MCP `session.info` card lists each mounted library with its own
  root.** `libraries` was a list of names and `data_dir` the root of
  the library the daemon was brought up under, while `default_library`
  followed the registry's default pointer, so on a daemon started under
  a library that is not the default, or after `library.set_default`,
  the card paired one library's name with another's root. `libraries`
  is now one row per library the session has mounted — `name`,
  `data_dir`, `default` — and the top-level `data_dir` is gone;
  `default_library` names the row marked `default`. A client that read
  `data_dir` takes it from that row.
- **`bookrack verify` checks the paper stores and `reference.db`.** The
  report covered the book pipeline alone, so a paper store that did
  not verify, a paper whose stored file was gone, or a `reference.db`
  this build cannot read went unreported and the command exited 0.
  `verify.run` now returns the paper pipeline's findings under
  `papers`, under the same field names the book side keeps at the top
  level, plus `reference_missing`, `reference_schema_ok`, and
  `reference_schema_error`; the book-side fields are unchanged.
  `bookrack verify` judges the paper side by the book side's table and
  exits 1 on a `reference.db` that does not open read-only at this
  build's schema version, an older one included. `not_initialised` now
  means no database at all: a root holding only paper stores or only
  `reference.db` was reported as uninitialised, and its stores went
  unchecked.

### Deprecated

- **`index-profile validate --allow-unknown-model` has no effect.** A
  model outside the registry is no longer a validation error, so the
  flag only prints a deprecation warning; it is removed in the next
  minor release. It used to skip the dimension check for listed models
  as well, and that check now applies with or without it.

### Removed

- **The desktop shell.** The `crates/app` Tauri shell, which never
  shipped in a release artifact, is deleted together with its build
  and CI dependencies. The CLI and the MCP server are the complete
  front-end surface; the setup wizard keeps its `WizardDriver` trait
  so another driver can reuse it.
- **`tray.focus` and the GUI launch mode.** The `tray.focus`
  control-plane method is gone: `daemon.methods` no longer lists it
  and a call answers `-32601 method not found`. `RuntimeOpts.
  launch_mode` and `LaunchMode` leave the runtime API, and the `gui`
  caller is retired, so no new audit row carries
  `actor_detail = "gui"`; rows already recorded keep the value.
- **The `bookrack-mcp` binary.** It served the same MCP endpoint as
  `bookrack run` from a second entry point with no tests of its own,
  and it had drifted from the first: it did not exit after
  `bookrack quit` or the `session.shutdown` tool, reported three of
  the four bring-up refusals as a one-line `Error:` at exit 1, and
  exited 1 with the raw lock error when started beside a running
  session, although the 0.4.0 notes said it shared `bookrack run`'s
  re-entry behaviour. `bookrack run` is the one daemon entry point;
  it always runs the queue worker, so `--with-queue-worker` has no
  counterpart. Release tarballs bundle `bookrack` alone. A host that
  embeds the runtime without a queue worker still receives `-32002`
  on queue-bound writes.

### Security

- **deps: `rustls` moves from 0.23.45 to 0.23.46, clearing
  GHSA-w44r-93j7-qv28, GHSA-c8m5-c952-6cm4, GHSA-vp88-798v-h67f and
  GHSA-h2v8-394m-p7vv (RUSTSEC-2026-0346 to -0349).** The one that
  applies here (low) lets a network attacker answer one connection
  attempt with an unauthenticated ServerHello and so downgrade later
  connections to the same host to classical-only key exchange. `rustls`
  is the TLS stack of every HTTPS client in the workspace: the PDFium
  installer's download, and an Ollama or reranker endpoint configured
  with an `https://` URL. The other three need a custom session store
  that formats session values with `Debug`, Encrypted Client Hello, or
  the `brotli` feature, none of which bookrack uses. `reqwest` accepts
  the patch release, so the lockfile moves alone.
- **deps: `rustls-webpki` moves from 0.103.15 to 0.103.16, clearing
  RUSTSEC-2026-0382 (CVE-2026-111943), and `webpki-root-certs` from
  1.0.7 to 1.0.10, clearing RUSTSEC-2026-0383.** Both concern emSign
  intermediate certificates that are now distrusted and whose private
  keys are known: affected versions may accept a server certificate
  path through one of them when the trust anchors allow it, and 0.103.16
  rejects such paths. On Linux the same HTTPS clients verify against the
  system trust store through `rustls-webpki`, so a store that still
  carries the emSign root was exposed; on macOS and Windows the
  operating system verifies the path. `webpki-root-certs` resolves only
  for WebAssembly builds of `rustls-platform-verifier` and never
  compiles into a bookrack binary, so its move clears a lockfile
  advisory. The lockfile moves alone.
- **deps: `h2` moves from 0.4.14 to 0.4.20, clearing
  GHSA-q83h-524g-xf6h (RUSTSEC-2026-0258).** The advisory (low) is
  unbounded memory growth from empty HTTP/2 DATA frames queued on a
  stream the application does not drain. `axum` is taken with HTTP/1
  only, but `reqwest` 0.12, which `lancedb` pulls in, enables HTTP/2 in
  the shared `hyper` stack, so the connection builder behind `/mcp` also
  accepts prior-knowledge HTTP/2. The endpoint binds to loopback by
  default and browsers do not open such connections, so the reachable
  callers were local processes. 0.4.20 is taken over the first fixed
  release because 0.4.17 to 0.4.19 rework the DATA-frame budget 0.4.16
  introduced. The lockfile moves alone.
- **deps: five crates reached through `lancedb` move to patched
  releases.** `rkyv` 0.8.18 clears RUSTSEC-2026-0233, -0234 and -0235
  (use-after-free and out-of-bounds reads on crafted archives),
  `memmap2` 0.9.12 clears RUSTSEC-2026-0186 (an unchecked pointer offset
  in the range-advise and range-flush calls), `crossbeam-epoch` 0.9.21
  clears RUSTSEC-2026-0204 (an invalid pointer dereference in a
  `fmt::Pointer` impl), and `event-listener` 5.4.2 and `anyhow` 1.0.104
  clear the soundness advisories RUSTSEC-2026-0221 and
  RUSTSEC-2026-0190. `rkyv` and `memmap2` serve the tokenizer
  dictionaries of LanceDB full-text search, which bookrack does not
  build, and no crate here calls the affected APIs of the others, so
  this clears advisories from the tree rather than fixing anything
  observed in bookrack. The lockfile moves alone.
- **deps: `quinn-proto` moves from 0.11.16 to 0.11.19, clearing
  RUSTSEC-2026-0338 to -0342.** These are remote panics and memory
  exhaustion in QUIC frame handling. The crate resolves only through
  `reqwest`'s optional HTTP/3 path, which this workspace does not
  enable, so it never compiles into a binary; this clears a lockfile
  advisory.
- **deps: the bundled SQLite moves from 3.53.1 to 3.53.2, through
  `rusqlite` 0.40.2.** The patch release hardens FTS5 and FTS3 against
  corrupt records, fixing several buffer overreads and overwrites; the
  `refs` crate's trigram sidecar indexes are FTS5 tables. It also
  corrects some query results involving `COLLATE`. No advisory is
  published for these fixes. `rusqlite` 0.40.1 also escapes the name
  passed to `Savepoint::with_name`, which bookrack does not call. The
  database file format is unchanged and no migration runs.
- **deps: `ctutils` moves from 0.4.2 to 0.4.5, clearing
  RUSTSEC-2026-0385.** Its mask generation and its `u128` comparisons
  could compile to branches on secret values. The crate resolves only
  through the default features of `zip`, AES encryption and LZMA among
  them, which the `bookrack-extract` tests take to write EPUB fixtures;
  the EPUB reader takes `zip` with deflate alone, so `ctutils` never
  compiles into a binary and this clears a lockfile advisory. The
  lockfile moves alone.

## [0.12.0] - 2026-10-17

### Added

- **A daemon brought up on an unregistered root with an identity
  manifest registers it and serves the registry.** `bookrack run
  --data-dir <root>` (or the data-root variable, or the portable
  layout) on a root the registry did not know served that root alone,
  anonymously, however complete its manifest. Bring-up now records the
  root under its manifest name, leaves the `default` pointer as it
  was, and comes up serving every registered library, as it would had
  `libraries add` run first. A root with no manifest, an unreadable
  manifest, or a name another root already holds is still served
  alone, with the reason in the daemon log. `daemon.status` reports
  the names a session registered as `auto_registered`, and
  `bookrack status` shows them on a `registered_at_startup` row; both
  are empty on the next start, which finds the entry in place.

- **`-32018 STATE_UNUSABLE`: a store this build cannot serve has its
  own error code.** A catalog or corpus written by a newer schema or
  demanding a newer reader, an index without build stamps or with
  stamps that disagree with this build, and a vector sidecar naming an
  unknown ANN kind or a mismatched dimension all answered `-32603`,
  which tells a client to report a bug, and the CLI exited 1 on them —
  while every one of them has a next step that is the operator's to
  take. Those nine conditions now answer `-32018`, bare or through any
  pipeline wrapper, with the step in `error.data.hint`: run a newer
  build, `bookrack corpus rebuild`, `bookrack vectors reset`,
  `bookrack vectors rebuild`, or `bookrack stamps reconcile`. The CLI
  exits 2 on the code, as it does for caller input, through a variant
  of its own that keeps the hint. `docs/control-plane.md` adds the
  code to the list, the write-class mapping, and the exit-code table.

- **`bookrack diagnose` bundles now cover the paper stores, the
  reference store, and the queue document.** A bundle carried the book
  pipeline's three stores and nothing else, so a fault in the paper
  catalog, a `reference.db` from another schema, or a queue document
  the daemon refuses to start on left no trace in it. The paper
  catalog, corpus, and vector sidecar now land under `papers/` in the
  same shapes as their book-side sections; `refs/summary.json` records
  each distilled book's build provenance — schema, parser, build time,
  intake, entry and warning counts — and the entry and overlay totals,
  without any bibliographic column; `queue/queue.json` is the daemon's
  queue document re-serialised through the scrubber, so job paths are
  redacted like every other path. A store that is missing or cannot be
  opened records that in `open-error.json`, as the book sections
  already did; a queue document from a newer binary is reported as
  refused, with both versions named, rather than as malformed.

- **`library.categories`: the library-wide category distribution.** A
  new control-plane method and MCP tool return every category tag with
  the number of books carrying it, most-used first, plus the books no
  tag reaches and the registry total. It is the browse entry the
  `categories` filter of `library.find_books` lacked: that filter asked
  the caller to name a tag without any way to see which tags the
  library carries, and a library nobody has tagged answered every such
  call with an empty page that read like "no such books". The
  distribution shows the vocabulary before the filter is used, and an
  untagged library reports itself as one — every book under
  `uncategorised`. Reachable from the CLI as `bookrack rpc call
  library.categories`; `find_books`'s tool description now points at
  it.

### Changed

- **An index-profile file from an earlier schema still loads.** The
  loader refused any `schema_version` other than its own, so the first
  bump of that constant would have rejected every user-written profile
  in both directions, with no migration to run. It now reads its own
  schema and every earlier one, the way the library manifest does, and
  refuses only a file from a later one, naming both versions. A bump
  that changes the shape ships a reader for the previous schema in the
  same change; `docs/UPGRADE.md` carries the row.

- **`bookrack --help` opens with the first run.** The trailer named
  `run`, `rpc list`, and `doctor` but never `bookrack init`, the step
  everything else assumes. It now says what `init` does and follows it
  with the same three-command sequence the wizard's closing screen
  prints, rendered from the same list, so the two surfaces cannot
  drift apart in wording.

- **`doctor` and `library.info` state what happened to a registry
  default a path-class selection passed over.** The data-root row
  called the default "shadowed by" the flag or variable, which on a
  daemon serving the whole registry is not so: an unnamed call still
  reaches that default. Both surfaces now say which source selected
  the root and where the default points; the row keeps its remedy.

- **`bookrack runs show` reads its `profiles:` section from the run's
  rollup instead of re-counting the audit tables.** The rollup row a
  run materialises at close (`n_books`, `n_papers`, the histograms)
  never moved, but the profile buckets beside it were counted live on
  every `show`. Both audit tables hold one projection row per item,
  rewritten by whichever run judges the item last, so after a
  `glean --force` or a per-item re-audit the buckets of the earlier run
  lost rows while its `n_papers` did not, and the two disagreed on the
  same screen. `compute_run_summary` now stores the buckets as a JSON
  column on `pipeline_run_summary`, and `runs show` renders that
  snapshot. Rollups materialised before this build carry no snapshot;
  for those the command still counts live and labels the section
  `profiles (counted now, not at run close)` with a note that the
  numbers need not add up. `pipeline_run_id` on an audit row is
  documented as the pointer to the pass that judged the item last, not
  as run membership. Catalog schema advances to `user_version` 17.

- **`bookrack distill build --dry-run` registers its run as
  `distill_dryrun`.** A preview used to open a `pipeline_runs` row under
  `distill_build`, so `bookrack runs list` showed a rehearsal and a
  build that wrote `reference.db` as the same command, and a
  `--command distill_build` filter counted both. The preview now
  carries its own name, matching `dryrun` and `papers_dryrun`; it still
  writes its `book_distill_audit` rows, and `runs show` still renders
  them. Existing rows keep the name they were written under.

- **`bookrack verify` now judges its report, and prints it for a
  reader.** Since 0.4.0 the command fetched the report over the control
  plane, printed it as JSON, and exited 0 whatever it said — a catalog
  whose schema failed verification and a healthy one returned the same
  code, so the exit-code table gave scripts nothing to branch on, and
  the renderer that used to draw the report for a person was never
  called. The command now renders the report as text (the raw result
  stays available under `--json`) and exits `1` when a finding says the
  library is damaged: a store that does not verify or cannot be read
  (`catalog_schema_error`, `corpus_schema_error`, `intake_scan_error`),
  an unreadable vector sidecar (`vectors_meta_error`), one store missing
  while the other is present, or an intake row whose file is gone
  (`missing_intake_files`). An uninitialised root, a library that never
  built its vector index, and any amount of churn exit `0`: not built
  is not broken. The report is drawn before the exit code is set, so
  the exit code adds no line of its own. Scripts that parsed the
  default output as JSON pass `--json`. The exit-code table in
  `docs/control-plane.md` gains the source.

### Fixed

- **The MCP `library.info` card describes the library it was asked
  about.** With several libraries served, a call carrying `library`
  took its counts from the selected library but its identity
  (`data_dir`, `library_name`, `resolution_source`,
  `embed_model_configured` and the registry-identification fields)
  from a snapshot of the library the daemon came up on, so one card
  paired one library's counts with another's root. The MCP tool now
  builds the card's identity from the selected library, as the
  control-plane method already did; only the MCP listener address, a
  property of the process, still comes from the snapshot.

- **A running daemon stops returning the rows of a removed book.**
  The vector store handle the daemon keeps warm for search was opened
  on a LanceDB connection that never checked for versions committed by
  other connections, so `remove`, `vectors rebuild`, and every other
  command that writes the store through its own handle left the search
  path reading the table as it stood at startup. Status reads, which
  open a fresh handle per call, reported the removal while search kept
  serving the removed book's chunks with an empty breadcrumb, and only
  an unmount and mount of the library brought the two into agreement.
  The store now opens its connection with a zero read-consistency
  interval, so every read resolves the latest on-disk version first.

- **Paper-side reads on a library that has not gleaned yet answer
  instead of failing.** The paper catalog is created by the first
  glean, so a library that has only ingested books has none; the paper
  reads opened it read-only and surfaced the SQLite open failure as an
  internal error. That took down `bookrack list` in its default scope,
  `bookrack stats`, every `papers` read, and the MCP `library.stats` /
  `library.list_papers` family. Those reads now probe for the catalog
  first: listings return an empty page, stats count zero papers in
  every status, and a per-paper read reports the intake as unknown.
  Nothing is created on disk by looking.

- **`bookrack init` reports a refusal as one line with a hint, at
  exit 2.** The wizard's refusals — `--non-interactive` without
  `--data-dir`, a data root inside the application bundle, a path that
  is not a directory, a root that already holds a library, Ollama
  unreachable or the model not pulled — were the one family of
  predictable failures the binary printed as a cause chain at exit 1.
  They are now typed, carry the same summary / detail / hint the other
  refusals do, and classify like them: `--json` gets the structured
  object, and the Ollama cases use the daemon preflight's own wording,
  so the two surfaces cannot disagree about the same host.

- **The setup wizard's closing screen offers commands that can be
  followed.** `bookrack init` closed on three suggestions of which none
  worked as written: `bookrack query`, a verb the binary does not
  carry; `bookrack ingest`, with no word that it needs a running
  daemon; and `bookrack-mcp`, which cannot run beside the `bookrack
  run` the README asks for. The screen now ends on the first-run
  sequence in the order it has to run: `bookrack run` in one terminal,
  `bookrack ingest` in another, then `bookrack search`. The sequence is
  one list in the grammar crate, and a test parses every step against
  the binary, so a step naming a verb the surface has dropped fails the
  build rather than the operator.

- **`bookrack query` is answered with `bookrack search`.** The typed
  name fell through to clap's similarity tip, which offered `verify`
  and `queue`; it now points at the verb that does what the word asks,
  as the other common read names already do.

- **A data root carrying a registered library's identity at another
  path is refused, not followed.** Resolving `--data-dir` or
  `BOOKRACK_DATA_DIR` matched the root's manifest uuid against the
  registry and claimed the entry's name whatever path the entry
  recorded, so `bookrack run --data-dir <copy>` came up serving the
  registered root instead of the one named, and `info` and `doctor`
  reported the copy under the original's name. Such a root now stays
  anonymous on every local surface, and `bookrack run` refuses it
  before opening anything, naming both paths and the two
  `libraries add` forms that resolve a move and a copy. A root at the
  path its entry records is claimed as before.

- **Refreshing a registry entry no longer chooses the default
  library.** Every registry entry write set the `default` pointer when
  none was recorded, so after `libraries remove` cleared it, the next
  `index-profile apply`, `libraries config` edit, or `libraries scan
  --register` picked a default on the operator's behalf without saying
  so — the scan by whichever root its walk reached first. Those writes
  now record the entry alone, and a scan that leaves the registry
  without a default says so and names `libraries default`.
  `libraries add`, `libraries register`,
  `libraries fork`, and `bookrack init` still make a first library the
  default when none is set, as before, and `libraries add` still says
  so.

- **Registry entries record absolute data roots.** `libraries add`,
  `libraries register`, `libraries scan --register`, and
  `index-profile apply` wrote the path they were given, so a root
  typed as `./lib` was recorded as `./lib` and resolved against
  whatever directory the next invocation happened to run from. A
  relative path is now joined to the working directory once, where
  the data root is resolved, and the registry writer refuses a
  relative root outright; `libraries fork` resolves a relative
  `--data-dir` against the operator's working directory before
  sending it to the daemon, where it was rejected. The lock file,
  `daemon.status.data_dir`, and every reported path carry the same
  absolute form.

- **MCP tools classify their failures the way the control plane
  does.** Every tool mapped an ops error to `-32603` unless a hand-
  written arm picked it out, so a write against an unknown intake, a
  store written by a newer schema, an embedding model the backend does
  not hold, and a vector-store refusal of a build parameter all told an
  agent to report a bug. The tools now hand the typed error to the
  shared mapping layer: those conditions answer `-32602` or `-32018`
  with the detail and hint the control plane carries, and a condition
  takes the same code on both surfaces. An id that resolves to nothing
  is still a `null` body. `docs/control-plane.md` states the rule in
  the MCP tool surface section.

- **The `library.*` read proxies classify their failures the way the
  write handlers do.** Each read proxy hand-picked its error code and
  defaulted to `-32603`, so a condition the write side reported as
  caller input — an `index_profile` reference naming no defined
  profile, an embedding model the backend does not hold, a vector-store
  refusal of a build parameter — came back from `library.info`,
  `library.search`, and the other read methods as an internal error,
  with the detail and hint the write side carries dropped. The proxies
  now route through the shared mapping layer: those conditions answer
  `-32602` with their detail and hint, a store this build cannot serve
  answers `-32018`, and a node addressed with the wrong read shape
  keeps its `-32602`. An id that resolves to nothing is still a `null`
  body. `docs/control-plane.md` renames the mapping section to cover
  both classes.

- **A store refusing caller input is reported as caller input through
  every pipeline wrapper.** The write-class error mapping recognised
  the ops, ingest, and glean wrappers but classified only their own
  variants; a vector-store, catalog, or corpus refusal those wrappers
  carried fell to the wrapper's residual `-32603`, and the same
  refusal raised bare by a command fell to the residual channel. An
  IvfPq build missing `num_sub_vectors`, an ANN build asked of the
  brute-force kind, a quantization too coarse for the embedding
  dimension, a non-positive intake id, and a derived text re-pointed at
  another source now answer `-32602` whether bare or wrapped, and each
  carries its next step in `error.data.hint`. Store faults keep
  `-32603`; their summary no longer leads with the wrapper's own text
  (`catalog error: `), since the leaf is rendered from its own chain.
  `docs/control-plane.md` lists the five under the write-class mapping.

- **`library.info` now says why `vectors_meta.json` could not be read.**
  The `vectors_error` field of the book and paper sections carried
  only the outer message, `vectors_meta parse error` or `vectors_meta
  IO error`, while the parser's or the filesystem's own reason was the
  error's source and was dropped. Both now carry the flattened chain,
  the same way `bookrack verify`'s `vectors_meta_error` already did.

- **A node whose parent lies in another book is rejected at the write
  boundary.** The corpus checked that a node's own id sat in its book's
  partition but never looked at its `parent_id`, so a parent edge into
  another book was accepted. That column cascades on delete: removing
  the other book would have taken this book's subtree with it, silently.
  No shipped ingest path builds such an edge; the check closes the gap
  for the ones that follow, with the same `InvalidNode` error the
  partition rule already raises.

- **`bookrack verify` now says which table and column a schema
  mismatch is in.** `catalog_schema_error` and `corpus_schema_error`
  carried only the outer message, `catalog schema verification failed`,
  while the verifier's per-table report — the table, each column or
  index that differs, and what the build expected — was the error's
  source and was dropped. Both fields now carry the flattened chain,
  the same way `intake_scan_error` and `vectors_meta_error` already
  did.

- **An OCR product that opens with a UTF-8 byte-order mark is no longer
  rejected as having content before its first page marker.** The
  marker scan only recognised a marker at offset 0 or right after a
  newline, so the three BOM bytes many Windows text tools and OCR
  post-processing scripts prepend pushed the first marker off its
  anchor. The scan then took the next marker as the first and reported
  the whole first page — a well-formed marker line included — as
  `content before the first page marker`. In a `page_*.md` directory a
  BOM at the head of a later file was worse: that page's marker went
  unrecognised and its text folded into the previous page, which the
  page-count check then reported as a missing page. A leading BOM is
  now dropped ahead of the frontmatter fence, a marker preceded only by
  byte-order marks on its line is anchored, and the mark itself lands
  in no page's body. The canonical text the intake's `source_sha256`
  is computed over is unchanged, so an already registered product
  keeps its identity.

- **A distilled entry whose anchor opens with a CJK character no longer
  overwrites its neighbours.** The `split_at_first_cjk` stage cut the
  anchor at its first CJK character and kept the part in front as the
  headword, so an anchor with nothing in front — a pure-CJK entry in a
  latin-headword book, or one whose latin head the OCR lost — produced
  an empty headword and an empty `entry_key`. Every such entry in a
  book then landed on the same `(book_slug, entry_key)` row, each write
  replacing the last, while the run reported the full split count. The
  stage now keeps the whole anchor as the headword and stamps the new
  `anchor_without_latin_head` quality flag (severity `warn`), so the
  entry survives with a key of its own and `reference_lookup` can
  filter it by severity. As a floor under every stage, `reference.db`
  refuses an entry with an empty key outright instead of letting it
  into the conflict clause; a `distill build` that produces one now
  fails with the book and headword named.

- **`bookrack verify` now says why a catalog it could open could not be
  read.** The intake count and the missing-file scan were both taken
  with `.ok()`, so a store whose schema verified but whose rows could
  not be read dropped the two counts and the reason for them together:
  the report showed a pair of absent fields and nothing else, which a
  reader cannot tell from a check that was never run. The report now
  carries `intake_scan_error` — the cause chain, flattened — whenever
  either read fails, and the counts it feeds stay absent. A catalog
  that reads back is unchanged.

- **One damaged log file no longer costs the whole diagnose bundle.**
  `bookrack diagnose` read each log file and crash report as UTF-8 and
  propagated a decode failure out of the collector, so a single file
  holding invalid bytes ended the run with `stream did not contain
  valid UTF-8` and produced no bundle at all. This landed on the worst
  possible class of file: a process killed mid-write leaves a
  half-written record at the tail of exactly the log or crash report
  the bundle is being assembled to explain. Both collectors now decode
  lossily and treat a per-file failure the way an unreadable source
  directory was already treated — the file is skipped, the rest of the
  bundle is written.

  Nothing degrades silently. A section that could not copy a file
  verbatim writes `<section>/read-notes.json` naming each one and its
  state: `lossy-utf8` (in the bundle, decoded with substitutions),
  `unreadable`, or `unwritable` (absent from the bundle). A section
  with nothing to report writes no such file.

  The scrubber changed with it, which moves the bundle's
  `schema_version` from 3 to 4. Rule 5 hashes runs of two or more CJK
  characters, so the U+FFFD a lossy decode leaves behind would have
  split a redacted run into single characters the rule passes
  through — the damaged file would have carried a book title into the
  bundle in the clear. A U+FFFD inside a run now continues it, and is
  excluded from the hashed span so a damaged run and a clean one
  produce the same token. See `docs/UPGRADE.md` for what the bump
  means to a reader of an older bundle.

- **A malformed OCR page marker is rejected instead of quietly costing a
  page.** The marker scan looked for the `(sheet ` and `) -->` parts of
  `<!-- page <label> (sheet <n>) -->` anywhere after the marker's
  opening, not just on the marker's own line. A marker missing one of
  them therefore borrowed the part from a marker further down the text:
  the page it headed vanished from the extraction, and if its body
  happened to quote a marker inline, that quoted marker's sheet number
  was paired with text belonging to the page before it — a citation
  pointing at the wrong page. Both searches are now bounded to the
  marker's line, which is the assumption the scan already made when it
  refused to recognise a marker quoted mid-line, and the error names the
  offending line.

  Ingest's coverage check caught the plain missing-page case as `OCR
  product is missing pages`, so the usual symptom was a re-OCR that
  changed nothing; with `--allow-partial`, or an explicit expected page
  count, nothing caught it.

### Security

- **deps: `rmcp` moves from 1.7.0 to 3.5.0, clearing
  GHSA-9pj6-vhgr-3mwh.** The advisory (high) is a session-table leak in
  the streamable-HTTP server transport: a well-formed JSON-RPC `POST`
  that is not an `initialize` request allocated a session before the
  body was validated and never released it, so every such request grew
  the daemon's memory for the life of the process. The `/mcp` endpoint
  hosts exactly that transport with the default session manager; it
  binds to loopback by default, so the reachable callers were local
  processes and browser pages. The other advisories cleared by the same
  range concern the client transports and OAuth, neither of which the
  daemon enables. The wire format a legacy client sees is unchanged:
  `initialize` and `mcp-session-id` sessions remain the default path,
  and clients that negotiate protocol version 2026-07-28 are served
  statelessly, one handler per request, as the new specification
  requires.

## [0.11.0] - 2026-08-08

### Added

- **A running daemon mounts and unmounts libraries.** The set a daemon
  serves used to be decided once, at bring-up: a library registered
  afterwards was invisible to it until a restart, and a root it held
  could only be released by stopping it. `bookrack libraries mount
  <name>` opens a registered library and starts serving it; `bookrack
  libraries unmount <name>` stops serving one and gives its data root
  back. Neither needs a restart.

  Mounting runs the same checks bring-up runs — a root another mounted
  library already claims, an index profile that disagrees with the
  served set on the reranker stage, an embed backend that cannot serve
  — so a library that starts cleanly also mounts cleanly. It takes a
  registry name, never a path: registering a root stays `bookrack
  libraries add`.

  Unmounting refuses three libraries, each because the daemon would
  otherwise go on describing something it no longer serves: the
  registry default, which is where every unqualified command goes; the
  library the daemon came up under, which is what `bookrack status`
  reports it as; and a library with queue jobs still to run, which
  would fail on their next pull. The root is released once any call
  still using that library finishes, so it may come free a moment
  after the command returns.

  This is what `bookrack libraries remove --purge` needed: purging a
  root a daemon serves no longer means stopping the daemon, only
  unmounting that one library.

- **A forked library is served without a restart.** `bookrack
  libraries fork` mounts the clone it just built, so the new library
  answers on the same command. A clone the daemon cannot serve is
  still built and registered — undoing it would delete data to report
  a serving problem — and the command says so, naming the reason and
  the `libraries mount` that finishes the job. The next steps it
  prints are the operator's now; they used to be written to the
  daemon's own terminal, where the person who typed the command never
  saw them.

- **`bookrack libraries default` reaches the running daemon.** The
  pointer has two homes — the registry file and the cache a daemon
  seeds from it at start — and the command wrote only the file, so the
  listing reported the new default while every unqualified command
  kept reaching the old library. It now hands the change to the daemon
  when one is listening; the daemon writes the same file and follows
  the pointer immediately. With nothing listening it writes the
  registry directly, as before. A library the daemon is not serving is
  mounted rather than refused, so the pointer is no longer confined to
  whatever happened to be mounted.

- **Three verbs read across both pipelines.** `bookrack list`,
  `bookrack find`, and `bookrack search` read the book catalog and the
  paper catalog together, so a page covers the library rather than one
  pipeline. `--scope` narrows any of them to `book` or `paper`, and
  defaults to both; the per-pipeline namespaces stay and mean the same
  thing.

  `list` and `find` page each side separately — `--limit` and
  `--offset` apply per side, and each side reports its own total.
  `find` takes the filters both catalogs share, plus the ones only one
  of them has: `--format` on the book side, `--year` / `--venue` /
  `--doi` on the paper side, each requiring a `--scope` that names its
  own side. A scope reaching the other side is refused before anything
  is sent, naming the catalog that carries the column. `search` ranks
  both corpora against one query and has no paging; a merged search is
  not recorded in the retrieval sidecar, since its results span two
  corpora that no single fingerprint describes.

  Under the rows is the library they came from. `--json` is assembled
  by the command rather than forwarded: `items` carries the rows of
  every side that was read, each naming its own kind and the id that
  addresses it. See [Browsing and searching both
  catalogs](docs/operating.md#browsing-and-searching-both-catalogs).

  `bookrack papers find` gains the three shared filters it was missing
  (`--contributor-role`, `--language`, `--status`), so it and `--scope
  paper` are the same query.

- **`bookrack show <kind>:<id>` reads one item, whichever pipeline it
  belongs to.** Books and papers are two catalogs numbering their
  intakes independently, so `101` names one of each and a bare number
  cannot address either without a namespace to fix it. An item id now
  carries its own kind — `book:12`, `paper:101`,
  `reference:name_alpha/smith` — and the top-level `show` reads
  whichever the id names. It is the first read verb on the book side of
  the external command line; `bookrack papers show` stays, and means
  the same thing.

  A card names the library the record came from, so an item read on a
  multi-library daemon is not left ambiguous. An id whose kind has no
  read path yet says so and points at the surface that does carry it,
  rather than at a command that would fail.

  The same `<kind>:<id>` form is accepted everywhere a `bookrack
  papers` command takes an intake id — `paper:101` as well as `101` —
  and a `book:12` there names the other catalog and is refused while
  arguments are read. It is also what listings print, so an id copied
  out of one command can be pasted into the next. See [Naming an
  item](docs/operating.md#naming-an-item).

- **`--library` now travels with the call.** The flag named a library
  and then stopped at the CLI: every control-plane method that takes a
  `library` parameter was reached without one, so the daemon resolved
  the registry default and the flag survived only as an assertion that
  the running daemon served the same library. It is now put on the
  wire — under `library` for every routed method, and under `name` for
  `library.info`, whose own parameter predates that spelling.

  A method that reports on the daemon rather than on a library —
  `status`, `doctor.gather`, `libraries list` — cannot honour a
  selection, and naming one on such a command is now **refused** with
  the reason and what to run instead, rather than silently answering a
  question about a different library. Methods that describe the
  process (`diagnose`, the queue verbs, `logs`) are unaffected: a
  selection there is meaningless, not wrong.

  A `library` the caller wrote out by hand always wins, so `bookrack
  rpc call` stays an escape hatch.

- **`bookrack libraries list` marks which libraries the daemon
  serves.** The listing reads the registry file, so it shows every
  registered library whether or not a daemon is running — and gave no
  way to tell those two sets apart. A `served` column now marks the
  entries a running daemon holds; the sets differ whenever the daemon
  came up on a root the registry does not name, because such a daemon
  serves that root alone. With no daemon answering, the column is
  absent rather than a column of noes: nobody was asked, which is a
  different answer from nobody serving them.

- **`daemon.status` reports every library the daemon serves.** A new
  `served` array carries one row per mounted library — `name`,
  `data_dir`, `default`, `primary` — so a client can see the whole
  served set, which library an unnamed call resolves to, and which one
  the daemon came up under. Those last two are separate bits: a daemon
  started under a library that is not the registry's default carries
  them on different rows. The existing `library` and `data_dir` fields
  keep their meaning, the primary's identity.

- **`daemon.methods` reports how each method takes a library.** Every
  row gains `selection` (`routed` / `process` / `unrouted`) and
  `library_key`, so `bookrack rpc list` — and any other client — reads
  which methods act on one library, and under which parameter, off the
  daemon instead of keeping a list of its own.

- **Every paper curation edit now leaves an audit row.** `papers
  metadata set` / `clear` / `void` / `ack` / `approve` / `reject` /
  `reopen` / `contributor-add` / `contributor-remove` each append one
  `metadata_audit` row to the paper catalog, carrying who made the
  edit, the field, the value it replaced, and the reason when one was
  given. Until now the paper side wrote the change and nothing else,
  so a corrected title left no record that anyone had corrected it,
  and the two questions the book side has always answered — who
  edited this, and what did it say before — had no answer on a paper.

  The edit is attributed to the surface that made it, so an agent
  editing over MCP and a curator editing at the CLI are told apart in
  the trail rather than both recorded as `human`. Each call is also
  logged in `mcp_tool_calls` under its method name, the way paper
  reads already were.

- **The paper metadata audit is readable per field.**
  `library.show_paper_metadata_report` recomputes the plausibility
  audit from a paper's cached extraction against its current effective
  metadata and returns the whole judgement: per-field origin, grade,
  flags and hint, the cross-field flags, and the CSL type the
  required-field matrix was chosen by. The book side has had this read
  since the audit existed; on the paper side the only way to see why a
  record was graded `needs_work` was to run a re-audit and watch the
  two-scalar rollup move.

  Each response also carries the judgement stored on the paper's audit
  row. The two disagreeing is the answer to a question nothing could
  answer before — whether the paper has been edited since it was last
  judged — and `papers metadata reaudit` is what closes the gap.

- **The paper review queue is browsable.**
  `library.list_paper_metadata` lists papers with their confidence and
  review status, and `library.list_paper_pending_reviews` is the preset
  for the ones still needing a decision. The paper side had the four
  review verbs but no way to ask which papers they applied to, so a
  record entering the queue at ingest had no route out that did not
  start with reading every row.

- **The paper metadata-edit trail is readable.**
  `library.show_paper_audit_trail` returns a paper's edit history
  oldest first, the peer of `library.show_audit_trail`. Both reads are
  also MCP tools.

- **The paper curation verbs take `--reason`.** All nine accept one and
  record it on the audit row. `ack` and `reject` require it, matching
  the book side: they are the two verbs that overrule a judgement, and
  a trail that says a flagged record was waved through without saying
  why is worth little.

- **Both registries can be filtered by language.** `find_books` and
  `find_papers` take a `language` list and match a row whose reported
  language is any one of the values named — the ordinary question in a
  mixed-language library, and until now one that had to be asked by
  reading every row. It reads the effective layer like the other
  bibliographic filters, so a language the curator corrected answers
  the corrected value, and one they removed answers nothing.

  The tag is compared as text against what the row carries. The
  pipeline does not normalise it to any standard, so filter on what
  the row reports rather than on the form the standard would use.

- **The paper registry can be filtered by lifecycle status and by
  contributor role.** `library.find_papers` and the `find_papers` tool
  took the four bibliographic filters only; their book-side peers have
  taken both of these since the registry existed. `statuses` names the
  states in the form a row reports them, and `contributor_role`
  narrows a `contributor_name` match to one role.

  The paper side accepts three states — `pending`, `extracted`,
  `embedded` — where the book side accepts six. The other three are
  written only by the book pipeline: `needs_ocr` and `aborted` come
  from the OCR quality gate, and `dedup_hold` has no writer at all.
  Naming one of them is refused rather than answered with the empty
  page it could only ever match, and the refusal lists the states that
  would have been accepted.

- **`config effective` reports what `.env` did outside bookrack's own
  prefix.** The file is applied to the real process environment, so a
  line in it need not name a `BOOKRACK_*` knob — a proxy is the common
  case, and a proxy is not a knob, so no row in the table could report
  one. The question it produces, why did that call go where it went,
  had no configuration surface that could answer it.

  The report ends with the variables the file named outside the prefix,
  each marked `set` in this process, `eclipsed` because the environment
  already carried one, or `rejected` because the name is not one `.env`
  may set. Names only, never values: a foreign variable is as likely to
  carry a credential as it is to be `NO_COLOR`. `--json` carries the
  list as `dotenv_foreign` and names the file as `dotenv_path`.

- **A pipeline run that dies is no longer indistinguishable from one
  that is working.** Every command registering a `pipeline_runs` row
  closed it best-effort, and nothing in the workspace ever revisited a
  row that stayed open: a process killed, panicking, or cancelled
  mid-run left `running` in the registry forever, reading in `bookrack
  runs list` exactly like a run in flight. An open run now holds a lock
  file under `<data_root>/.run-locks/` for as long as its process
  lives. The operating system releases it however the process ends, so
  the difference is decidable without a staleness threshold and without
  asking about a pid — and a run still in flight is never mistaken for
  a dead one, even when the daemon checking is the one running it.

  `bookrack doctor` gains a `pipeline runs` row splitting open runs
  into owned, abandoned, and — for rows carrying no record, including
  every run opened before this version — unjudged. Only the middle case
  warns. `bookrack doctor --close-abandoned-runs` closes exactly those,
  stamping the new `abandoned` status, which records that a run stopped
  and deliberately claims nothing about whether its work succeeded; it
  writes the catalog, so it is refused while a daemon serves the
  library, and `--dry-run` prints the plan. `bookrack runs list` marks
  such a row `abandoned?` and names the repair.

  A close leg that cannot reach the database now keeps the run's record
  instead of dropping it, so the row it leaves behind is one the repair
  can still find — the path `distill`, `dryrun`, and `papers_dryrun`
  take when their second catalog open fails.

- **runtime: `doctor` opens each store it finds, rather than reporting
  presence alone.** A store that exists but cannot be opened — written
  by a newer binary, or corrupted — drew an `OK` row naming its path,
  which is the state that stops the daemon coming up. Each present
  store is now opened through its read-only door and a failure is a
  `FAIL` carrying the reason. The doors are `query_only` connections and
  a sidecar read: no write lock is taken, no pending migration applied,
  and nothing materialised, so the check is safe beside a running daemon
  and costs milliseconds. Depth stops there — what a store holds is
  still `bookrack verify`, which needs a daemon where this command
  does not.

- **runtime: `doctor` covers every store under the data root.** The
  report stopped at `catalog.db` and `corpus.db`, so five stores the
  same root holds — the book vector store, the three paper stores, and
  the reference store — appeared nowhere, which reads exactly like a
  store that was checked and found healthy. Each now has a row, as does
  the directory a schema migration backs databases up into. A store a
  library does not use reports `OK` with a note that it was looked for
  and is legitimately absent, rather than borrowing the book stores'
  "no books ingested yet" warning; a pipeline whose content is ingested
  but whose vector index is missing is a `WARN`, since that content
  answers no search. The backup directory warns when neither it nor its
  parent exists — including when `BOOKRACK_BACKUP_DIR` points it
  somewhere uncreatable, which otherwise surfaces at the worst possible
  moment, as a migration is about to rewrite a store.

- **runtime: `doctor` reports the daemon's own state and who produced
  the report.** Two rows cover what no per-library row could: the
  daemon state directory, which one daemon owns however many libraries
  it serves, and the queue snapshot inside it. An unparseable snapshot
  is a `FAIL` — the daemon reads it at start-up and will not come up
  until it is repaired, and until now the first symptom of that was a
  daemon that would not start beside a report that was all green.

  A third row names the vantage point. The report has two shapes: a
  daemon answering `doctor.gather` covers the reranker backend it
  supervises and the MCP address it actually bound, while the
  in-process path can only ask about the configured one. The row says
  which produced this run, names the control socket when a daemon did,
  and warns when a daemon holds the session lock but did not answer —
  the case that silently yields the thinner report.

- **runtime: `doctor` reports free space on the data root's volume.**
  Every row said whether something exists; none said whether there is
  room for the next one. The disk row warns below the floor
  `bookrack config fixed` lists as `doctor.disk_free_floor`, naming the
  operations that would run out — an ingest, an index rebuild, the
  reranker install. That install's own rows now say what they cost: the
  hint under a missing reranker model names the pinned download size
  rather than sending the operator into several hundred megabytes
  unannounced.

- **cli: `bookrack config fixed` lists the values compiled into the
  build.** The third configuration surface, for the values no layer
  moves: a page cap, a retry count, a timeout on an internal call.
  Each row gives the value, what it bounds, and the surface whose
  behaviour changes with it, so a response that stopped short or a call
  that died on a deadline can be checked against the number that
  decided it — previously reachable only by reading the source. Like
  `config knobs` it reads no data root, no daemon and no `.env`, and
  `config knobs` now names it, so the two questions "what can I set"
  and "what is already decided" are answered from the same place.

  Fifty values are listed, from every crate that holds one: the read
  caps, the log ring's bounds, the daemon's deadlines (the plan
  lifetime, the reranker's request timeout, retries and restart
  backoff, the file-descriptor target), the SQLite busy timeout and
  slow-query threshold, the PDF outline and paper-abstract caps, the
  ANN rebuild floor, the diagnose bundle's window and caps.

  A gate holds the listing to the code rather than to memory, and it
  covers the whole workspace: every numeric constant carries a marker
  naming either the key it is registered under or the reason it is not
  a setting, and the markers and the registrations are compared in both
  directions. A row renders the constant itself rather than a copy of
  it, and one key can be claimed by only one crate, so the same value
  given two homes is a build failure.

  Two values the read surfaces had been holding twice now have one
  home each: the context-window radius a `library.read_context` call
  gets when it names none, and the count and ceiling a log tail
  applies. Each was written once for the MCP tool and once for the
  control-plane method of the same name, at the same value, with
  nothing holding the two together.

- **cli: `bookrack config knobs` lists every knob this build has.**
  The inventory beside `config effective`'s report: for each knob, the
  compiled-in default, the environment variable that moves it, every
  other layer it can be set at (a `config.toml` key, a flag, a
  manifest, a platform convention), its reach and when it is read —
  plus the variable that points at each native dependency. It reads no
  data root, no daemon and no `.env`, so it answers on a machine where
  nothing is configured and a root that will not resolve does not
  reach it. Both surfaces are assembled from the same crates, so a
  knob cannot be in one and missing from the other.

  `.env.example` is now checked against that inventory rather than
  kept in step by hand: a knob with no stanza there, and a stanza
  describing a knob the binary no longer reads, are both build
  failures.

- **cli, runtime: `bookrack doctor` checks the MCP endpoint.** The
  report covered the data root, PDFium, the file-descriptor limit, the
  databases, the registry, the index profile, the embed backend and
  the reranker — everything except the one address agent clients
  connect to. A new `MCP endpoint` row sends a real `initialize` at
  it and matches the published `serverInfo.name`: `ok` when bookrack
  answers, `fail` when another service does — the state in which a
  client following the documented URL reaches a stranger — and, with
  no daemon running, `ok` for an address that is simply free. Against
  a live daemon the row reports the address that daemon bound, not the
  one the invoking environment names.

  The MCP server now publishes its own identity in `serverInfo`
  (`bookrack`, at the workspace version) instead of the SDK's default,
  which named the SDK. Agent clients list servers by that name.

- **runtime: `BOOKRACK_MCP_ADDR` (and `bookrack run --mcp-addr`)
  accept port `0`, for a kernel-assigned free port.** The daemon
  reports which port it was given — in the success line, in `bookrack
  status` under `daemon.mcp`, and in the session lock — so the
  endpoint stays discoverable. It changes on every start, so a client
  configured with a fixed URL still wants a fixed port; `:0` is for
  hosts where a collision matters more than a stable URL.

- **cli: `bookrack config effective` reports what the configuration
  resolves to, and where each value came from.** One row per knob:
  the effective value, the layer that supplied it (a flag, the
  environment, `.env`, the data root's `config.toml`, its manifest,
  the registry, a platform convention, or the built-in default), the
  layers that offered a value and lost, and — the part no other
  surface answers — every layer the knob *can* be set at, including
  the ones that offered nothing. On a machine with nothing
  configured, that last list is the only thing in the row worth
  reading. A second table reports the native dependencies (PDFium,
  llama-server, the reranker model): where each resolved, everywhere
  that was searched, and the variable that overrides the search.

  Needs no running daemon, and deliberately survives a data root that
  does not resolve: the failure is stated at the head of the report
  and every knob that never depended on a root still reports its
  value, because a configuration report that fails when the
  configuration is broken is useful exactly when it is not needed.
  Such a run exits `2`, the user-error code, since a root the
  operator named wrongly is operator input. `--json` carries the same
  answer under fixed field names; `--quiet` prints nothing and lets
  the exit code speak.

  `libraries config` still edits one library's `config.toml`; this
  reports what all the layers together produce.

- **runtime: the whole-library maintenance passes register in
  `pipeline_runs`.** `vectors reset`, `vectors reembed`, and their
  paper-side peers each open a run row at entry and close it with a
  terminal status, so `bookrack runs list` shows that a pass happened
  and `--command reset` (or `reembed` / `papers_reset` /
  `papers_reembed`) filters to it. A reset declined at the
  confirmation prompt registers nothing, and the reembed plan leg —
  a dry run — stays out of the registry. These passes write no
  `book_distill_audit` / `node_paper_audit` rows, so they carry no
  rollup and `runs show` renders them header-only, the same way it
  already does for `ingest` and `dryrun`. Per-item verbs such as
  `metadata reaudit` remain outside the registry by design; their
  trail stays on `item_pipeline_audit`.

- **Every write method takes a `library` parameter.** The control
  plane advertised per-library targeting — `ingest.submit` has taken
  one since multi-library mounting arrived, and `-32010 invalid
  library` has a code of its own — but the ~25 methods behind
  `vectors.*`, `corpus.*`, `remove`, `dryrun`, `stamps.reconcile`,
  `metadata.*`, `verify.run`, and their paper-side peers had no way to
  be told which library to act on. They acted on the one the daemon
  was brought up under, and a `library` handed to them was ignored
  rather than refused.

  All of them now accept `library`, and resolve the target through the
  registry: absent means the current default, and a name the registry
  does not know is refused with `-32010` before any store is opened. A
  plan id minted for one library is likewise not redeemable against
  another. `library.fork` names its *source* library explicitly, being
  the one method that legitimately holds two at once.
  `diagnose.run` deliberately takes none: a diagnostic bundle
  describes the process and the machine, not a library.

  Callers that omit the parameter behave exactly as before.

- **The review listing can be searched by what extraction wrote.**
  `library.list_metadata` returned every book in the library and took
  no filter at all, so finding the record with the typo meant paging
  through the shelf. It now accepts `title_substring`, `confidence_in`
  and `review_status_in`, and its title filter reads the metadata as
  extracted — the layer under review — which is the opposite of what
  `library.find_books` searches. A value outside the confidence or
  review vocabulary is refused, naming what would be accepted.

  Each row also carries `title_raw` alongside `title`: what extraction
  wrote and what the book is shown as. Reviewing a correction meant
  fetching the record again to see what it replaced.

  `library.list_pending_reviews` is unchanged — the same listing under
  a preset, now sharing the filter shape rather than a second query.

- **`library.find_books` can ask for books at a given point in the
  pipeline.** The filter existed from the catalog up to the facade, but
  neither front end passed it, so every caller received the whole
  shelf: books still queued, held for a duplicate check, aborted, or
  waiting on OCR, mixed in with the ones that finished. Only an
  embedded book has vectors, so only an embedded book can be recalled
  by the search tools — and an agent had no way to tell a book with
  nothing to find from one that has not been embedded yet.

  `statuses` accepts the states in the form a row reports them
  (`pending`, `extracted`, `dedup_hold`, `embedded`, `aborted`,
  `needs_ocr`), over both MCP and the control socket. A name outside
  that set is refused, naming what was rejected and what would be
  accepted, rather than dropped — a dropped filter answers with
  everything, which reads like a filter that matched everything.

- **cli: `bookrack glean`, the top-level paper ingest verb.**
  Equivalent to `bookrack papers ingest` — same arguments, same
  pipeline — promoted to the top level so the paper side has a
  pipeline verb symmetric with the book side's `bookrack ingest`.
  `papers ingest` keeps working.

- **cli: `bookrack rpc`, the typed control-plane escape hatch.**
  `bookrack rpc list` prints the method table the running daemon
  answers alongside its MCP endpoint tools; `bookrack rpc call
  <method> [<json>]` sends one method by name, with the optional
  second token as the JSON params object (`null` when omitted). Both
  are ordinary clap subcommands, so `--help` carries examples and a
  mistyped action gets clap's own did-you-mean tip instead of being
  forwarded to the daemon as a method name.

- **runtime: `daemon.status`, the canonical name for the `status`
  RPC.** The daemon-wide snapshot now answers under the same
  `daemon.*` namespace as `daemon.version`, `daemon.methods`, and
  `daemon.shutdown`, so every control-plane method name carries a
  namespace. The bare `status` name stays live as an alias on the same
  handler; both appear in `daemon.methods`.

- **cli: leaf commands start carrying an `Examples:` block in `--help`.**
  Each covered leaf's long help ends with at least two copy-pasteable
  invocations — one minimal, one non-trivial — rendered after the
  options. The block lives in `after_long_help`, so `-h` is unchanged: a
  gate in `bookrack-cli-grammar`'s `help_gate` module holds every leaf
  to the format, keeps the example values inside a fixed synthetic
  corpus, and a companion test in the binary crate re-parses every
  example so one that names a dropped command or flag fails the build.

- **runtime: `bookrack run` refuses to start when the embed backend
  cannot serve.** Before any library is opened — and before the
  reranker backend is started, which is the most expensive step in
  bring-up — every mounted library's `(Ollama URL, embed model)` pair
  is checked against the daemon's model list. An unusable backend
  ends the run with one sentence, one command to fix it, and exit 2,
  instead of failing several seconds later inside library warm-up.
  The check runs per mount, so a registry whose libraries name
  different models or different Ollama hosts is covered for all of
  them. `bookrack doctor` and the refusal now share one judgement, so
  the two can no longer disagree about whether the backend is usable.
  The desktop shell goes through the same bring-up and gains the same
  refusal.

- **embed: `EmbedError::ModelNotFound`.** A 404 carrying Ollama's
  error envelope is now its own variant, naming the model this
  process is configured with, rather than a generic `BadRequest`
  holding a raw response body. The judgement is the status code plus
  the envelope shape — Ollama's wording for this case differs between
  its own call sites, so matching on the text was never sound, and
  requiring the envelope keeps an unrelated service's 404 page from
  being reported as a missing model.

- **query, mcp: the book reads finish reporting the source file.**
  `library.list_books` / `library.find_books` rows carry
  `source_filename`, the basename of the path recorded at intake, so a
  book whose title is missing or is an export-tool placeholder can be
  identified without a second call; the full path and the source hash
  stay in the detail read, which a list row reaches by `intake_id`.
  `library.show_book` adds `page_count` and `byte_size` alongside the
  source path and identity it already carried, completing the intake
  record it reports. Both project from the `Intake` row the reads
  already load, so neither issues an extra query. `library.show_book`'s
  tool description now lists the source-side fields, which it had not
  since they landed, and the book block that
  `library.show_metadata_audit` and `metadata show` embed widens with
  the detail read.

- **query, cli, mcp: the paper reads report the source file too.**
  `library.list_papers` / `library.find_papers` rows carry
  `source_filename` and `library.show_paper` the full source-side
  record — `source_path`, `source_filename`, `source_sha256`,
  `intake_at`, `page_count`, `byte_size` — the same six fields
  `library.show_book` reports. A paper whose title the identify pass
  did not extract is now identifiable from a list page, and a paper
  whose source copy was not archived, which `papers.fetch_source`
  cannot reach at all, still reports where it came from. Both project
  from the `Intake` row the reads already load, so neither issues an
  extra query. `bookrack papers show` gains one `source_filename` row;
  the rest of the record stays in `--json`, and a `bookrack papers
  list` / `find` row without a title shows its source filename in the
  title cell instead of a dash.

- **distill: `partition_body_around_match` takes `skip_inner`.** A book
  can spell two kinds of tag with one bracket shape, in which case the
  leftmost-match rule writes the wrong one into the payload key. The
  new list names the captured values that are not the tag the stage is
  after, so matching walks past them. Omitting it leaves the
  leftmost-match rule unchanged.

### Changed

- **Book-side commands take a typed id wherever they take a bare one.**
  `bookrack list` prints ids as `book:12`, but every book-side position
  that takes an intake id — `remove` and the ten `metadata` actions —
  accepted only the bare number, so an id copied out of a listing had
  to have its prefix deleted before it could be pasted into the next
  command. The paper side took both forms as soon as typed ids landed,
  earlier in this release.
  Both forms now work on both sides and mean the same thing; the prefix
  is read and dropped, so what reaches the control plane is the bare
  number it has always carried.

  The refusal matters more than the convenience: `bookrack metadata
  approve paper:101` used to fail with `invalid digit found in string`,
  which says nothing about the two catalogs. It is now refused while
  arguments are being read, naming the catalog the id belongs to and
  the one the command reads. `--book` and `--paper`, which filter
  rather than address, still take a bare number on both sides.

- **A typed id that names the wrong catalog says so in terms of
  catalogs, not command namespaces.** `bookrack papers show book:12`
  reported that the id `does not apply to the papers namespace`, which
  is only sayable on the side that has a namespace: a book is the
  unprefixed subject and `bookrack books` does not exist. The refusal
  now reads `"book:12" names the book catalog, and this command reads
  the paper catalog`, followed by the same next steps as before. One
  wording covers both sides.

- **`bookrack books …` is answered with the verbs that cover the book
  side.** There is no `books` namespace: a book is the unprefixed
  subject, and `papers` is the namespace because it is the second
  pipeline. Typing one now gets `tip: did you mean `bookrack list
  --scope book` or `bookrack search --scope book`?` beside the parser's
  own error, the same way the read verbs already answer `list`, `find`,
  `show`, and `search`.

- **Book-side metadata commands name their operands, the way the paper
  side already did.** `bookrack metadata set 12 title "…"` took its
  field and value as bare positions while `bookrack papers metadata set
  101 --field title --value "…"` named them, so the same edit was
  written two ways depending on which pipeline held the item. The book
  side now takes `--field` / `--value` on `set`, `--field` on `clear`
  and `void`, `--role` / `--name` on `contributor-add`, and
  `--contributor-id` on `contributor-remove`. The intake id stays
  positional on both sides.

  **Breaking, with no deprecation period**: the positional forms are
  refused, by the argument parser, before anything is looked up or
  written. Migration is mechanical —
  `metadata set 12 title "…"` becomes
  `metadata set 12 --field title --value "…"`;
  `metadata clear 12 publisher` becomes
  `metadata clear 12 --field publisher`;
  `metadata contributor-add 12 author "…"` becomes
  `metadata contributor-add 12 --role author --name "…"`;
  `metadata contributor-remove 12 7` becomes
  `metadata contributor-remove 12 --contributor-id 7`. The REPL parses
  the same grammar and changes with it. Control-plane params and MCP
  tool schemas are untouched: this is the command line's spelling, not
  the wire's.

- **The short `bookrack status` card says which library a restart would
  serve.** With no daemon running the card reported only that fact, and
  the one thing an operator can act on there — which library `bookrack
  run` would bring up — was not on it. A `registry.default` row now
  answers it: a name, `(none)` when no registry is set or none of its
  entries is the default, or `(unreadable: …)` when the registry file
  cannot be read. That last state is reported in the row rather than as
  a failed command, because the card's own question — is a daemon
  running — was answered; `--json` carries the three states as a name,
  `null`, and `{"error": "…"}`. A registry that could not be read had
  no operator-facing surface at all before this.

- **The stale-session-lock error checks for the process before telling
  you to delete anything.** It read `Remove the lock file manually and
  re-run bookrack: rm <path>`, and a suspended daemon — which holds its
  lock and answers no probe — is indistinguishable from a dead one from
  outside, so following that instruction stranded a live daemon's
  session. The message now walks the recorded pid: `kill -0` to see
  whether it exists, `kill -CONT` or `bookrack quit` if it does, and the
  removal only once it is gone. Exit code 3 is unchanged.

- **`bookrack status` lists every library the daemon serves.** On a
  daemon holding more than one library the card gains a `served` row
  per library, each with its root and marked `default` (where a call
  naming no library lands) or `primary` (the one the daemon came up
  under). When those differ, one further row states which library an
  unqualified command would reach — the card itself reports the
  primary, so on such a daemon the operator is reading one library
  while their next unqualified write goes to another. A single-library
  daemon is unchanged: a list of one repeats the rows above it.

  The footer shown when a store cannot be read now names the library
  in the `verify` command it suggests. `verify` takes a library, and
  the bare command checks the registry default, which is not
  necessarily the library whose store the card just reported on.

- **The session lock no longer records a library identity.** It
  carried `data_dir=` and `library_name=`, and with every registered
  library mounted, either one could only name a single mount. Their one
  reader compared a caller's selection against them and refused
  everything else the daemon was serving. Which libraries a daemon
  serves is answered by `library.list`; a lock written by an older
  daemon still parses, with both lines ignored.

- **A data root selected by path is resolved to the library that owns
  it.** `--data-dir` and `BOOKRACK_DATA_DIR` name a place on disk,
  which a daemon serving several libraries cannot be asked for. On a
  daemon-routed command the registry now translates that root into the
  library that claims it — by the root's manifest identity first, then
  by the path — and the command routes there.

  A root no registry entry claims keeps working: it has no name to
  send, so the running daemon is asked whether that is the root it
  serves, and the single-library setup answers yes and proceeds
  exactly as before. A daemon serving something else refuses (exit 2)
  and names both roots, which is what the retired pre-flight did from
  the session lock — the question is now put to the daemon rather than
  to a file it wrote.

  One case is refused before any daemon is consulted: a root whose
  manifest carries the identity of a registered library that the
  registry places somewhere else. Following either one would answer for
  a directory the caller did not name, so both paths go in the message
  and nothing runs.

  On locally resolving commands (`run`, `init`, `runs`, `retrieval`,
  `distill`, offline `doctor`, `index-profile` reads) a path is
  unchanged: it switches the root, and the registry has no say.

- **`papers metadata contributor-remove` names the paper the row
  belongs to.** The command took the contributor row's surrogate id
  alone, and that id addresses a row anywhere in the catalog: any id
  removed any row, including one attributed to a different paper. It
  now takes the paper as its positional argument and the row as
  `--contributor-id`, and a pair that does not match is refused.
  Migration: `papers metadata contributor-remove 7` becomes `papers
  metadata contributor-remove <paper> --contributor-id 7`.

- **The paper review verbs take `--reason` in place of `--notes`, and
  no longer take a reviewer.** `--notes` wrote its text into
  `node_reviews.notes` — the column holding the report the ingest
  audit produced — so explaining an approval destroyed the only copy
  of what the pipeline had judged. The curator's words now go on the
  audit row and the report stays put. `reviewer` is gone with it: the
  edit is attributed to the surface that called, which the caller
  cannot claim to be something else. Passing either name to a
  `papers.metadata.*` method is now refused rather than ignored.

- **The wizard refuses a data root inside a macOS application bundle.**
  On macOS the binary ships inside `Bookrack.app`, so the directory
  "next to the binary" that portable mode invites — and the path a
  Finder-driven first run most easily types — is inside the bundle.
  An upgrade replaces the bundle whole: a library kept there is
  deleted by the act of installing the next version, with no warning
  and nothing to recover from.

  `bookrack init` now refuses any path with a `*.app` ancestor,
  whether it arrived through `--data-dir`, the prompt, or the portable
  default, and names the bundle it found. `--force` does not override
  it: that flag says an existing library at the root is acceptable,
  which is a different statement from accepting that the root
  disappears on the next upgrade. The way out is a path outside the
  bundle.

- **The wizard's first question has a default.** `bookrack init` asked
  where the data root should go and, unless a portable `bookrack-data/`
  directory happened to sit beside the binary, accepted nothing but a
  typed path — an empty answer ended the run. A first run started by
  double-clicking, which is the path the packaged builds invite, hit
  that on the first prompt with no way past it.

  The prompt now offers `<platform data directory>/bookrack/library`,
  beside the daemon state and the managed PDFium copy, and Enter takes
  it. A discovered portable layout still outranks the suggestion; a
  typed path still wins over both; and the suggestion is a suggestion
  only — nothing consults it outside the wizard, so declining it does
  not hand it back later. Only a host whose platform data directory
  cannot be located at all is left with a prompt that has no default.

  `--non-interactive` is unchanged: `--data-dir` stays required there.
  A scripted install that silently picks a data root is worse than one
  that fails.

- **A rejected answer to that question is asked again.** Typing a path
  the wizard refuses — one inside an application bundle, one already
  holding a library, one that is a file — ended the run, and the
  operator's next move was to rerun all five steps to correct a typo.
  The question is now re-asked, up to three times, printing the reason
  each time; the third refusal ends the run with that reason, unchanged
  by the fact that it was the last try. Only the interactive prompt
  re-asks: `--data-dir` and `--non-interactive` still decide once,
  because there is nobody there to ask.

- **Double-clicking `Bookrack.app` leaves a usable window behind.** The
  Terminal window it opens ran the daemon with `exec`, so the moment
  the daemon stopped — including when it stopped by failing to start —
  the window showed `[Process completed]` and accepted nothing further.
  Whatever the daemon printed was still on screen but could not be
  acted on. The window now drops to a shell, matching the Linux
  `.desktop` entry.

- **`doctor` warns when the data root already sits inside a bundle.**
  The guard above speaks only while the wizard runs, and the roots at
  risk were established before it existed. The `data root` row now
  reports a `*.app` ancestor as a warning naming the bundle, and says
  to move the root outside it. When the registry default is shadowed
  as well, the bundle leads: serving the wrong library is recoverable,
  losing it on the next upgrade is not.

- **A book or paper answers the title it is shown under.** The registry
  filters compared against the values extraction wrote, while every row
  they return reports those values with the curator's corrections
  applied. Correcting a title therefore made the book unreachable by
  the corrected title, and still reachable by the wrong one — a hit
  whose displayed title did not contain what was searched for.

  `library.find_books` now matches `title_substring` against the
  reported title, and `library.find_papers` matches `title_substring`,
  `year`, `venue_substring` and `doi` against the reported values. A
  field a curator deliberately cleared matches nothing, rather than
  falling back to the value it replaced. Filtering on what the pipeline
  extracted — the question a metadata review asks — stays with
  `library.list_metadata`.

  `library.find_books`' `categories` filter has worked since it was
  added, but its parameter description in the MCP tool schema called
  itself a reserved hook that the server ignores. It now describes what
  it does.

- **`pipeline_runs.status` documents the states it actually has.** The
  column comment promised `partial`, which nothing ever wrote; the four
  values are now `running` / `ok` / `error` / `abandoned`, exported as
  constants so the vocabulary has one definition rather than a literal
  per call site.

- **`.env` may no longer set any variable it likes.** The file is
  applied to the real process environment, and dotenv finds it by
  searching *upward from the working directory* — so an unrestricted
  file let whichever directory a command was run from rewrite `HOME`,
  `TMPDIR`, `XDG_CONFIG_HOME`, or `CI` for that process. Each of those
  changes an answer far from configuration: which paths a diagnose
  bundle redacts, where the registry and the downloaded reranker live,
  whether a missing native dependency is a skip or a failure.

  Admitted now: every `BOOKRACK_*` name, the proxy variables
  (`HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, in either
  case), `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NO_COLOR`, and
  `RUST_BACKTRACE`. Those stay because there is a surface with no other
  way to reach them — a desktop shell started from a file manager
  inherits no `export`. Every other name is read out of the file and
  dropped, and appears in `config effective` marked `rejected`, so a
  line that stopped working says so instead of failing silently. A
  setup that relied on `.env` for something else — a `HOME` override, a
  `TMPDIR` — must export it from the environment that starts bookrack.

- **cli: `bookrack rpc call` usage failures print the three-part
  diagnostic.** Bad params JSON used to be one long line that mixed
  the fact, the example, and serde's own message; it is now a summary
  (`` `<method>`: params are not valid JSON ``) with the parser's
  message as detail and the fix as hint, so `--json` carries them as
  separate fields and a terse renderer prints a true line. A method
  name with no namespace is refused locally with the same shape
  instead of being spent on a round trip that could only answer
  `-32601`.

- **distill, mcp: the reference-book surface states its own reasons.**
  The `reference.overlay_set` tool description, the `min_severity`
  argument description, and the two loader errors for `@script::` /
  `@llm::` stage references each pointed at a section number of a
  document that is not in the repository, so nothing they cited could
  be looked up. Each now carries the fact itself: `reason` is a
  free-text edit summary recorded on the overlay row, the `@script::`
  hatch is reserved for a future embedded scripting engine, and the
  `@llm::` hook is deferred past v1. The three distill catalog TOMLs
  lose the same pointers, which moves
  `Catalogs::embedded_fingerprint()` — audit rows written from here on
  carry a new `profile_ref`, and existing rows group under the old one.

- **cli: a session lock that cannot be read is reported instead of
  skipped.** The library pre-flight treats two very different states
  the same way — nobody holds the lock, which is every machine without
  a daemon, and the lock could not be examined at all, which means the
  check did not run. The first stays silent; the second now says so on
  stderr. The command still runs either way: a lock that cannot be
  read is no evidence that a daemon is serving a different library.

- **index-profile: a resolved profile says which file defined it.**
  `index-profile current` reports `defined by: user` or `defined by:
  built-in` alongside the reference source it already showed, and
  `--json` carries the same under `profile.defined_by`. A user profile
  and a built-in of the same name resolved identically before, so
  "the profile I wrote is not being used" and "the profile I wrote is
  being used" produced the same output.

  With it, the per-user profile directory is no longer stood in for by
  a path relative to the working directory when no config location can
  be found. A run started in a directory that happened to contain an
  `index-profiles/` folder used to pick those files up; an
  unlocatable directory is now stated as such and only built-ins
  resolve.

- **`.env` is loaded by the binaries, not by the configuration
  library.** `bookrack`, `bookrack-mcp`, and the desktop shell each
  load it as their first statement; `Config::resolve` no longer does.
  Two things change. Every variable a process reads is now read against
  one environment — previously anything that ran before the first
  `Config::resolve`, including the log-filter setup, the PDFium lookup,
  and the runtime-directory resolution, saw a world the file had not
  been applied to, so one variable could hold two values in one
  process. And a caller that embeds a bookrack crate as a library no
  longer gets a `.env` out of its own working directory: taking a file
  from there is a program's decision to make about itself.

  `BOOKRACK_NO_DOTENV` turns the load off. Non-blank is on, with `0`,
  `false`, `no`, and `off` turning it back off, matching
  `BOOKRACK_REQUIRE_PDFIUM`. It has to be set in the real environment,
  since a value inside `.env` is only read once the file has been
  loaded.

- **config: `BOOKRACK_REGISTRY` names the only registry that is
  consulted.** Setting it to a non-blank value now suppresses the
  platform-default registry at `<config_dir>/bookrack/registry.toml`
  entirely: it is not read, so its `default` cannot win the last rung
  of the resolution ladder and its entries cannot annotate a
  resolution that a pinned registry had already answered. This makes
  the resolver agree with the two readers that were already env-wins,
  `libraries list` and the registry write path. Observable where a
  machine has both: a run that pins a registry no longer reports a
  shadowed default, or a library name claimed, out of the other file.

- **config: an unreadable registry no longer vetoes a resolution that
  does not need one.** A data root fixed by `--data-dir`,
  `BOOKRACK_DATA_DIR`, or the portable layout consults no registry, so
  a missing or malformed registry file now leaves it alone: the
  resolution succeeds and only the annotations that would have come
  from the registry are absent. `bookrack doctor` consequently reports
  a resolved data root — and runs the catalog, corpus, and reranker
  checks that were being skipped behind an unresolved one — where it
  previously failed the whole row. A selection that *does* need the
  registry (`--library`, or falling through to a registry `default`)
  still fails, and it now names the registry rather than reporting
  that no library is configured.

  One signal is lost with it: a `BOOKRACK_REGISTRY` pointing at a file
  that does not exist used to be reported through that failing
  data-root row, and nothing reports it yet in the resolved case. A
  registry that exists but does not parse is still reported by
  `doctor`'s own registry probe.

- **errors now say what to do next, and stop losing their root
  cause.** Operator-facing failures are split three ways — a one-line
  summary of what failed, the implementation-level detail behind it,
  and a suggested next step — following PostgreSQL's message style.
  The CLI stacks the three on stderr, with the suggestion last;
  `--json` gains a structured failure path, so a scripted caller no
  longer has to parse JSON on success and prose on failure; the
  control plane and the MCP server carry the parts in the `data` slot
  their error envelopes always had and never filled, alongside a
  `retryable` flag an agent can branch on without reading the
  wording. `data` is additive: a client that ignores it sees what it
  saw before.

  Separately, every error crossing those two wire boundaries is now
  flattened first. A wrapper error's own text is its module's name, so
  a failure that used to arrive as `"query error"` — root cause gone —
  now arrives naming the thing that actually broke. A repository gate
  (`scripts/error-boundary-check.sh`, run in CI) holds the boundary
  files to it.

- **cli: the root help trailer points at `doctor` for the prerequisite
  check.** The block `bookrack --help` prints after the options used to
  restate the Ollama setup, embed-model name included, and spelled out
  the `exec library.<tool>` form for library reads. It now hands the
  runtime check to `bookrack doctor`, which knows the configured model,
  and points at `bookrack run` / `bookrack rpc list` — the two entry
  points that stay correct as the control-plane surface evolves. The
  environment-variable listing is unchanged.

- **cli: `-h` prints a one-line summary and `--help` the full text.**
  Nineteen command summaries and the `--data-dir` / `--library` /
  `--audit-profile` global flags used to print their whole description
  in the short help, where clap does not wrap the `Commands` column —
  the longest ran to 379 characters on a single line. Each is now split
  at a sentence boundary, so `-h` prints the summary and `--help` prints
  the full text, unchanged and complete. `--audit-profile` keeps the
  three built-in names — `default`, `trust-source`, `strict` — in the
  summary, since they are what an operator needs at the prompt.
  `bookrack init --data-dir`, which shadows the global flag on the page
  a new install opens first, splits the same way.

### Removed

- **cli: `bookrack exec` is gone; `bookrack rpc` replaces it.** No
  alias, no forwarding shim, no deprecation window. Each of its four
  actions has a destination: `exec info` → `bookrack status`, whose
  full card now carries the `lock` row it was the only source of;
  `exec tools` → `bookrack rpc list`; `exec logs follow` /
  `exec logs tail [<n>]` → `bookrack logs` / `bookrack logs --tail
  <n>`, which additionally take `--level` and warn on a lagged
  subscription; `exec <method> [<json>]` → `bookrack rpc call
  <method> [<json>]`.

### Fixed

- **Stopping a daemon with Ctrl-C left attached clients without the
  `daemon.state = stopping` notification.** A connection task exits on
  the shutdown broadcast and, on its way out, forwards whatever is
  already queued on its event subscription — so the terminal transition
  has to be published *before* the broadcast, not after. `daemon.shutdown`
  did that; the signal path did not, publishing from a second task woken
  by the same broadcast. Which of the two ran first was up to the
  scheduler, so a client watching a daemon stopped by SIGINT, SIGTERM,
  or SIGHUP saw its connection drop with no explanation, sometimes.
  Both entry points now share one function that fixes the order.

- **`bookrack verify` reported an unreadable vector-store sidecar as a
  library that never built an index.** `vectors_meta.json` is read on a
  path that already tells an absent sidecar apart from a broken one —
  absent is how a fresh library looks, and is not a finding. The verify
  report discarded that distinction and kept only the value, so a
  truncated or malformed file left the same two empty fields an
  index-free library leaves, and the whole `vectors` section went
  missing rather than saying why. The report now carries a
  `vectors_meta_error` naming the reason, flattened to its full source
  chain so the parser's own message survives, and leaves it empty when
  the sidecar is legitimately absent. A failure there says nothing
  about the catalog or corpus, which are read through their own doors
  and still report for themselves.

- **A dry run no longer deletes the other pipeline's reports.** Both
  `bookrack dryrun` and `bookrack papers dryrun` write their artifacts
  under `<data_root>/dryruns/` and prune the directory to the newest
  five afterwards. The paper side matched its own `dryrun-paper-`
  names, but the book side matched the bare `dryrun-` prefix the two
  share, so its sweep counted and deleted both.

  The damage ran in both directions and was silent either way. A book
  dry run finishing beside five paper reports was pruned the moment it
  was written — the path the command had just printed no longer
  existed, because a book name leads with a digit and a paper name
  with `p`, putting every book artifact at the front of the deletion
  order. A book dry run in a directory holding only paper reports
  deleted three of them while keeping nothing of its own. Both
  retention settings reported by `bookrack config fixed` were
  unreachable in the process: `dryrun.reports_kept` was effectively
  five minus the number of paper reports present, which could be zero.

  Each side now sweeps only what it wrote.

- **`bookrack status` counts the library it names.** The card is built
  from two calls: one reports the library the daemon came up under, the
  other projects the counts. The second went out without naming a
  library, so it answered for the registry's default — a different
  library whenever the daemon was started under something else. The
  card then showed one library's name and root above another's chunk
  count, ready-book count, disk usage, and unreadable-store reasons,
  with no way to tell from the card that it had done so. It now asks
  about the library it names.

- **`--library` reaches every library the daemon serves.** A daemon
  mounts all registered libraries, but the flag was compared against
  the single name the session lock records — the library the daemon
  came up under — and any other one was refused with exit 2 before the
  command ran. With more than one library mounted, that made the whole
  multi-library surface unreachable from the CLI: the only way in was
  `bookrack rpc call` with no selection at all.

  The selection is now routed rather than asserted, so `bookrack
  --library beta <command>` acts on `beta` while the daemon serves
  `alpha` alongside it. A name the registry does not hold is still
  refused, now by the daemon and as caller input (`-32010`, exit 2),
  and `index-profile apply` names the library its plan was computed
  for rather than inheriting whichever one the invocation selected.

  A selection given as a path — `--data-dir` or `BOOKRACK_DATA_DIR` —
  is not a registry name and cannot be sent, so it is still compared
  against the running daemon and still refuses on a disagreement.

- **A read that names a library the registry does not hold now reports
  `-32010 invalid library`, the same code a write reports.**
  `docs/control-plane.md` states that code as a property of the
  `library` parameter — raised by any handler that resolves it — but
  only the write-class handlers did. The `library.*` read proxies and
  `library.info` each carried their own mapping that collapsed every
  registry failure to `-32602 invalid params`, so a client branching on
  `-32010` had to treat `-32602` as the same condition on a read, and
  could not tell an unknown library from a malformed request.

  Both now go through the shared mapping. Two consequences beyond the
  code: the message no longer opens with the `registry:` wrapper noun
  that named the layer instead of stating the failure, and a poisoned
  internal lock — a bug, not caller input — reports `-32603` rather
  than inviting the caller to fix their request. The available-name
  list the error carries is unchanged, so a refusal still says which
  names would have resolved.

  `bookrack libraries info --name <unknown>` is the reachable case at
  the CLI; the exit code is unchanged, both codes having always shared
  one bucket.

- **A queue document from a newer version is refused instead of being
  quietly truncated.** `docs/UPGRADE.md` promised that the queue
  schema's bump is one-way — that an older binary will not read a
  document a newer one wrote — and no code anywhere upheld it. The
  document was read with plain deserialization: keys the binary had no
  field for were dropped without a word, and the next write persisted
  the truncated document over the original. Since the document lives in
  the daemon state directory rather than under a data root, no library
  snapshot covered it and swapping data roots did not avoid it.

  The version is now read on its own before the document is parsed, and
  anything above this binary's is refused: `bookrack run` exits 2 with
  both version numbers and the two ways forward, and the document is
  left byte-for-byte as it was found, so the version that wrote it still
  reads every job in it. The probe runs first because a schema bump
  covers new job states as well as new fields — parsed in full, such a
  document fails as malformed, which tells the operator the wrong thing.

  `bookrack doctor`'s `queue snapshot` row grew the matching case: the
  value column reports the version on disk and the note names the
  version this binary reads. It previously graded such a document `OK`,
  which is precisely the report an operator sees right after a
  downgrade. `queue.list` gains `binary_schema_version` alongside the
  document's own `schema_version`, and `docs/UPGRADE.md` gains a
  *Downgrading* section for the case where the older binary predates
  this gate.
  `papers.metadata.reaudit` wrote the two-scalar `confidence` /
  `audit_verdict` rollup and stopped there, while `papers show` and
  every other read surface report from the `node_paper_audit`
  projection — the row glean writes once, at ingest. A curator could
  correct a field, re-audit, be told the verdict had changed, and find
  the same judgement, the same per-field grades, and the same flags on
  every surface that displays one. The two CHANGELOG entries below
  that end "until their papers are re-audited" were, on that reading,
  not true when written: the verb they name could not deliver what
  they promised.

  A re-audit now rewrites the whole projection row and refreshes the
  stored report JSON. The review *status* is untouched — a
  recomputation is not a reviewer, and an approved paper stays
  approved. The row is attributed to no pipeline run, since a per-item
  re-audit does not open one.

  Two consequences worth stating. A re-audit that cannot write now
  fails instead of reporting success, which is the whole point: the
  glean path's tolerance of an audit-row failure exists so an ingest
  is not rolled back by one, and a verb whose only product *is* the
  judgement has the opposite need. And papers re-audited before this
  version still carry a rollup and a projection row that disagree;
  they converge on their next re-audit, which today means one call per
  intake.

- **The paper audit ignored a corrected `csl_type`.** It graded every
  field off the effective metadata but picked the required-field
  matrix off the extracted type. Correcting a paper misidentified as a
  journal article to `thesis` showed the new type everywhere except
  where it decides anything: the audit went on requiring a container
  title and not requiring the institution, so a thesis could audit
  clean without one, and a corrected paper could stay `needs_work`
  over a field its real type does not require. The matrix now follows
  the same effective value every grade does, falling back to the
  extracted type when the stored one is not a CSL type the workspace
  knows — the write surface validates field names, not values. The
  `csl_type` column on an audit row now records the type that
  judgement actually used.

- **Paper metadata curation wrote outside the daemon's write path.**
  Every other paper-side write method went through it; the ten
  `papers.metadata.*` methods opened the catalog beside it. Three
  things followed. Nothing serialized a curation edit against an
  ingest or glean writing the same catalog. No `library.changed` was
  broadcast, so a desktop shell went on showing the paper metadata as
  it was before the edit, while the same edit on a book refreshed.
  MCP was not paused for the write. The synchronous sqlite work also
  ran on an async thread rather than a blocking one.

  The same ten were marked queue-bound in the dispatch table although
  no line on their path touches the queue, so a headless
  `bookrack-mcp` without `--with-queue-worker` refused them all with
  `-32002 queue worker disabled` — a reason unrelated to anything
  about them. They dispatch normally there now.

- **A removed item left its audit verdict behind.** The cascade behind
  `bookrack remove` and `bookrack papers remove` covered the metadata
  and lifecycle tables but not `node_paper_audit`, which carries one
  row per item holding its current audit verdict. That table is a
  projection of live state rather than a forensic record — unlike
  `metadata_audit` and `item_pipeline_audit`, which are preserved on
  purpose — so an item that no longer exists went on contributing its
  last verdict to everything read off the projection. Removal now drops
  every scope of the removed intake, and the per-table tallies both
  commands print gain a `paper_audit` key.

- **A preview migrated the database it was previewing against.** Both
  dryrun commands record that they ran by opening a `pipeline_runs` row
  in the catalog, and they opened it through the door that migrates a
  database behind this binary's schema revision — without the backup
  the ordinary write path takes first. Migration is forward-only, so a
  command that reads a directory and writes a report could move a
  library to a revision an older build can no longer open, and it did
  so for the sake of one bookkeeping row.

  A catalog that would have to be migrated is now left alone, exactly
  as a missing one already was: the dryrun runs and reports as before,
  and the only thing lost is its row in `bookrack runs list`.

  `bookrack distill build --dry-run` is the third preview with the same
  bookkeeping and was left out of that fix. It opens `catalog.db` three
  times — the run row, the audit row, and the close — all before it
  reaches the point where `--dry-run` changes anything, and all through
  the migrating door. The three now take the same refusal, and a dry
  run against a catalog that is absent or behind records nothing rather
  than creating or migrating one. A real `distill build` still migrates,
  as the command that owns the write.

- **Planning an index-profile apply built the vector store it was
  supposed to only measure.** The plan is documented as offline and
  read-only, and it reports how many chunk rows a planned re-embed
  would touch. Asking for that count opened the store in the mode that
  creates one, so on a library whose corpus is stamped but whose
  vectors were never built — an ingest that has not been embedded yet,
  or a store deleted by hand — merely planning left an empty LanceDB
  layout on disk, and the count it produced was zero because the plan
  itself had just created the thing it counted. The probe is now the
  read-only one: an unbuilt store reports no count and stays unbuilt.

- **Books ingested into one library were processed under another
  library's configuration.** An eager multi-mount daemon resolved the
  ingest and glean parameter templates once, from the library it was
  started under, and every queue job reused them however it was
  routed. The job went into the right library — its handle was picked
  by name — but the rules it ran under came from the wrong one.

  Three consequences, all silent. The `audit-rules/` overlays and
  heading patterns came from the starting library's data root, against
  the documented promise that they are read per root. And the
  embedding model in the parameters was the starting library's, so the
  index stamp written into the target library's corpus recorded that
  model beside a dimension measured from the target library's own
  embedder — a stamp that contradicts itself, and that every later
  check trusts. A library with no stamp yet took it silently; one
  already stamped refused the ingest, naming a model its operator
  never configured for it.

  Every mounted library now carries its own templates, resolved at
  bring-up from its own configuration, and a job takes them from the
  handle it is routed to. Libraries whose profiles and overlays match
  see no change.

- **`library.changed` named the wrong library.** Every write
  published the event under the bring-up-selected library's name, so a
  subscriber watching a multi-library daemon was told to refresh the
  primary whatever library had actually been written — and was never
  told about the one that had. The event now carries the library the
  write touched. The `library.changed` in the `events.subscribe`
  snapshot still names the primary, which is correct there: a fresh
  subscriber has not yet seen any write.

- **A library declaring a reranker was served without one.** One
  supervised reranker backend serves every mounted library, and
  bring-up asked the bring-up-selected library's index profile for it.
  Under an eager multi-mount daemon, a library whose profile declared a
  cross-encoder stage was therefore served with no reranker at all
  whenever the selected library's profile declared none — silently, and
  against the promise that a profile's reranker stage is either brought
  up or the daemon refuses to start.

  The stage now comes from the mounted set. A set whose profiles
  disagree on it refuses bring-up, naming both libraries and what each
  resolves to, and pointing at `bookrack index-profile current`. A
  library that references no profile counts as declaring no reranker,
  which is what it was already served as. Single-library daemons are
  unaffected: a set of one agrees with itself.

- **A wrong `HOME` made `bookrack diagnose` claim a coverage it did not
  have.** The scrubber takes its home-directory prefix from `HOME`
  first, and reported a gap only when no home could be found at all. A
  `HOME` naming somewhere else — a stale export, a `.env` above the
  working directory — therefore had rule 3 folding a prefix nothing in
  the bundle begins with, while `manifest.json` said `scrubbed: true`
  with an empty `scrub_gaps`. The receiver read that as full coverage.

  A `HOME` that names a directory this machine does not have now
  reports the `home_dir_unverified` gap, and `bookrack diagnose` warns
  in its own words before the bundle is attached anywhere. The narrower
  case stays unclaimed on purpose: a `HOME` pointing at some other
  directory that does exist cannot be told from a correct one without a
  passwd lookup.

- **An `HTTP_PROXY` in the environment captured the calls to this
  machine's own services.** `reqwest` reads the system proxy variables
  when a client is built, and the matcher underneath it exempts nothing
  on its own — not `localhost`, not `127.0.0.1`. On a machine with a
  proxy exported, or with one written into `.env`, every probe and
  every embedding request aimed at a locally served model was handed to
  a host that cannot reach this machine's loopback. It surfaced as
  `Ollama unreachable`, which is the same thing bookrack says when
  nothing is running at all.

  Clients aimed at `localhost` or a loopback address are now built with
  proxies off — the Ollama client and its probe, the reranker client
  and its health probe, and the MCP endpoint probe. The rule is the
  destination's: a model served from another host still goes through
  the configured proxy, as does every installer download, and
  `NO_PROXY` still exempts whatever else an operator names.

- **`config effective` reported a value no process uses.** With a
  variable set but blank — `export BOOKRACK_SEARCH_TOP_K=` and nothing
  after it — or set to text the knob cannot parse, and the same key
  written in `.env`, the table showed the file's value at the `dotenv`
  layer while every command went on using `config.toml` or the built-in
  default. The loader only fills gaps, so a key the real environment
  already carried means the file's line was read and thrown away: that
  value never entered the environment and nothing could ever resolve to
  it. It is now reported as a layer that lost rather than one that won,
  so the row names both the file the operator has to stop editing and
  the value their commands actually run with. Every knob read from a
  variable was affected, across the configuration, search, session,
  PDFium and CLI-prompt tables.

- **config: the `data_dir` row dropped a `.env` line the environment
  eclipsed.** The data root is the one knob whose row is a ladder
  rather than a single variable, and its environment rung drew the
  dotenv layer only when it held a value itself. A rung that took none
  — because the variable was blank, or because `--data-dir`,
  `--library`, or a registry default settled the root without it —
  reported no `dotenv` layer at all, so an operator who had written
  `BOOKRACK_DATA_DIR` into `.env` saw a table that never mentioned the
  file and went back to editing a line already being ignored. That
  discard is recorded when the file is read, which is true whichever
  rung the ladder stopped at, so the row now reports it as a layer that
  lost wherever the root came from. The value is untouched: the layer
  is reported having already been discarded and cannot be taken.

- **runtime: `doctor` called an index coherent after comparing two of
  its four stamps.** The index-profile section ends on a summary
  promising the referenced profiles are "coherent with their built
  indexes", but the comparison behind it read the embed model and the
  vector dimension only — the two-field view that predates the
  four-stamp record. A binary that raised its chunking or normalization
  version therefore drew a green row while the daemon refused to bring
  the library up on the very stamps that had drifted, and `doctor` is
  the diagnosis an operator reaches for precisely when the daemon will
  not start. Every stamp is now compared, through the same comparator
  `bookrack index-profile current` already uses, and the row names the
  fields that diverged — the first two, with a count standing in for
  the rest — and points at that command for the full comparison. The
  bring-up sentence is conditional now as well: the daemon verifies the
  stamps only when the pipeline's vector store holds rows, so a
  divergence beside an unbuilt store no longer promises a failure the
  operator will not see.

- **runtime: `doctor` checked the book pipeline only when comparing a
  profile against its built indexes.** One index profile governs both
  pipelines, but the coherence check read `corpus.db` and stopped
  there, so a paper index built under another embedding model, vector
  width, or chunking version never reached the report — including the
  case where the library carries papers and no books at all, which drew
  a clean summary having compared nothing. Both pipelines are now
  compared, each against its own stamps and its own chunking constant,
  and a row names the pipeline it speaks for.

- **cli: `bookrack status` dropped the reason a store could not be
  read.** `library.info` reports why the catalog, corpus, or vector
  store failed to open, on both the book and paper sides, and the card
  read past all six fields — taking the chunk count and the disk sizes
  and leaving the failure behind. A library whose catalog was written by
  a newer binary therefore showed an empty chunk count with nothing
  saying why, on the surface an operator reaches for first. The card now
  carries an `unreadable` section naming each store that failed and the
  reason, absent entirely when every store opened, and its footer sends
  the reader to `bookrack verify` rather than to `doctor` when one did
  fail — `doctor` sweeps the environment, and the environment is not
  what is wrong.

- **runtime: `bookrack verify` answered `busy` while any write ran.**
  The report was funnelled through the write mutex on the reasoning
  that it shared the catalog handle the write commands mutate — which
  stopped being true once every store grew a read-only door that takes
  no write lock. A health check during a long ingest therefore returned
  "another write command is already in progress" instead of the report,
  and it also raised the daemon's writing state and paused MCP for its
  duration. It now runs off the write path, on a blocking executor so
  the intake file scan does not hold the dispatcher's reactor.

- **runtime: a `doctor` index-profile warning named the profile without
  saying which definition answered.** A user file and the built-in it
  shadows carry the same name, and the row printed the name alone —
  leaving an operator with validation errors to fix, or a stamp
  divergence to reconcile, unable to tell which of the two was in force.
  The resolver already reports it; the row now says `(user file)` or
  `(built-in)` beside the name.

- **cli: `index-profile current` compared the book pipeline only.** It
  read `corpus.db`, compared its four stamps against the effective
  profile, and reported the answer as the library's — so a paper index
  built under another model or chunking version was invisible, and a
  library carrying papers alone reported "no built index to compare
  against" while holding one. Both pipelines are now read and compared,
  each against its own stamps. The text report carries one `stamps
  (<pipeline>):` line each, and the JSON moves the per-pipeline fields
  (`built_stamps`, `built_stamps_error`, `stamp_findings`,
  `consistent`) into a `pipelines` array, keeping a top-level
  `consistent` that is true when every pipeline that could be compared
  agreed.

- **config: a data root set in `.env` was reported as coming from the
  real environment.** Every other knob the file supplies is credited to
  the file — `config effective` names the path an operator would have
  to edit — but the data-root row drew its rungs from the resolution
  ladder alone, and that ladder knows only that a variable held the
  value, not who wrote it. A root set in `.env` therefore pointed at
  `BOOKRACK_DATA_DIR`, sending a reader to a shell that set nothing,
  and a `.env` line the real environment beat vanished from the row
  entirely — the reading that makes a line already being ignored look
  like one that was never written. The ladder's environment rung now
  draws its layers through the same call every other variable's row
  goes through, on the failed-resolution path as well, where the
  question is asked most. A rung that lost to a flag is unchanged: it
  offers nothing, so there is nothing for the file to have supplied.
  `config knobs` is unchanged too — it reads no `.env`, so it has no
  record to credit.

- **search, cli: the two per-query ANN knobs claimed nothing decides
  them when unset.** `BOOKRACK_VECTORS_NPROBES` and
  `BOOKRACK_VECTORS_REFINE_FACTOR` fall through to the ANN settings a
  build stamped beside the vector store, but both rows ended at the
  variable itself, so `config knobs` reported no default and no rung
  below it — which reads as "unset is off". An operator chasing probe
  breadth would then tune the variables instead of the index profile
  that owns the values. Each row now carries a rung naming
  `vectors_meta.json`, and the inventory points at `bookrack
  index-profile current` for what is in it. The rung holds no value:
  `config knobs` still opens no data root, no daemon and no `.env`.

- **runtime: `index-profile current` showed a cross-encoder stage
  missing its candidate counts as `top 0 -> 0`.** A profile that names
  a cross-encoder without `top_k_in` and `top_k_out` is a state
  `index-profile validate` rejects, so there is no number to show; the
  line rendered zero, which reads as a configured cap that would pass
  nothing to the reranker. Both now render `<unset>`, matching the
  model name beside them.

- **config, cli: three knob rows named fewer places than the knob
  really has.** `config knobs` and `config effective` answer "where can
  I set this", so a row short of a rung is a setting an operator cannot
  find. `mcp.addr` named only `BOOKRACK_MCP_ADDR`, though `bookrack run
  --mcp-addr` outranks it — the same shape `runtime_dir` already
  reported for `run --runtime-dir`. `backup_dir` dropped its fallback
  entirely when no data root was resolved, so the inventory — which
  never has one — reported the knob as having no default, and the
  report lost it on exactly the machines where resolution failed.
  `reranker.ctx` reported no default beside `reranker.url` and
  `reranker.threads`, for which unset genuinely is the value; it has
  one, the context size the supervised rerank server is launched with,
  and the row now says so.

  `config.toml` is now checked against the inventory in both
  directions, the way `.env.example` already is: a key `libraries
  config` writes that no row reports, and a file rung behind no
  writable key, are both build failures.

- **runtime, mcp, cli: a daemon that cannot take the MCP address
  refuses to start, instead of reporting success and serving
  nothing.** The listening socket was bound inside the task that
  serves it, so a port another process already held surfaced only as
  that task's return value — read at shutdown, at `warn` level, on a
  console filtered to `error`. Meanwhile `bookrack run` had already
  printed its success line, the session lock had recorded the address,
  and `bookrack status` reported it: three health surfaces agreeing on
  an endpoint that answered as somebody else's service, which for
  agent clients is the product's only entry point.

  The address is now bound during bring-up, next to the session lock
  and the control socket, and a failure refuses the start in one
  sentence at exit `2` with the syscall as detail and a free-address
  hint — the same shape as the embed-backend refusal. Every daemon
  host goes through it: `bookrack run`, the headless `bookrack-mcp`,
  and the desktop shell. What is reported afterwards is the address
  the socket actually holds, in the success line, in the session lock,
  and in `status`.

- **runtime, cli: the write-class methods report operator input as
  operator input.** `remove`, `papers.remove`, `vectors.*`,
  `papers.vectors_*`, `dryrun`, `papers.dryrun`, `metadata.advance`,
  and `library.fork` answered `-32603 internal error` — "this is a
  bug, report it" — for refusals that are nothing of the kind: an
  `intake_id` or `sha` the catalog does not hold; a data root with no
  catalog database; a library with no ingested chunks; a `kind`
  outside the ANN set; an `index_profile` reference naming no defined
  profile; a dry-run path holding no supported file; a book with no
  state row, or one whose structure pass has not run; and every
  `library.fork` input check — an empty name, a relative `data_dir`, a
  missing parent directory, a target resolving onto the source
  library, a name the registry already holds, a non-empty target
  directory. Each now answers `-32602 invalid params` and names the
  next step in `error.data.hint`; where the refusal is a value outside
  a closed set, `error.data.detail` carries the accepted values, read
  off the set's own definition so it cannot drift. On the CLI these
  exit `2` instead of `1`.

  The `remove` execute leg gets its own code. **`-32016 plan target
  drifted`** says the `plan_id` resolved and was consumed, but the
  target moved since the dry run — the intake is gone, or its state no
  longer matches the fingerprint the plan pinned. It is distinct from
  `-32013 plan not found`, which says the daemon never held the id:
  recovery here is a fresh dry-run leg, not a corrected parameter.
  Exit `2`, alongside the other plan-id codes.

  `-32603` on these methods now means what it says — the handler tried
  and something below it failed. The split is still drawn by the type
  the failing step raised, so a refusal from a step that has not been
  given one is still reported as a fault; `docs/control-plane.md`
  names the two known holdouts.

  **This is a breaking change** for a script that branches on exit `1`
  or on `-32603` for these failures.

- **runtime: an unclassified write failure carries `error.data`.** The
  control plane promises that every error envelope sends `data` with at
  least `retryable`, so a client branches on that field instead of
  reading the wording. The residual channel — a write RPC whose failure
  the mapping layer recognised no type in — sent no `data` at all,
  making the one class of failure a client can least interpret also the
  one where the field it branches on went missing. It now sends
  `{"retryable": false}`, with no `detail` and no `hint`: an
  unclassified error has neither evidence nor a next step to offer.
  `message` is unchanged — still labelled with the method name and
  still carrying the flattened cause chain.

- **runtime, cli: an unusable embedding backend is classified instead
  of being reported as an internal error.** A write RPC whose embed
  call failed answered `-32603 internal error` and exited `1` — "this
  is a bug, report it" — for three conditions that are nothing of the
  kind. The daemon already judged the same three correctly at start-up,
  where `bookrack run` exits `2` and names the repair, so the same
  failure read as operator input before the session began and as a
  server fault after. Now: a model the Ollama daemon does not hold is
  `-32602 invalid params` and exit `2`, with `ollama pull <model>` as
  the hint; an unreachable or overloaded backend is the new
  `-32017 backend unavailable` and exit `4`, alongside `-32001 busy`,
  because the same call may succeed on the next attempt. A request the
  embed client itself malformed stays `-32603`, which is what it is.

  The classification is the same whether the failure arrives bare or
  wrapped by the ingest, glean, or query layer, so `stamps reconcile`
  and `vectors reembed` no longer disagree about the same absent model.

  **This is a breaking change** for a script that branches on exit `1`
  or on `-32603` for these failures.

- **runtime: an unknown `audit_profile` name is refused instead of
  silently falling back.** `dryrun`, `ingest.submit`, `intake.ocr`,
  `metadata.reaudit`, `metadata.advance`, and
  `papers.metadata.reaudit` accepted any string for `audit_profile`: a
  name that matched no built-in fell through to the overlay path, so
  the call ran to completion under a *different* profile and reported
  success. A caller who asked for `strict` and mistyped it got the
  overlay default, with nothing in the result saying so — a fallback
  in the least safe direction. All six now answer `-32602 invalid
  params`, quoting the name and listing the accepted set in
  `error.data.detail`, before any work starts. On the CLI,
  `--audit-profile <typo>` exits `2` instead of `0`.

  The book and paper sides keep separate built-in sets. They hold the
  same three names today, but each entry point is checked against the
  set for its own pipeline, so the two can diverge without one side
  starting to reject the other's legal names.

  **This is a breaking change** for a script that relies on a
  misspelt profile name being accepted.

- **runtime: the paper-side metadata writes refuse an intake the
  catalog does not hold.** `papers.metadata.set`, `clear`, `void`,
  `ack`, `approve`, `reject`, `reopen`, and `contributor_add` wrote
  without checking that their `intake_id` names a real intake. The
  paper override, review, and contributor tables carry no foreign key
  onto `intakes`, so a mistyped id was accepted, reported as a
  success, and left a row that nothing reads and that `remove` never
  cascades away. Those eight methods now answer `-32602 invalid
  params` naming the id, and write nothing. **This is a breaking
  change for callers that branch on the success envelope**: a script
  that treated `papers.metadata.set` against an unknown id as a no-op
  now sees an error, and the CLI exits `2` instead of `0`.

  Two limits worth stating. The guard stops new orphans; it does not
  clean up rows written before it, and there is still no foreign key
  to prevent them at the storage layer. And
  `papers.metadata.contributor_remove` is not among the eight: its
  parameters carry no `intake_id` to check, so it keeps reporting
  `removed: false` for a row it cannot find.

- **runtime: the `remove` dry run writes nothing.** `remove` and
  `papers.remove` promise a plan computed "without writing", but the
  dry-run leg opened every store read-write: it created `catalog.db`
  and `corpus.db` where they were missing, applied pending migrations
  and wrote the pre-migration catalog backup that goes with them, and
  materialised an empty LanceDB layout for a library whose vector
  store had been deleted. Every store the plan reads is now opened
  read-only, and one that is not on disk is reported as empty instead
  of being created — so a preview of a destructive command is again a
  preview. Two consequences are visible: a dry run against a data root
  with no catalog now fails instead of silently building one, and a
  dry run no longer migrates a catalog whose schema is behind — run
  any write command to migrate it, as elsewhere on the read side.

- **cli: `distill verify` and `distill list` no longer migrate
  `reference.db`.** Both are read commands — `verify` documents itself
  as diffing the two sides "without mutating either" — yet both took
  the writable door, which holds a write lock and applies any pending
  migration. They now take the read-only door, which additionally
  refuses a database whose `user_version` is short of the target
  (`SchemaTooOld`) rather than reading tables that may not exist yet:
  run `distill build` to migrate. The same door backs the MCP
  `reference.lookup` tool, so a half-created `reference.db` there now
  reports the schema instead of failing on a missing table.

- **runtime: `papers dryrun` registers its run on the paper catalog.**
  The `pipeline_runs` row went to `catalog.db` while every paper-side
  audit row a rollup would aggregate lives in `papers_catalog.db`, and
  `pipeline_run_summary`'s foreign key does not cross databases. The
  row now opens on `papers_catalog.db`, and the existence guard that
  keeps a preview from materialising a database moved with it. Rows
  written before this change stay where they are; `bookrack runs
  list` reads both catalogs and merges, so nothing disappears from the
  listing.

- **search: a `kind=all` search runs both stores at once and embeds the
  query once.** The unified search recalled the book side to completion
  before it started the paper side, and each side embedded the query
  through its own client, so one search paid two embed round trips and
  two recalls end to end. It now embeds once — both stores are served by
  one embed configuration, so the vector is the same — and recalls the
  two stores as a single join. A profile with a reranker gains the most:
  each side recalls the full candidate window there, which is the widest
  the serial half was. Results, ordering, and the per-side backend
  errors are unchanged. Libraries that report different embedding models
  keep a round trip each, since their vectors are not interchangeable,
  and are still searched as one join.

- **diagnose: a host without `HOME` still redacts its home directory.**
  The scrubber's home-directory rule read `HOME` and nothing else, so a
  process started without that variable — a container, a service
  account, and every Windows host, which exports `USERPROFILE`
  instead — silently lost one of the five redaction rules. The generic
  user-root patterns still covered the conventional layouts, but a home
  outside them (`/root`, a container's `HOME`, a Windows profile off
  the system drive) reached the bundle verbatim. Resolution now falls
  back to the platform lookup — the passwd database on unix, the
  profile known folder on Windows — when the environment carries
  nothing. When neither source yields a path the bundle is still
  written, and the shortfall is stated three times over: `bookrack
  diagnose` warns on stderr before the file is sent, `manifest.json`
  carries `scrub_gaps: ["home_dir"]` next to `scrubbed: true`, and
  `env.txt` records which source the redaction came from. The manifest
  schema is version 3; `diagnose.run` returns `scrub_gaps` alongside
  `scrubbed`.

- **distill: the `angle` tag shape matches CJK brackets.** It matched
  the ASCII pair only, so a tag written with U+3008/3009 — the shape a
  Chinese reference book actually prints — never produced a match and
  every stage reading it returned nothing. It now matches ASCII,
  U+3008/3009, U+2329/232A and U+FF1C/FF1E. U+300A/300B stays out: it
  wraps work titles, not tags.

- **distill: bilingual entries pair per sheet by position.** The block
  splitter emits one primary-language block and one secondary-language
  block per sheet, so entries reached the pairing stage grouped by
  language rather than interleaved. Pairing on list adjacency fired
  once per sheet and joined the last primary entry to the first
  secondary entry — the one pair it produced carried the wrong
  translation, and everything else was flagged as a mismatch. Pairing
  now takes the Nth primary of a sheet with the Nth secondary, and a
  sheet whose two sides differ in entry count is emitted unpaired
  rather than pairing its common prefix.

- **distill: `unpack_paired_body` leaves the body live.** It consumed
  the body once it had split the packed markers apart, so every
  `extract_*` stage a recipe declared after it ran against an empty
  string for any entry that paired. The primary-language side now stays
  in the body, and an entry that arrives without markers records its
  body under the same payload key the paired branch uses instead of
  losing it at the finalize stage.

### Security

- **deps: `postcss` moves to 8.5.25, clearing GHSA-fxqj-rqcc-2cmp.**
  The advisory (medium) is an incomplete fix of GHSA-6g55-p6wh-862q,
  cleared in 8.5.22: with `from` unset, an attacker-controlled
  `sourceMappingURL` still reached the previous-source-map auto-loader
  and disclosed an arbitrary `.map` file. `postcss` remains a
  build-time dependency of the desktop shell's web assets, reached
  transitively through `vite`, and the only stylesheet the build feeds
  it is the shell's own; it ships nothing into the released bundle.
  `vite` accepts the whole `^8.5.6` range, so the lockfile moves alone.

## [0.10.0] - 2026-07-27

### Added

- **retrieval: `show` flags a recall set that is entirely weak.**
  `bookrack retrieval show <call-id>` now closes its hit table with one
  advisory line when every recorded hit of the call sits at or above the
  weak-match distance threshold, naming the threshold that made the
  verdict so the line can be checked against the library's
  configuration. The verdict is over the whole set — a single strong hit
  vetoes it, and a call with no hits draws no line, because an absence is
  not a weak result. This is the first consumer of
  `search.weak_threshold` / `BOOKRACK_SEARCH_WEAK_THRESHOLD`: the knob
  resolved through the full precedence chain but nothing read the
  resolved value. The threshold comes from the library `retrieval show`
  was pointed at, under the usual environment override. Nothing grades
  an individual hit, and the search responses are unchanged.

- **search: recall can exclude named books and papers.** `library.search`
  accepts `exclude_book_intake_ids` and `exclude_paper_intake_ids` on
  both the MCP and control-plane surfaces, dropping the named items'
  passages server-side instead of leaving the caller to filter a result
  set it has already paid for. The exclusion is a predicate on the ANN
  query, so a caller that has read a dominant book can push it out of
  the way and see what the rest of the library says. The two id name
  spaces are unrelated, so each list applies only to its own side and
  naming the side the call does not search is rejected rather than
  ignored; an omitted or empty list filters nothing. `kind="all"`
  carries both lists at once and applies each to its own store.
  `library.search_in_book` and `library.search_in_paper` take no
  exclusions — recall there is already confined to one item. The
  recorder logs a non-empty exclusion set alongside the ANN knobs.

- **reference: wildcard lookup can exclude books.** `reference.lookup`
  accepts `exclude_books`, a list of book slugs dropped from the
  result when `book="*"` spans every registered reference book. The
  exclusion holds across the whole resolution chain, including the
  latin-key fallback retry and the redirect hop, so an excluded book
  cannot re-enter as a redirect target. Passing the list with a
  single-book scope is an error rather than a silent no-op.

- **runtime: the daemon mounts every registered library.** With the
  primary root selected through the registry (`--library` or the
  registry `default`), bring-up now warms a handle for each registry
  entry: every library answers reads, queue jobs route to their
  target library by name, and each served root's lock is held for the
  daemon's lifetime (so `libraries remove --purge` on any registered
  root needs `bookrack quit` first). Two registry entries pointing at
  the same root refuse startup naming both. A path-class root the
  registry does not know keeps the previous single-library form.
  Runtime mount/unmount and per-library status surfaces are later
  milestones.

- **cli: `bookrack status`, a one-screen status card.** One
  no-argument command answers "is a daemon running, which library does
  it serve, is it busy": with a live daemon it renders a single card
  with `daemon.*` / `library.*` / `queue.*` sections; with no daemon it
  prints a short card and exits 0 ("not running" is an answer, not an
  error); a held session lock whose control plane stays silent for 2s
  exits 3 with the same stale-lock contract as `bookrack run`. `--json`
  emits the card as one JSON object in every state; `--quiet` answers
  through the exit code alone. The identity rows come from the daemon
  over RPC, not from the lock file. Embedder and reranker health stay
  with `bookrack doctor`; the card links to it instead of paying the
  network round-trips.

- **runtime: the `status` RPC reports the served library.** The
  response gains `library` (registry name, `null` for a data root
  selected directly by path) and `data_dir` (the served root), so any
  control-plane client can name what the daemon serves without reading
  the session lock. Both are single-library snapshot fields; a
  multi-library daemon will report them in plural form.

- **config: registry writes are serialized by a sibling lock file.**
  Every registry write verb — set-default, upsert, repoint, remove —
  now takes a short-held exclusive lock on `<registry>.lock` around its
  read-modify-write window before replacing the file atomically. The
  daemon became a registry writer when `library.fork` and now
  `library.set_default` persist to it, so the single-writer assumption
  behind bare atomic replacement no longer holds; the lock closes the
  window where two writers' read-modify-write cycles would silently
  swallow each other. Readers take no lock — the atomic rename still
  hands them the old file or the new one. The lock file carries no
  content and can be deleted at any time.

### Changed

- **config: `mcp_addr` and `log_directive` are retired `config.toml`
  keys.** Neither ever resolved. Both are process-level knobs, read
  before any data root is known — the log subscriber is installed and
  the MCP listen address is chosen by the binary that then goes looking
  for a library — so a value written into a library's `config.toml` was
  accepted, stored, and never consulted: the write succeeded, a daemon
  restart changed nothing, and no surface said so. The two keys now join
  `embed_model` and `index_profile` as retired: a file carrying either is
  refused by name on every command that resolves a data root, and the
  error gives the knob's real home (`BOOKRACK_MCP_ADDR` or `bookrack run
  --mcp-addr`; `BOOKRACK_LOG` and `BOOKRACK_LOG_CONSOLE`) alongside the
  `libraries config <name> --unset <key>` that deletes the line. Both
  environment variables are unchanged. `libraries config <name>` also
  annotates a retired line when it prints a file verbatim — the one read
  surface such a line used to pass through unremarked. Upgrading a
  library that still carries either line requires the unset; see
  [`docs/UPGRADE.md`](docs/UPGRADE.md).

- **cli: a caller without a terminal is asked to confirm, not
  refused.** `vectors drop`, `vectors reset`, their two `papers`
  peers, `index-profile apply`, and the `libraries add` uuid-clash
  resolution refused outright when stdin was not a TTY. That predicate
  answers "is a human at a terminal", not "can an answer arrive", and
  the two differ often enough to matter: this repository's own
  end-to-end tests drive the strongest gate in the product — retyping
  a library name before `libraries remove --purge` — over a pipe, and
  `ssh host …` without `-t`, `docker exec` without `-t`, and Git Bash
  on Windows all put a human behind one. Refusing them pushed
  operators to `--yes`, which skips the retype entirely. All three now
  prompt like every other destructive verb, under the answer window
  `BOOKRACK_CONFIRM_TIMEOUT_SECS` bounds (see Fixed). A caller that
  supplies no answer still fails with the same
  directed message and the same exit `2`; what changed is that a
  caller that does supply one is now heard. `DestructiveGate` is gone:
  its stdin axis moved to `render::confirm`'s `answer_window`, and
  keeping it would have been a second copy of one rule.

- **extract: a fullwidth References heading terminates the paper
  metadata-scan window.** `extract_paper_metadata_text` documented its
  References-heading match as running against the fullwidth-folded
  page text, but the fold was applied only after the window was cut,
  so a heading printed in fullwidth forms (U+FF01..U+FF5E) never
  closed the window and bibliography text leaked into the DOI / venue
  scan. Each page is now folded before the heading match, making the
  documented order the real one.

- **glean, catalog: three paper-audit grade columns no longer stuck
  at `missing`.** The audit's per-field reports and the
  `node_paper_audit` projection disagreed on field-key names:
  `GRADE_COLUMNS` looked up `arxiv` and `container` where the graders
  record `arxiv_id` and `container_title`, so `grade_arxiv` and
  `grade_container` wrote `missing` regardless of the paper; and the
  abstract grader read the nonexistent effective key `abstract` where
  the effective view names it `abstract_text`, so `grade_abstract`
  always graded `missing` and the `abstract_too_short` signal could
  never fire. The keys are now unified on the effective-attrs names
  end to end (graders, roll-up candidates, CSL requirement matrix,
  projection). Audit rows written before the fix carry the stuck
  `missing` grades until their papers are re-audited
  (`papers.metadata.reaudit`).

- **glean: a thesis with its institution can audit clean.** The CSL
  requirement matrix marks `publisher` (the institution, in CSL
  terms) as required for a thesis, but no grader produced that field,
  so the roll-up saw it as missing on every thesis and floored the
  verdict to `needs_work` with low confidence regardless of the
  actual metadata. A presence-only publisher grader now feeds the
  roll-up; the grade travels in the report JSON and has no dedicated
  `grade_*` column on `node_paper_audit`. Thesis rows audited before
  the fix stay `needs_work` until re-audited
  (`papers.metadata.reaudit`).

- **distill: the `splits` coverage counter is actually written.** The
  `Coverage` doc promised its counters were written by the matching
  stages, but neither splitter stage touched `splits`, so every
  `book_distill_audit` row stored `splits = 0` regardless of the run.
  Both splitters now record their output count; audit rows written
  before the fix keep the zero until their book is re-distilled.

- **glean: `venue_aliases` is actually consulted.** The paper-audit
  data set documented `venue_aliases` as a map of informal-to-canonical
  venue spellings, but no grader read it: `grade_container` checked
  the whitelist against the raw value only, so an aliased spelling of
  a whitelisted venue was still flagged `venue_not_in_list`. The
  container grader now canonicalizes the value through the alias map
  (case-insensitively) before the whitelist membership check. The
  shipped default alias map is empty, so behaviour changes only for
  libraries whose data overlay sets aliases.

- **ingest, glean, runtime: the vectors-reset `--resume` hint prints
  when a reset actually fails.** Both reset reports carried a
  `failed_intake` field documented as "returned to the caller
  alongside this report", but every failure path dropped the report
  while returning the error, so the field was `None` in every report
  a caller could observe — and the `vectors reset` / `papers vectors
  reset` commands checked it on the success path, leaving their
  resume guidance unreachable. The dead field and branches are gone;
  the commands now print the resume hint on the actual failure path.
  The failing intake remains identifiable on disk: it keeps its
  `Extracted` status and the pipeline audit records the failure.

- **runtime: the `mcp.availability` snapshot reports the real write
  state.** `events.snapshot` and the `events.subscribe` burst
  hardcoded `paused: false` for the `mcp.availability` channel, so a
  client connecting while a write command held the runtime-wide write
  mutex saw the opposite of the truth — in the same bundle whose
  `daemon.state` said `writing`. The snapshot now derives `paused`
  from the RPC write source that the live events already track.

- **rerank: the client enforces `top_n` and descending-score order
  itself.** The rerank client passed the server's result list through
  unchanged apart from an index bounds check, so a backend that
  ignored `top_n` or answered out of order silently broke the
  documented "at most `top_n`, descending relevance" contract that
  the search pipeline's rerank stage builds on. The client now sorts
  by descending score (stable, total order) and truncates to `top_n`
  after parsing; a mock test feeds a shuffled, overlong response to
  pin the enforcement. The supervised llama-server backend already
  conformed, so searches against it are unaffected.

- **runtime: `papers.metadata.set` names the abstract field
  `abstract_text`.** The paper write surface accepted `abstract`, a
  field name the effective view never produces — an override stored
  under it was invisible to every effective-view consumer, including
  the audit. The editable set now uses the effective-attrs name
  (`abstract_text`), matching the book-side surface; `abstract` is
  rejected with the usual not-editable error. Any override row
  already stored under `abstract` should be re-set under
  `abstract_text`.

- **extract, runtime: one format allowlist, enforced before
  enqueueing.** The queue's directory-walk allowlist had drifted from
  the extractor's adapter surface: it admitted `mobi`/`azw3`, which
  have no adapter and always failed later at EXTRACT as a `failed`
  queue job with a buried error, and it silently skipped
  `html`/`htm`/`xhtml`, which extract fine. Explicitly submitted
  single files bypassed the list entirely. The allowlist now lives in
  `bookrack_extract` next to the format detector (EPUB / PDF / TXT /
  HTML), the walk consumes it from there, and `ingest.submit`,
  `glean.submit`, and the direct single-file ingest command check it
  up front — an unsupported file is refused with an actionable
  message (mobi/azw3 point to EPUB conversion) instead of becoming a
  job that cannot succeed.

- **ops: `library.info` distinguishes broken stores from missing
  ones.** Every failure used to collapse into the same absent values
  a fresh library shows: an unopenable corpus fell back to blank
  stamps, a catalog with a newer schema showed an empty on-disk
  version next to the expected one, and a vector store refused for
  reader age looked identical to one never built. The card gains
  `catalog_error` / `corpus_error` / `vectors_error` fields (papers
  side included) carrying the open failure's reason; a missing store
  stays a plain absence, and count-class fields keep their
  best-effort behaviour.

- **diagnose: bundles record why a store section is absent.** The
  corpus collector opened corpus.db through the writable door —
  creating it on a bare root and taking the write lock on a live one
  — and both database collectors reduced an open failure to a log
  line, leaving the bundle section silently missing. Collectors now
  open read-only, and a store that is missing or unopenable writes
  `<section>/open-error.json` distinguishing the two states (file
  name only, never the full path). A vectors sidecar that exists but
  fails to load is recorded the same way.

- **refs, corpus, ops, query: read paths no longer materialize
  database files.** `Refs::open` and `Corpus::open` create the
  database when it is absent, so a read reaching for them left an
  empty schema behind as a side effect of a query — and a later
  "does this library have reference data?" check on file existence
  read the wrong answer. `refs` gains `Refs::open_read_only`
  (strict read-only flags, no migration, a `user_version` past the
  target refused as `SchemaTooNew`), and every corpus read path in
  `ops` and `query` moves to the existing `Corpus::open_read_only`.
  The read connections now block writes outright and skip the
  schema-apply and version-reconciliation writers. MCP
  `reference.lookup` against a library that has never run `distill`
  now reports an open error instead of silently creating
  `reference.db`; `reference.overlay_set` keeps the writable door.

- **refs: a lookup miss now retries with the latin key form.** An
  exact `reference_lookup` query that yields no hit is retried once
  with the query lower-cased and stripped of non-alphanumeric
  characters — the same projection distill uses to build latin entry
  keys — so `Objet a` finds the entry keyed `objeta`. The reply still
  echoes the original query; CJK keys stay exact-match.

- **distill: book slugs are validated against `[a-z0-9_-]+`.** A
  `book.toml` whose `book_slug` is empty or steps outside the closed
  lower-case character set is rejected at validation time. The slug
  is the authority segment of `refs://` URIs, whose parser splits at
  the first `#`; the closed set keeps that split unambiguous.

- **runtime: the queue snapshot moves into a daemon state
  directory.** The persistent ingest queue used to live as
  `.bookrack-queue.json` under the served library's data root; a
  queue that spans libraries does not belong to any one of them. It
  now lives as `queue.json` under a daemon state directory —
  `BOOKRACK_DAEMON_STATE_DIR` when set, the platform per-user data
  directory (`bookrack/daemon`) otherwise. A snapshot found at the
  old location is migrated on daemon start; the job schema is
  unchanged.

- **embed, query: the dimension probe is cached per model and
  URL.** Opening several libraries (or the books and papers sides of
  one) against the same embedding model used to pay one probe
  round-trip per open; the first successful response now records the
  model's dimension process-wide and later probes for the same
  `(model, url)` answer locally.

- **obs, runtime: daemon logs move into the daemon state
  directory.** The rolling JSON log and crash reports used to land
  under the served library's data root (`<data_root>/logs/`); they
  now land under `logs/` in the daemon state directory, so a daemon
  process has one log stream regardless of which library it serves.
  Logs already written under a data root stay where they are;
  `bookrack diagnose` collects from both locations.

- **runtime: `library.set_default` persists the default to the registry;
  the in-memory pointer becomes a cache.** The RPC previously flipped a
  daemon-local pointer that evaporated on restart, leaving the registry
  file as a second, divergent home for the default. It now writes the
  on-disk registry first, then refreshes the in-memory pointer — a cache
  of that on-disk value — so the change survives a restart and the
  daemon's routing follows immediately. An external registry write
  (another process, the offline CLI) is not pushed into the cache; a
  restart re-seeds it. An unknown name is reported as `-32010` (invalid
  library) rather than `-32602`, aligning the in-memory check with the
  on-disk one and with the code the method already documented.

- **config: a library's profile reference resolves from the manifest,
  then the registry cache.** The `config.toml` layer between them is
  gone with the field, so `config.toml` is no longer a reported origin
  for a profile reference (`index-profile current --json` and `doctor`
  emit `manifest` or `registry`).

- **cli: `libraries config` accepts a narrower key set.** `embed_model`,
  `mcp_addr`, and `log_directive` are refused as unknown keys — the set
  path has no entry for a retired key at all, while the by-name refusal
  that names the way out is what *loading* a file carrying one gives
  you. `--unset` still accepts them, since deleting the line is the
  cure. `index_profile` is the exception among the retired four: the
  verb intercepts it before the `config.toml` path and declares it into
  the library manifest instead.

- **cli: `bookrack init` writes only `ollama_url` into a new root's
  `config.toml`.** It previously wrote `embed_model` too, which would
  have produced a root the very next command refused to load.

- **cli: `libraries fork` and `vectors reset` guidance points at the
  index profile** rather than at the removed environment variable.

### Removed

- **config, runtime, cli: `BOOKRACK_EMBED_MODEL` and the `config.toml`
  `embed_model` and `index_profile` fields are gone; the embed model is
  the index profile's fact and nothing outranks it.** A library's embed
  model is the semantic identity of its vectors — which model wrote
  them, and so which model can read them — so it is declared by the
  index profile the library references. The resolution chain is now
  profile, then the built-in default; `BOOKRACK_EMBED_MODEL` is no
  longer read. A `config.toml` still carrying `embed_model` or
  `index_profile` is refused by name with the way out rather than
  silently ignored, since dropping the field would change which model a
  write path resolves without the operator seeing it; `libraries config
  <name> --unset <key>` still deletes either line, and is the cure the
  refusal prescribes. Both keys were deprecated with a per-process
  warning and a `doctor` row in 0.9.0. See
  [`docs/UPGRADE.md`](docs/UPGRADE.md) for the per-library migration.
  The guardrails that existed only to police the old precedence go with
  it: the `index-profile apply` masking refusal and the profile/field
  model-conflict error no longer exist, because neither is reachable.

### Fixed

- **index-profile: `current` and `apply` select their library through
  the shared resolver.** Both verbs read the registry alone: they
  honoured `--library`, ignored `--data-dir` after accepting it, never
  looked at `BOOKRACK_DATA_DIR`, and could not name a data root the
  registry did not carry. A `--data-dir` or data-root-variable
  invocation therefore reported on — or derived a plan for — whatever
  library the registry's `default` pointed at, silently, and on a
  machine with no registry both verbs failed outright even with the
  data root set in the environment. They now resolve through
  `Config::resolve`, so the whole precedence ladder applies
  (`--data-dir`, `--library`, the data-root variable, the portable
  layout, then a registry `default`), and a path-class root claims its
  registry name by manifest uuid or by path the way every other command
  does. Two consequences: an unregistered root is a valid target —
  `apply` writes the declaration the manifest owns and reports that
  there is no registry entry to refresh, instead of minting one — and
  the executing `apply` asserts the running daemon against the resolved
  root, not against a registry name derived separately from it. The
  subcommand-local `--library` flags are gone; the global flag of the
  same name, accepted on either side of the subcommand, replaces them.
  `current --json` gains a `registered` field, and its `library` field
  now carries the registry name, else the manifest's birth name, else
  the root's directory basename.

- **doctor: the index-profile summary counts the libraries it
  checked.** The coherence pass selects libraries by their effective
  profile reference — the manifest first, the registry's cached copy
  second — while its clean summary counted only entries whose registry
  cache was populated. A library that declares its profile in the
  manifest alone was inspected and then left out of the total, so the
  row could read `0 referenced` after checking one. The summary now
  counts the set the pass actually walked.

- **doctor: a registry that cannot be read is reported instead of
  passing for no registry at all.** Both registry-backed sections
  resolved the library registry with a pattern that folded a read or
  parse failure into the "no registry is configured" case, so a corrupt
  `registry.toml` produced exactly the output of a machine that never
  had one: the registry-consistency and index-profile-coherence
  sections disappeared without a word, and the report a user pasted
  into a bug looked healthy. The two sections now share one resolution
  of the registry. A registry that exists but cannot be read raises a
  `registry` WARN row naming the file and the reason, and the
  index-profile section states that its check was skipped rather than
  leaving an absent section to be read as a clean one. A registry path
  that does not exist yet stays silent as before — the write verbs
  create the file on first use.

- **cli: the `papers list` / `papers find` footer keeps quiet about a
  total it was not given.** A response without a `total` was read as
  a total of zero, so a page of three rows footed itself `(3 of 0)`.
  The count line is now printed only when the response carries the
  size of the result set.

- **cli: the `papers metadata` writes honour `--json` and `--quiet`.**
  All ten verbs — `reaudit`, `set`, `clear`, `void`, `ack`,
  `approve`, `reject`, `reopen`, `contributor_add`,
  `contributor_remove` — printed their one-line summary
  unconditionally, so `--json` produced an English sentence instead
  of a payload and `--quiet` produced one instead of silence. They
  now settle like the book-side peers: nothing under `--quiet`, the
  server's response object under `--json`, the same summary line in
  human mode.

- **cli: `papers show` no longer prints the abstract body inside its
  key-value card.** The card renders the effective biblio section
  key by key, and `effective_biblio` carries `title` and
  `abstract_text` alongside every other field — both of which the
  card already rows separately. The title therefore appeared twice,
  and the abstract appeared once truncated to its first 80 characters
  and once in full: on a piped stdout, where the table has no
  terminal width to wrap against, a 2000-character abstract rendered
  as a single 2000-column line. The biblio section now skips the two
  keys it duplicates. The `--json` payload is unchanged — both fields
  stay in `effective_biblio` for scripted consumers.

- **cli: a confirmation that could not be asked is a user error, not a
  decline.** Every destructive prompt read an end-of-file stdin as
  "the operator said no", printed `aborted`, and returned exit `0`.
  On a caller whose stdin is `/dev/null` — cron, systemd, most CI
  runners — that made `bookrack corpus rebuild`, `vectors reembed`,
  `remove`, their three `papers` peers, `libraries remove --purge`,
  `libraries add`/`register`, and `libraries fork` report success for
  a run that changed nothing. `docs/UPGRADE.md` names `corpus rebuild`
  as the refresh command after a corpus schema bump, so a scripted
  upgrade could carry on against a tree it never rebuilt.
  Confirmations now settle on three outcomes rather than two: an
  answer that agrees, an answer that declines (still exit `0`, still
  `aborted; no changes written`), and a stream that carries no answer
  at all, which is the new `ConfirmationUnanswerable` error — exit `2`
  with a message naming the action, the reason, and `--yes`. An empty
  *line* is still a decline; only an empty *stream* is unanswerable.
  The abort notice moves from stdout to stderr on the two shared
  helpers, so `--json` output is no longer interleaved with it.

- **cli: a confirmation read on a non-terminal stdin is bounded.** A
  pipe that stayed open but never carried an answer parked
  `read_line` forever. `libraries remove --purge` takes the data
  root's exclusive lock *before* it prompts, so a stuck run held the
  library against the daemon until someone killed the process. A
  terminal is still waited on indefinitely — there is a human reading
  the prompt — but any other stdin now gets an answer window, after
  which the run is a user error and the lock is released.
  `BOOKRACK_CONFIRM_TIMEOUT_SECS` sets the window (default `120`, `0`
  to wait indefinitely). The bound keys on silence, never on the
  absence of a TTY, so `echo shelf | bookrack …`, `ssh host …`
  without `-t`, and Git Bash on Windows — where `is_terminal` is
  false with a human at the keyboard — can all still answer.

- **runtime: a queue tick is published only once the state it describes
  is on disk.** Every `queue.tick` promises values derivable from the
  on-disk queue document, but the worker loop published its
  crash-recovery, pull, and outcome ticks even when the atomic save
  failed — so a subscriber could act on state a crash recovery would
  never replay. All three publishes are now gated on the persist
  result; a failed save logs the error, and the next successful save
  carries the full state forward.

- **runtime: `daemon.shutdown` no longer swallows the `stopping`
  transition.** The dispatcher published `daemon.state = stopping`
  only after the connection tasks had already exited on the shutdown
  broadcast, so an attached `events.subscribe` client never saw the
  notification the channel documents — the daemon simply went quiet.
  The transition is now published before the broadcast fires, and a
  connection task flushes the events queued on its subscription on the
  way out, so a client watching a daemon stop is told that it is
  stopping.

- **runtime: the book-side `metadata.*` methods report a bad id, field,
  role, or contributor row as invalid params again.** Rewording the
  operator-facing failures with a bare bail formatted the typed
  `OpsError` into a string, dropping it out of the error chain that
  the control plane classifies by downcasting. Unknown intake, unknown
  metadata field, unknown contributor role, and unknown contributor row
  therefore all answered `-32603 internal error` instead of `-32602
  invalid params` — telling a caller that had merely mistyped an id to
  escalate rather than to fix the request. All fourteen affected arms
  across the nine verbs now keep the typed error in the chain, under
  the operator-facing context line where one applies. The `papers.*`
  peers were never affected.

- **audit-profile: an out-of-range page-count overlay is refused
  instead of silently clamped.** `chars_per_page_ocr` and
  `chars_per_page_doubt` in an `audit-rules/` overlay went through a
  bare cast, so a negative or non-finite count became `0` and an
  oversized one became `u32::MAX` — a mistyped threshold quietly became
  a different threshold. Non-finite, negative, and out-of-range values
  are now rejected at load time by name; fractional counts still
  truncate as before.

- **corpus: a read-only open checks the schema-version stamp.** The
  stamp is documented as checked on every subsequent open, but
  `open_read_only` ran only the table-spec conformance check, so a
  corpus a different revision built opened read-only as long as its
  table shapes still conformed. The read-only path now reads and
  classifies the stamp, refusing a differing revision; a missing stamp
  is still accepted without writing one. This matters more than it used
  to: this release moves most read paths onto the read-only door.

- **config: a blank `BOOKRACK_REGISTRY` falls through to the platform
  default on the write side too.** The write verbs read the variable
  raw, so `BOOKRACK_REGISTRY=` — an empty export, common in scripts and
  CI — resolved to an empty path rather than to no value. The read side
  and `libraries list` already trimmed it and treated blank as unset;
  the write side now agrees.

- **dbkit, catalog: the catalog read-only door no longer creates
  catalog.db.** `Catalog::open_read_only` opened with default flags,
  so any catalog read on a fresh root — `library.stats`,
  `library.info`, and every other consumer — left a zero-byte
  database behind and then failed schema verification on it. The
  door now uses the strict read-only flags, a missing file is
  refused at open, and the default-flags helper is deleted: its
  recorded rationale (readers need default flags to create the WAL
  sidecars) does not hold on the pinned SQLite, where a strict
  read-only connection creates the sidecars itself.

- **runtime: `bookrack verify` no longer creates the corpus it
  reports on.** The not-initialised guard checked only catalog.db
  while the corpus was opened through the writable door, so a root
  mid-ingest — catalog present, corpus not yet — had corpus.db
  created, schema-stamped, and reported `ok` by a read-only
  diagnostic, which also took the daemon's exclusive write lock.
  Each store is now probed independently and opened read-only; an
  absent store renders as missing.

- **runtime: doctor no longer calls an unopenable corpus coherent.**
  A corpus.db that exists but cannot be opened — corrupt, newer
  schema, locked — collapsed into the same state as "no index built",
  and the index-profile coherence check printed a green "coherent
  with their built indexes". The unreadable state now surfaces as a
  WARN row carrying the reason, `index-profile apply` planning
  refuses instead of planning against it, and `index-profile status`
  reports it.

- **ops: `library.vectors_status` no longer materialises an empty
  lance layout.** With a `vector_dim` stamp present but the lancedb
  store deleted or never built, the status query created the
  directory and an empty chunks table as a side effect; it now
  attaches through the non-creating open and reports the empty
  status.

- **cli, runtime: read-shaped commands stop opening the catalog
  writable.** `bookrack retrieval` and the book side of `bookrack
  runs` materialised and migrated catalog.db on a fresh root just to
  read from it; the dryrun previews created and migrated a library to
  record a single lifecycle row. All of them probe for the file
  first, the readers open read-only, and a missing catalog renders
  as an explicit zero.

- **cli: `remove --purge` no longer trusts two file names.** The
  purge gate accepted a probable root on the existence of
  `catalog.db` and `corpus.db` alone, so two empty files created by
  hand authorised deleting a directory's bytes. A probable root must
  now show the SQLite magic behind at least one of the two names —
  deliberately not a schema-validating open, so roots from older or
  newer binaries stay purgeable — and an unreadable root refuses
  with its reason.

- **runtime: a shutdown fired before the drain begins is no longer
  lost.** `DaemonRuntime::run_until_shutdown` subscribed to the
  shutdown broadcast only when it started draining, so a shutdown
  sent in the window between bring-up and the drain — a fast signal,
  an early `daemon.shutdown`, or an embedding caller's direct send —
  was silently dropped and the daemon waited forever. The receiver is
  now subscribed when the channel is created, so a pre-drain shutdown
  is buffered and honoured.

- **obs: a second tracing-subscriber install no longer panics.**
  `bookrack_obs::init` called the panicking `init()`, so a process
  that already carries a global subscriber — an embedding host with
  its own tracing setup, or a test booting two runtimes back to back
  — aborted at bring-up. It now keeps the first subscriber and prints
  a notice; a process that owns its subscriber is unaffected.

- **runtime: `bookrack init` honors `BOOKRACK_REGISTRY`.** The wizard's
  finalize step resolved the registry through the platform-default-only
  path helper, so with `BOOKRACK_REGISTRY` set the new library's
  `default` entry still landed in the platform-default file — and a
  follow-up `--library`, which reads the env-named registry, could not
  find the library init had just created. The wizard now resolves the
  registry through the same helper as every other write verb: the
  env-named file when the variable is set, the platform default
  otherwise.

### Security

- **deps: `quinn-proto` moves to 0.11.16, clearing GHSA-4w2j-m93h-cj5j.**
  The advisory (high) is remote memory exhaustion from unbounded
  out-of-order stream reassembly in QUIC. `quinn-proto` enters the
  lockfile only through `reqwest`'s optional QUIC path, which this
  workspace does not enable — `reqwest` is taken with
  `default-features = false` and a narrow feature set — so the crate
  resolves but never compiles into a binary. This clears a lockfile
  advisory rather than fixing anything reachable in bookrack.

- **deps: `postcss` moves to 8.5.22, clearing GHSA-r28c-9q8g-f849.**
  The advisory (high) is a path traversal in the previous-source-map
  auto-loader that discloses arbitrary `.map` files. `postcss` is a
  build-time dependency of the desktop shell's web assets, reached
  transitively through `vite`; it runs only during `pnpm build` and
  ships nothing into the released bundle.

## [0.9.0] - 2026-07-17

### Added

- **config, cli: the library manifest carries the index-profile
  reference; the registry entry becomes a regenerable cache of it.**
  `bookrack-library.toml` gains an optional `index_profile` key, and
  declaring a profile — through `index-profile apply` or `libraries
  config <name> index_profile=<p>` — writes it there in one atomic
  write, then refreshes the registry cache and sweeps a superseded
  `config.toml` declaration. The reference now travels with the data:
  copy a root to another machine, `libraries register` it, and its
  profile comes along; `libraries scan` refills the cache for every root
  it finds. Resolution reads manifest, then `config.toml`, then the
  registry entry, so references declared the old way keep working
  untouched — see [`docs/UPGRADE.md`](docs/UPGRADE.md) for the one-command
  migration. `format_version` stays at 1: the key is optional and
  additive, and unknown keys were always tolerated.

- **session, runtime: data roots are guarded by an exclusive
  `.bookrack.lock`.** The daemon takes the new root lock during
  bring-up — after resolving its configuration, before opening anything
  under the root — and holds it until shutdown, so a second daemon
  pointed at the same data root fails to start instead of racing the
  first one through SQLite, LanceDB, and the queue snapshot. This
  closes the gap that two different `BOOKRACK_RUNTIME_DIR` values left
  open: the session lock only ever bound one daemon per runtime
  directory, never one writer per data root. Offline read-only commands
  (`distill`, `runs`, `retrieval`, `doctor` diagnostics) do not take the
  lock and keep working alongside a serving daemon; a read-only data
  root, which cannot host a lock file at all, is served unlocked with a
  warning.

- **runtime: `working` daemon state, and the lifecycle state is now
  derived instead of assigned.** `daemon.state` / `status.state` gain a
  fifth value, `working`: the queue worker is executing a job, without
  the write-mutex and MCP-pause semantics that `writing` implies.
  Internally the single state flag is folded from independent activity
  sources (RPC write session, executing queue jobs, degraded
  conditions, shutdown) by precedence `stopping > writing > working >
  degraded > idle`, so overlapping activities can no longer clobber
  each other's transitions — an RPC write finishing while a queue job
  still runs falls back to `working`, not `idle`.

- **mcp, runtime: `library.show_toc` / `library.show_paper_toc` are
  paginated.** Both TOC reads accept optional `offset` / `limit`
  parameters (the limit defaults to and is clamped by the 2000-entry
  cap) and return `total` and a `next_offset` cursor alongside the
  existing `truncated` flag. A TOC larger than one page is now
  reachable page by page — previously everything past the cap was
  silently unreachable. Requests without the new parameters return the
  same entries as before.

- **mcp, runtime: TOC reads gain `titles_only` and `max_depth`
  projections.** With `titles_only`, each TOC entry shrinks to
  `node_id` / `title` / `depth` — enough to scan a book's structure
  and address a follow-up span read at a fraction of the response
  size. `max_depth` keeps only the shallow levels (the book root is
  depth 0, so `max_depth: 1` is the root plus its top-level
  divisions). Both compose with pagination, and `total` counts the
  filtered set.

- **mcp, runtime: `library.show_book` / `library.show_paper` carry
  `toc_stats`.** The detail responses gain an aggregate of the
  ingested TOC — `entry_count` (the book root included) and
  `max_depth` — or `null` when the item has no corpus nodes, so a
  caller can pick a `show_toc` pagination or projection strategy
  before pulling any entries. The `show_metadata_audit` response
  embeds the same detail shape and carries the field too.

- **mcp, runtime: TOC reads gain a `title_substring` filter.**
  `library.show_toc` / `library.show_paper_toc` can keep only entries
  whose title contains a substring (ASCII case is ignored; `LIKE`
  metacharacters match literally), so locating one chapter by name is
  a single filtered call instead of a full TOC pull. Composes with
  pagination and the projections; `total` counts the filtered set.

- **config, cli: `config.toml` gains `index_profile` and a `[search]`
  table.** A library's per-root config can now name the index profile it
  runs under and pin the two retrieval knobs (`search.top_k`,
  `search.weak_threshold`) that were previously env-only. `bookrack
  libraries config` accepts the three new keys — dotted keys edit the
  nested `[search]` table, numeric values are written as TOML numbers,
  and an `index_profile` reference is refused at write time when it does
  not resolve or fails static validation. The resolution chains are
  pinned: `BOOKRACK_EMBED_MODEL` > explicit `embed_model` > the
  profile's model > default, and `BOOKRACK_SEARCH_*` > `[search]` >
  default.

- **index-profile, runtime: `index-profile current` and `index-profile
  diff`.** `current [--library <name>]` reports, offline and read-only,
  the profile a library effectively runs under — the reference's origin
  (`manifest`, `config_toml`, or `registry`), any lower-priority source
  still naming a different profile (`drift`), the resolved
  embed/ann/reranker combination, the effective embed model, and a
  field-by-field comparison against the built index stamps. `diff <a>
  <b>` compares two profiles field by field. Both take `--json`.

- **index-profile, runtime, cli: `index-profile apply` reconciles a
  library with a profile.** The high-level path for switching embedding
  models or ANN parameters: statically validate the target profile,
  refuse when `BOOKRACK_EMBED_MODEL` or an explicit `embed_model` field
  would mask it, compare the recorded stamps and the persisted ANN
  configuration per pipeline (books and papers derive independently;
  an unused pipeline is skipped), and derive the action list — a
  destructive `reset` (followed by the `rebuild` that realizes the
  declared index) when the embed model or dimension changed, a
  `reembed` for a chunking/normalization version bump, a `rebuild` or
  `drop` that realizes the declared ANN state, a `stamps reconcile`
  for missing stamp records. Applying to an already-consistent library
  still writes the profile reference.
  `--dry-run` prints the plan offline; executing routes every action
  through the daemon queue in order, one result line per step. A plan
  containing a reset demands the library name retyped (or `--yes`), and
  the recommended rehearsal is `libraries fork` → apply on the copy →
  verify → apply in place. The target declaration is written to the
  library manifest after confirmation and before the first action, so an
  interrupted run reports "declaration ahead of stamps" in `current` and
  a re-run re-derives only the remaining actions.

- **config, runtime, cli: `bookrack doctor --install-reranker` installs
  the pinned reranker artifacts.** The reranker backend's two native
  artifacts — the `llama-server` binary (llama.cpp release `b9934`,
  unpacked whole so the executable keeps its dynamic libraries beside
  it) and the `Qwen3-Reranker-0.6B` GGUF model — are now pinned by
  SHA-256 in the config crate (`LLAMA_SERVER_VERSION.md` documents the
  pair) and installed into per-user managed directories by the new
  doctor verb, which downloads whichever is missing and is a no-op
  when both are in place. Two new escape hatches,
  `BOOKRACK_LLAMA_SERVER_BIN` and `BOOKRACK_RERANKER_MODEL`, name the
  artifacts directly and are authoritative when set.

- **rerank, runtime, config: the reranker backend — a supervised
  llama-server subprocess with an operator-URL escape hatch.** A new
  `rerank` crate wraps llama-server's `/v1/rerank` endpoint behind the
  same typed error contract as the embed client. When a library's
  effective profile enables a reranker stage, the daemon now brings up
  a verified backend before serving: by default it spawns the pinned
  `llama-server` on a loopback port, holds startup until `/health`
  reports the model loaded, restarts it with backoff if it crashes,
  stops it TERM-then-KILL at shutdown, and kills a recorded orphan
  left by a killed daemon. Setting `reranker.url` in `config.toml` (or
  `BOOKRACK_RERANKER_URL`) switches to an operator-run server, probed
  once at startup instead of spawned. The `[reranker]` table also
  carries `ctx` and `threads` for the supervised server, all three
  keys writable through `bookrack libraries config`. `bookrack doctor`
  grows a reranker section (binary, model, backend status) that
  appears only when the effective profile enables the stage.

- **index-profile, ops, runtime: the reranker stage is live —
  `qwen3-4b-quality` becomes a runnable profile.** A profile whose
  `[reranker]` section names a cross-encoder no longer refuses
  startup: the daemon brings up the verified backend, and every search
  op then recalls the profile's `top_k_in` candidates, scores them
  through the reranker, and returns at most `top_k_out` passages
  ordered by relevance, each citation carrying a `rerank_score`
  alongside its ANN distance (the field is absent for reranker-less
  libraries, so their wire shape is unchanged). The unified
  book+paper search reranks the merged candidate window, so the stage
  scores one profile-sized set regardless of how candidates split
  across stores. A stage failure fails the search — the profile
  promises an atomic retrieval combination, and under the supervised
  backend an outage is a self-healing restart window — rather than
  silently returning the unreranked order. The built-in
  `qwen3-4b-quality` profile is finalized to the implemented backend
  (`llama-server`, candidate window 50 -> 10), the validator now
  rejects any other reranker backend, and `index-profile
  current`/`apply` drop their not-implemented notes; `apply` hints at
  the daemon restart that brings the backend up.

### Deprecated

- **config: `BOOKRACK_EMBED_MODEL` and the `config.toml` `embed_model`
  field, both removed in the next minor.** A library's embed model is the
  semantic identity of its vectors — which model wrote them, and so which
  model can read them. That is a library-level fact, and it belongs to
  the index profile the library declares, not to a process-level variable
  or a per-root field that silently outranks the profile. Both layers
  still work and still win; each now warns once per process when it is in
  effect, `bookrack doctor` reports the same as a warning row, and
  `libraries config <name> embed_model=<v>` warns as it writes. Migrate
  by declaring the model through an index profile and checking that
  `index-profile current` reports no stamp mismatch — that line compares
  the profile against the vectors you already have, which is the question
  that matters — before you drop the override.
  [`docs/UPGRADE.md`](docs/UPGRADE.md) has the per-library steps. After
  removal, a `config.toml` still carrying the
  key will fail loudly rather than resolve a model you did not ask for.
  The `BOOKRACK_SEARCH_*` and embed-batching variables are unaffected:
  they configure a process, not a library.

### Changed

- **config, runtime: conflicting profile declarations no longer refuse
  startup — the highest-priority source wins and the drift is
  reported.** A `config.toml` and a registry entry naming different
  profiles used to be a hard error that stopped the daemon from starting
  and `index-profile current` from reading. With the manifest as the
  single truth, a lower-priority source naming something else is a stale
  cache, not an irreconcilable conflict: resolution takes the winner and
  carries on. `index-profile current` reports every stale copy in a
  `drift` list (exit 0 — it is a finding, not a failure), `doctor` warns
  about the same, and both name the repair. `current`'s `origin` gains
  `manifest` and its `--json` token is now the serde form
  (`config_toml`); the `config.toml + registry` origin is gone, since
  sources no longer have to agree to be usable.

- **cli: `libraries remove --purge` refuses a data root that is
  currently in use.** The purge takes the root lock before its detect
  gate, so a root a daemon is serving is now refused (exit 2, naming the
  holder's pid and role) instead of being deleted out from under it. The
  lock is taken ahead of the typed confirmation, so the conflict surfaces
  before the operator types the library name and no writer can attach
  while the prompt waits. `libraries remove` without `--purge` touches no
  data and takes no lock.

- **config: the registry's entry-table format is final.** Every write
  path emits table-form entries and upgrades a legacy bare-string
  registry in place; the legacy string form remains readable
  permanently. The long-unused single-purpose writer
  (`merge_library_into_registry`) is gone — all writers go through the
  full entry upsert.

- **cli, config: `libraries list` reads the on-disk registry directly.**
  The verb no longer asks the daemon, so it works with nothing running
  and shows every registered library — name, default marker, kind, and
  data root — instead of only the library the daemon had warm. The
  registry file resolves the same way the write verbs resolve it:
  `BOOKRACK_REGISTRY` when set, else the platform-default registry.

- **cli: the `vectors` and `stamps` namespaces (books and papers) are
  demoted to low-level escape hatches.** Their help now points at
  `bookrack index-profile apply` first; the verbs themselves are
  unchanged.

- **runtime: RPC handlers re-read `config.toml` per call when resolving
  the effective index profile.** The daemon previously served the root
  config snapshotted at bring-up, so a profile declaration written
  while it ran was invisible to `vectors`/`stamps` handlers until a
  restart. The `status` response now also carries
  `queue_worker_enabled`, letting clients that would enqueue work
  refuse a headless daemon up front.

- **runtime: a referenced index profile now takes effect, and conflicts
  refuse startup.** The daemon (and every offline embedding command)
  resolves its embed model through the effective index profile. An
  explicit `embed_model` that contradicts the referenced profile's model
  is a startup error with both values and the repair paths spelled out.
  An undefined or unloadable profile reference no longer passes
  silently. (Two *reference* sites naming different profiles was also an
  error here for part of this cycle; it is drift now — see the manifest
  entry above.)

### Fixed

- **runtime: the `degraded` daemon state is now assigned.** The variant
  existed in the type, the wire format, and the docs but no runtime
  condition ever produced it. Two causes now drive it, each with its
  own exit: the queue worker pausing itself after a process-level job
  failure (cleared by `queue resume`; an operator-initiated pause does
  not set it), and the supervised reranker backend crash-looping
  (three consecutive respawn attempts within one outage; cleared on
  reaching ready). Ongoing `writing`/`working` activity outranks
  `degraded`, so the condition surfaces once the daemon quiesces.

- **runtime: `daemon.state` no longer reads `idle` during queue-driven
  ingest.** Only the RPC write path ever flipped the state flag, so a
  batch ingest running for hours reported an idle daemon on `status`
  and the `daemon.state` channel. The queue worker now raises the
  `working` source for exactly each job's execution span.

- **runtime: queue job outcomes reach the structured log channels.**
  The per-job completion line (`queue: <id> <name> done/skipped/
  failed ...`) was written straight to the daemon's stderr, bypassing
  the tracing pipeline — `bookrack logs --follow`, `logs.tail`, the
  `log` event channel, and the rolling log file never saw it, so a
  remote observer could only infer job outcomes from `queue.tick`
  summaries. The line is now emitted as a `tracing` INFO event (with
  the full job id as a structured field) and reaches all three log
  rails; the operator-facing stderr marker is unchanged in substance.

- **cli, session: the library-mismatch pre-flight no longer trusts a
  dead session's lock file.** The session lock's liveness lives in the
  flock — the file is deliberately never deleted, so its recorded
  `data_dir`/`library_name` outlive the daemon that wrote them. The
  pre-flight read that content without checking the flock and reported
  a `LibraryMismatch` ("running daemon serves ...") for any routed
  command whose explicit `--library`/`--data-dir` named a different
  library, even with no daemon running — and the error's `bookrack
  quit` advice was a dead end against a dead daemon. The check now
  probes the flock first (new `bookrack_session::lock_is_held`) and
  stays silent when nobody holds it; a held lock still refuses a
  mismatched selection.

- **cli: the `libraries config` help lists every accepted key.** The
  hand-written "Accepted keys" enumeration predated the config
  surface's growth and omitted six keys the command accepts —
  `index_profile`, `search.top_k`, `search.weak_threshold`,
  `reranker.url`, `reranker.ctx`, and `reranker.threads` — so the
  reference-conflict error's suggested repair named a key the help
  claimed unsupported. The help now lists all of `ROOT_CONFIG_KEYS`,
  the `--unset` help states the registry-side clearing, and a guard
  test holds the enumeration in lockstep with the constant.

- **cli: `libraries config --unset index_profile` clears both
  reference sites.** `index-profile apply` declares the profile
  reference twice — `config.toml` and the registry entry — but the
  unset side edited only `config.toml`, so the registry-side reference
  kept resolving and the profile silently survived its own removal;
  clearing it took a hand edit of `registry.toml`. The unset now
  clears every other copy in the same run and says so
  (`unset index_profile (library manifest)`; the JSON report gains a
  `registry_refreshed` field), and a note reminds the
  operator that a running daemon keeps serving the old profile — and
  any supervised reranker — until it restarts.

- **config: `--library` falls back to the platform-default registry.**
  The flag resolved names only through the `BOOKRACK_REGISTRY` file and
  errored without one — yet on a standard install the wizard and the
  `libraries` verbs write the platform-default registry and no env var
  is ever set, so the documented selection flag was unusable while
  `libraries list` and `doctor` showed the very entries it refused to
  see. The lookup now consults the `BOOKRACK_REGISTRY` registry first
  and the platform-default registry second, the precedence every other
  registry consumer already applies: a name both registries carry
  resolves to the env registry's entry, an unknown name reports the
  sorted union of both registries' names, and only the absence of both
  registries errors — with the repair message now naming the
  platform-default path alongside the env var.

- **runtime: the supervised llama-server is spawned with a
  workload-sized argument set.** The previous argument set left batch
  size, GPU offload, and context to the server's defaults, which on a
  real library made the supervised reranker unusable three ways: the
  512-token default physical batch hard-failed any query whose
  candidate window held one full-length chunk (rerank requires each
  query+document pair to fit one batch; a 1000-character chunk can
  exceed 512 tokens), CPU-only inference pushed a 50-candidate rerank
  past the control plane's 60 s deadline, and the context defaulted to
  the model's full training window, sizing the KV cache to gigabytes
  for a working set of four pairs. The spawn now pins `-ub`/`-b` 2048
  (covers the chunk cap with headroom), `-ngl 99` (GPU offload with a
  clean CPU fallback), `--slot-prompt-similarity 0` (slot-cache
  scanning degrades rerank throughput), and defaults `-c` to 8192 —
  four slots at the batch cap — while `reranker.ctx` still overrides.

### Security

- **deps: `serde_with` moves to 3.21.0, clearing GHSA-7gcf-g7xr-8hxj.**
  The advisory (medium, no CVE) is a panic in `KeyValueMap`
  serialization on empty sequence or map entries. `serde_with` reaches
  bookrack only transitively, through `lancedb`; no crate here depends on
  it directly and none uses the affected API, so this clears a known
  advisory from the tree rather than fixing anything observed in
  bookrack.

## [0.8.0] - 2026-07-08

### Added

- **index-profile, runtime, cli: `bookrack index-profile` names and
  statically checks a retrieval configuration.** A new `index-profile`
  crate couples the three retrieval knobs — the embedding model, the ANN
  index shape, and the reranker stage — into one named, validatable atom,
  with two built-in presets compiled into the binary
  (`qwen3-0.6b-default`, a product-quantized IVF index with no reranker;
  `qwen3-4b-quality`, an HNSW index with a cross-encoder reranker stage).
  Three read-only verbs resolve locally with no daemon: `index-profile
  list` merges the built-ins with any user profiles under the per-user
  `index-profiles/` directory (marking each `[builtin]`/`[user]` and
  noting shadows), `index-profile show <name>` prints a profile's source
  and its validation result, and `index-profile validate <name>` runs the
  static checks and exits non-zero on any error. Validation enforces the
  product-quantization constraints (`num_sub_vectors` required, dividing
  the dimension, with `dim / num_sub_vectors <= 8`), warns on the
  HNSW recall regression, checks the cross-encoder reranker contract, and
  consults an offline model registry that `--allow-unknown-model`
  bypasses. A user profile shadows a built-in of the same name.

- **runtime: `bookrack doctor` checks registry–manifest consistency and
  index-profile coherence.** Two new row groups. The first walks every
  registry entry and compares it against its on-disk identity manifest,
  warning when the cached uuid is stale, when the data root is missing (a
  move or an unmounted volume), or when the manifest is unreadable — a
  name alias and a kind override stay legal and are not flagged. The
  second, for every entry that records an `index_profile`, resolves and
  statically validates the profile and compares its embed model and
  dimension against the library's built index stamps, warning when a
  referenced profile is undefined, invalid, or disagrees with the built
  index (which would make the daemon refuse to start). Both run on the
  daemon-side and daemon-free doctor paths alike; the coherence check
  opens the corpus read-only and skips silently when it cannot.

- **config, cli: offline `libraries config` reads and edits a library's
  `config.toml`.** `libraries config <name>` resolves the library's data
  root from the registry with no daemon and prints its `config.toml`
  (the parsed knobs under `--json`, the raw file otherwise);
  `libraries config <name> KEY=VALUE ...` and `--unset KEY` edit the
  file in place, preserving hand-written comments and layout. Accepted
  keys are the four `RootConfig` knobs — `ollama_url`, `embed_model`,
  `mcp_addr`, `log_directive` — and an unknown key or a malformed
  `ollama_url` / `mcp_addr` value is refused (exit 2) before anything is
  written. A missing `config.toml` is created on first write. Editing
  `embed_model` warns that re-ingestion is required; a set value already
  shadowed by an environment variable, and the need to restart a running
  daemon, are noted. `config` exposes `set_root_config_values`,
  `read_root_config_text`, `ROOT_CONFIG_KEYS`, and
  `root_config_env_override`.

- **config, ops, runtime: a path-resolved root is identified against the
  registry.** When the data root is won by a path — the `--data-dir`
  flag, `BOOKRACK_DATA_DIR`, or the portable layout — `config` now
  matches it back against the registry, by the root's manifest uuid
  first and then by path, and claims the registered library name instead
  of leaving the root anonymous. `bookrack info` reports how the name was
  identified (`manifest uuid` or `path`), and `bookrack doctor` appends
  the same fact to its `data root` row; a registry selection reports
  nothing extra, since the source already conveys it. The `LibraryInfo`
  DTO gains an optional `library_identification` field, and `config`
  exposes the `LibraryIdentification` enum and a `find_library_by_uuid`
  helper. The precedence itself is unchanged; a path-class daemon that
  previously reported the placeholder name `default` now reports the
  registered name.

- **config, cli, runtime: a shadowed registry default is now visible.**
  When a path-class source wins the data root — the `--data-dir` flag,
  `BOOKRACK_DATA_DIR`, or the portable exe-neighbour layout — a registry
  `default` the operator set still applies on disk but has no effect on
  which root is served. `config` now computes that eclipse once and
  surfaces it three ways: `bookrack info` adds a `shadowed_default` line
  (`registry default '<name>' is shadowed by <source>`), `bookrack
  doctor` turns the `data root` row from OK to WARN with the same fact
  and the remedy (unset the variable or pass `--library <name>`), and
  `libraries default <name>` warns on stderr when `BOOKRACK_DATA_DIR` is
  set to another root and will shadow the default just written. The
  precedence itself is unchanged; only the diagnostics are new. The
  `LibraryInfo` DTO gains an optional `shadowed_default` field.

- **config, cli: offline `libraries add`, `register`, and `remove`, plus
  `scan --register`.** Three write verbs bring an existing data root into
  the registry with no daemon. `libraries add <name> <path>` registers
  under an explicit name; `libraries register <path>` derives the name
  from the root's manifest (or its directory), taking `--name <alias>`
  when the derived name is taken. Both write a fresh identity manifest to
  a root that has none — previewed and confirmed first, unless `--yes` —
  and degrade to a uuid-less entry rather than failing on a read-only
  volume. A registration whose identity uuid already belongs to another
  entry stops for a decision: interactively, move the existing entry to
  the new path; non-interactively, exit with the exact move/`--new-uuid`
  commands. `libraries remove <name>` forgets an entry and keeps the
  data; `--purge` additionally deletes the data root behind a detect gate
  and a typed confirmation. `libraries scan --register` registers every
  confirmed root it finds — turning `scan --volumes --register` into a
  one-command registry rebuild after a reinstall — and skips probable
  roots with a note to add them by hand.

- **config, cli: offline `libraries detect` and `libraries scan`.** Two
  read-only, daemon-free subcommands answer "is this path a bookrack
  data root?". `libraries detect <path>` returns a three-way verdict —
  *confirmed* (a readable identity manifest), *probable* (no manifest
  but the `catalog.db` + `corpus.db` pair is present), or *not a
  library* — reporting an unreadable manifest (foreign magic or a future
  schema version) as its own distinct outcome; it exits 0 for
  confirmed/probable, 1 otherwise, and 2 for a missing or non-directory
  path. `libraries scan <parent>` walks a parent directory's immediate
  children (or, with `--volumes`, mounted volumes two levels deep),
  lists the data roots found, prunes at each hit, and always reports how
  many entries it skipped. Both honour `--json`.

- **config, runtime: data roots carry a self-describing library
  manifest.** Every data root now holds a `bookrack-library.toml`
  naming the library and its stable UUIDv7 identity (`format`,
  `format_version`, `uuid`, `name`, `kind`, `description`,
  `created_at`), so a library describes itself and the registry becomes
  a regenerable cache over the manifests rather than the sole record of
  identity. `bookrack init` writes one for the new root and caches the
  uuid into the registry entry; `libraries fork` writes the fork its own
  manifest with a freshly generated uuid. A root without a manifest
  stays valid, and a v1 reader tolerates unknown keys within v1.x.

- **config, cli, runtime: the library registry carries per-library
  metadata and `libraries default` persists.** Registry entries may
  now be metadata-bearing tables (`[libraries.<name>]` with `data_dir`,
  `kind`, `description`, `index_profile`, `created_at`, `uuid`)
  alongside the legacy bare-path form, which stays permanently
  readable and is treated as `{ data_dir = "<path>", kind = "prod" }`.
  Any write rewrites the file into the table form atomically
  (same-directory temp file plus rename) and prints
  `info: registry upgraded to entry-table format` on stderr the first
  time it upgrades a legacy file. `bookrack libraries default <name>`
  now resolves locally and writes the on-disk `default` pointer
  directly, so it needs no running daemon and the choice survives a
  restart; naming a library the registry does not define exits 2. The
  `library.set_default` RPC remains but is documented as affecting only
  the running daemon session. `libraries list` gains a `kind` column
  (and `kind` field under `--json`).

- **corpus, catalog, ops, cli: every single-store search invocation is
  recorded against the corpus state that served it.** A new
  `Corpus::compose_corpus_fingerprint` hashes the five corpus stamps
  (embed model, vector dimension, chunk version, normalize version,
  and the ANN kind from `vectors_meta.json`, `brute-force` when no
  meta file exists) into a 16-hex prefix. M[15] adds the sidecar pair:
  `retrieval_calls`, one row per `library.search` /
  `library.search_in_book` / `library.search_paper` /
  `library.search_in_paper` call carrying that fingerprint, the
  requested depth, and the query, and `retrieval_call_hits`, one row
  per returned passage keyed `(call_id, ord)` with its
  `norm_chunk_sha256` and distance. The recorder writes the log row
  and the sidecar in one transaction
  (`Catalog::record_tool_call_with_retrieval`) and stamps the
  fingerprint into `mcp_tool_calls.extras`; the unified two-store
  search records no sidecar because one row cannot carry two
  fingerprints. `Catalog::prune_retrieval_calls_with_stale_fingerprint`
  / `prune_retrieval_calls_older_than` trim the tables (no CLI entry
  yet); `bookrack retrieval list [--last N] [--corpus-fingerprint HEX]`
  and `bookrack retrieval show <call-id>` render the recorded calls
  and their hits. Catalog schema advances to `user_version` 16.

- **audit-profile, catalog, glean, distill, cli: audit rows pin the
  profile identity that judged them.** A new fingerprint module in
  `audit-profile` hashes a canonical, key-order-independent projection
  of a TOML source (`stable_fingerprint`, with a multi-source variant)
  or of any serialized effective profile (`profile_fingerprint`, which
  covers named presets built in code and ignores the profile's display
  name), and renders a `profile_toggle_summary` JSON of every boolean
  toggle. The glean paper-audit substep stamps
  `node_paper_audit.profile_fingerprint` / `profile_toggle_summary`
  from the effective `PaperAuditProfile`; `distill build` upgrades
  `book_distill_audit.profile_ref` from an always-empty placeholder to
  the stable fingerprint of the three embedded catalog TOMLs and fills
  the new `profile_toggle_summary` column with the quality-flag
  severity vocabulary. M[14] adds the three nullable columns; rows
  written before the migration read back as NULL («''» on
  `profile_ref`) and group into a legacy bucket. `bookrack papers
  show` prints an `audit:` line plus `profile: <name> @ <fingerprint>`;
  `bookrack runs show` gains a `profiles:` section bucketing the run's
  audit rows by fingerprint, so a mixed-profile run is visible at a
  glance. Catalog schema advances to `user_version` 15.

- **runtime, cli, mcp: OCR-needed ingests get their own queue terminal
  state `needs_ocr`, no longer counted as failures.** A book ingest whose
  source has no usable text layer now ends in a distinct non-failure
  terminal: the worker registers the `needs_ocr` anchor «see the OCR
  worklist change» and records the job as `needs_ocr` with the anchor id
  on `merged_into`, instead of routing it through the failure path. The
  runner recognizes the typed `NeedsOcr` outcome before it is erased into
  an error message. `queue.list`'s `summary`, the human `queue list`
  footer, the `bookrack ingest` batch summary («N need OCR»), and MCP
  `session.queue_status` all gain a `needs_ocr` count, and a batch of
  scan sources no longer reports overall failure or returns exit 5.
  `QUEUE_SCHEMA_VERSION` advances 5 → 6 «old documents load unchanged;
  they simply never carry the new value». MCP `session.queue_status`
  `recent[].state` now emits the stable snake_case wire token
  («`needs_ocr`», «`skipped_duplicate`») rather than a `Debug`-derived
  one.

- **ingest, catalog, cli: OCR-needed sources become a durable, listable
  worklist.** When the extract stage rejects a source as image-only,
  ingest now registers it as a `needs_ocr` intake anchor — recording
  its bytes in the opaque store, a best-effort PDFium page count, and
  the rejection reason — instead of dropping the job with only an audit
  row. A new read surface, control-plane `library.list_ocr_pending` and
  CLI `bookrack intake list-ocr-pending` (with `--json` emitting a
  tool-agnostic manifest of `intake_id` / `source_path` / `sha256` /
  `pages` / `reason`), lists every scan source still awaiting OCR: a
  `needs_ocr` anchor with no successfully-processed OCR product derived
  from it. The operator runs any OCR engine over the manifest and
  re-enters the product through the existing `intake ocr`; bookrack
  stays engine-agnostic. To make the worklist exact, catalog gains a
  nullable `intake.derived_from_sha256` edge (schema v13 → v14, additive
  column plus a `(derived_from_sha256, status)` index), written
  write-once on the OCR product intake and refused rather than
  overwritten when it would re-point to a different source.
  `bookrack doctor --backfill-ocr-derivation` recovers the edge on OCR
  intakes that predate the column by reading each envelope's provenance,
  so an upgraded library does not list already-processed sources; it is
  an offline repair, refused while a daemon is serving the library, and
  its `--dry-run` opens the catalog read-only so a plan never migrates
  or writes.

- **runtime, cli: `queue.list` returns a top-level `summary` of state
  counts.** Alongside `schema_version`, `paused`, and `jobs`, the
  response now carries `summary` with one count per job state
  (`pending`, `running`, `done`, `skipped_duplicate`, `failed`,
  `cancelled`) plus `total`, computed across the whole queue
  independent of the `limit` applied to `jobs`, so a client no longer
  regroups the job array to size the queue. `bookrack queue list`
  prints the same counts as a one-line footer in human mode,
  suppressing zero states.

- **cli, runtime: `--audit-profile` reaches every audit-aware command.**
  `ingest.submit`, `intake.ocr`, `dryrun`, `metadata.reaudit`, and
  `metadata.advance` accept an optional `audit_profile` parameter that
  resolves through the same built-in set as the existing
  `papers.metadata.reaudit` field (`default` / `trust-source` /
  `strict`). Async ingest jobs persist the override on the queue row
  (`QueueJob.audit_profile`, queue schema stays at v4 — old documents
  load with the field unset), and the worker reloads the named
  profile per-job before dispatch instead of reusing the daemon's
  startup template. The CLI threads its global `--audit-profile`
  through `bookrack ingest`, `bookrack intake ocr`, `bookrack dryrun`,
  `bookrack metadata reaudit / advance`, and `bookrack papers metadata
  reaudit`; passing the flag on any other subcommand aborts before any
  RPC is sent so the value cannot silently drop.

- **catalog, cli, runtime, glean: every top-level pipeline command
  registers a run in a `pipeline_runs` registry, and new `bookrack
  runs list` / `runs show` subcommands aggregate a run's audit rows.**
  M[11] introduces the `pipeline_runs` table — one row per command
  invocation with a `<command>-<ISO8601>-<sha8>` id, start / finish
  timestamps, and a terminal status — plus a `pipeline_run_summary`
  rollup materialized when the run closes; M[12] adds a nullable,
  indexed `pipeline_run_id` column to `book_distill_audit` and
  `node_paper_audit`, so one id groups everything a run wrote (rows
  from before the migration read back as NULL and stay out of every
  single-run rollup). `distill build` opens a run, threads the id
  through its audit writer, and refreshes the rollup on exit;
  `ingest`, `dryrun`, and `papers dryrun` register runs without a
  summary since they write no audit rows; `GleanParams` gains a
  `pipeline_run_id` field that the paper-audit substep threads onto
  its rows. `bookrack runs list` prints recent runs with the rollup's
  book / paper counts (`--last` caps the result, `--command` filters
  to one command name); `bookrack runs show <run-id>` renders the
  run's header plus verdict / flag / coverage histograms. Catalog
  schema advances to `user_version` 13 across the two migrations.

- **audit: glean's `PaperReport` lands as SQL-dimension rows in
  `node_paper_audit`.** Each paper-side audit substep writes one row
  per `(intake_id, scope='paper')` with verdict, confidence, the
  profile name, the driving CSL-type, nine `grade_<field>` tokens
  (`missing` / `weak` / `medium` / `strong`), and one `flag_<token>`
  boolean per `PaperFlag` enum variant. The `notes` JSON on
  `node_reviews` and the `audit_verdict / confidence` rollup on
  `node_publication_attrs` are unchanged — the new side table is the
  write-side projection, so per-flag frequency, per-field grade
  distribution, and profile × verdict crosses become one-`GROUP BY`
  queries. Catalog schema advances to `user_version` 11.
- **distill: every `distill build` records its run into `catalog.db`.**
  Each build appends one row to `book_distill_audit` (the seven
  `Coverage` scalars, the retention gate verdict and threshold, the
  parser version stamp, and a placeholder `profile_ref` reserved for
  a later fingerprint) plus one row per pipeline stage in
  `book_distill_stage_report` keyed by `(run_id, ord)`. Fail runs
  land their audit row before the build bails, so the trip wire is
  observable after the fact; `--no-retention-check` records
  `gate_status='off'` with a NULL threshold. The new
  `distill build --no-audit-write` flag skips the write entirely for
  CI checks and parameter sweeps. Catalog schema advances to
  `user_version` 10.

- **distill: `bookrack distill lint` validates a `book.toml` fast,
  without a full build.** `distill build --dry-run` was the only way to
  ask "does this configuration load and roughly work?", and it grinds
  the whole source first. `lint` splits the question: it parses each
  `book.toml` and runs the catalog-driven and `load_pipeline` checks
  upfront, then feeds the source truncated to `--sample-lines` (300 by
  default; `0` disables the sample) through the pipeline so the
  per-stage retention table prints within seconds even on a
  multi-megabyte OCR product. It continues across books on failure,
  prints one `slug: lint OK|FAIL` line each, and exits non-zero when any
  book fails.

- **distill (preview): the reference pipeline handles marker-less
  sources and one-line bilingual dictionary rows, and scores coverage
  honestly.** Four refinements to the preview surface: a source with no
  `<!-- page … -->` markers now collapses to a single synthetic page
  instead of stranding plain TXT / EPUB text dumps; the latin-headword
  rule admits a row that packs the headword, a CJK gloss, and a
  bracketed tag onto one line; `extract_year_span` /
  `extract_gender_tag` / `extract_quotes` take a `search_in` target so
  they can scan the headword or both fields (catalog default stays
  `body`); and each `Stage::run` records a `StageReport` of
  input/output cardinality, so a stage that silently drops most of its
  candidates is caught rather than scoring `coverage_pct` at 100 % while
  an early stage filtered 95 % of the rows.

- **query, mcp: `library.show_book` surfaces the source path and
  identity.** The per-book detail now carries `source_path`,
  `source_filename`, `source_sha256`, and `intake_at` alongside the
  bibliographic view; `source_path` is the path recorded at intake time
  verbatim, so it may be relative or no longer exist on disk. All four
  project from the `Intake` row `show_book` already loads, so the read
  issues no extra queries.

- **cli: `bookrack ingest` and `bookrack intake ocr` forward the queue
  priority and ingest flags.** `ingest` gains `--priority`; `intake ocr`
  gains `--priority`, `--force`, and `--hold-for-metadata`. The CLI
  forwards each onto the matching `ingest.submit` / `intake.ocr` RPC
  field, aligning the book and OCR surface with the papers ingest
  grammar that already carried them.

- **audit-profile, ingest: an obviously-garbage extracted title is
  dropped before the filename fallback.** `AuditData` gains two
  operator-curated lists — `garbage_substrings` and `garbage_regexes` —
  shipped empty and merged from the `audit_data.toml` overlay like the
  publisher whitelist. When the extracted title matches any of
  `placeholder_titles`, `garbage_substrings`, or `garbage_regexes`, the
  ingest base-attrs stage drops it before `merge_from_filename` runs, so
  the filename parser can fill the slot; the rule kind is stamped on the
  action trail as `drop_garbage_title:{placeholder,substring,regex}`.
  Unparseable regexes are skipped with a warning.

### Changed

- **cli: `bookrack ingest`, `bookrack papers ingest`, and `bookrack
  intake ocr` exit `5` when an awaited job batch had failures.**
  All three commands previously returned `0` regardless of per-job
  outcome: the operator-facing summary named `Failed` and `Cancelled`
  jobs on stdout, but `bookrack ingest /dir --recursive && echo ok`
  still proceeded to `echo ok`. The CLI now surfaces a typed
  `IngestPartialFailure` whenever `await_jobs` produces any non-`Done`
  terminal state and maps it to exit code `5` (`async job batch had
  failures` in the control-plane exit-code table). `--no-wait` still
  returns `0` because the batch is not awaited.

- **catalog browse: paginated lists assemble each page in a constant
  number of catalog queries, and the `truncated` flag drops a stale
  signal.** The `find_books` / `find_papers` / `list_metadata` reads
  ran one `find_intakes` plus one `count_find_intakes` and then issued
  two or three per-row catalog queries inside the page loop, so a page
  of N rows cost `2N+2` to `3N+2` round trips. Each call now opens
  one snapshot through a new `find_intakes_page` (page rows and total
  observed under the same SQLite transaction so a concurrent insert
  cannot desync them) and assembles the page through the new batched
  `effective_publication_attrs_for_intakes` /
  `contributors_for_addresses` / `publication_attrs_for_intakes` /
  `reviews_for_addresses` accessors. The `truncated` flag also stops
  reporting "the limit clamp engaged" on its own: it is now `true` iff
  `offset + returned < total`, which clears the misreport where a
  caller's over-large limit was clamped but the result still covered
  every matching row.

- **destructive RPC contract: every irreversible write requires
  `yes = true`, including `vectors.drop`, `papers.vectors_drop`,
  and the execute leg of `remove` / `papers.remove`.** Previously
  the matrix was uneven: `vectors.drop` / `papers.vectors_drop`
  took no params at all and ran on receipt, and `remove` /
  `papers.remove` parsed a `yes` field on execute but never
  consulted it, so a programmatic caller could commit either RPC
  with `yes` absent or `yes = false`. All four now go through
  `require_yes` and reject the call with `-32012 confirmation
  required` unless `yes = true`. `dry_run` and `resume` remain
  exempt where the method documents them; the `remove` execute leg
  (identified by the presence of `plan_id`) is not exempt. The
  CLI changes below already send `yes = true` end-to-end, so the
  default CLI flows are unchanged; programmatic clients that
  bypassed the CLI must now surface a local confirmation and
  resend with the flag set. The destructive matrix in
  `docs/control-plane.md` is updated to list every method covered.

### Fixed

- **runtime: a Reference job in the ingest queue no longer panics the
  worker.** The queue worker's runner hit an `unreachable!` on
  `ItemKind::Reference` — a submission-side bug, since the distill
  pipeline is not yet routed through the worker, but it panicked the
  blocking task and got misclassified as a book failure. It now returns
  a typed per-item error carrying the offending path, so the worker
  records the failure and continues with the remaining pending jobs.

- **runtime: a queue enqueue or cancel that fails to persist no longer
  leaves the mutation live in memory.** The `ingest.submit`,
  `glean.submit`, `intake.ocr`, and `ingest.cancel` handlers mutated the
  in-memory queue and then persisted, so a `save_atomic` failure returned
  an error to the caller while the added job stayed in the worker's queue
  (or the cancellation was kept in memory but lost from disk). The four
  handlers now route through a shared helper that snapshots the jobs list,
  applies the mutation, and restores it if the persist fails, matching the
  rollback the `queue.clear` and `queue.pause` paths already had.

- **embed: a timeout while reading the response body is retried, not
  reported as a malformed response.** `reqwest`'s request timeout spans
  the body read, so a daemon that returns 2xx headers and then stalls
  surfaced from `response.json()` as `MalformedResponse` — a
  non-transient error that failed the ingest with no retry and mislabeled
  a reachable-but-slow daemon as speaking the wrong protocol. Both the
  embed client and the `/api/tags` probe now inspect the error: a timeout
  or connection failure becomes a transient `Unreachable` (client) or a
  `reachable: false` report (probe), while a genuine decode of a fully
  received body stays a malformed response.

- **metadata: a blank watermark token no longer flags every publisher.**
  The audit-data overlay merged operator token lists verbatim, so a
  stray empty or whitespace-only entry in any watermark list made
  `classify_watermark` match every value through `contains("")`,
  silently grading the whole corpus as watermarked. The overlay loader
  now drops empty and whitespace-only entries from every token list, and
  `classify_watermark` guards each substring check against an empty
  token.

- **extract: a bare number in the body flow is no longer dropped as a
  page number.** The PDF block assembler treated every short all-digit
  paragraph as a page number and discarded it, so a year or list value
  that coordinate reconstruction isolated as its own line — «1984»,
  «42» — vanished from the text. `is_page_number` now also requires the
  digit run to sit in the top or bottom margin band (vertical center
  within 15 % of a page edge, the page height threaded through
  `PageParagraphs`), where page numbers live; a digit run in the body
  is kept.

- **extract: loose text between the block children of an HTML container
  is no longer dropped.** The XHTML block walk descended into any
  container with a block-level descendant but skipped every non-element
  child, so bare prose sitting directly between block children — an
  untagged sentence before a `<p>`, trailing text after it — never
  reached a block. The walk now accumulates such text runs and emits
  each as its own block in document order, taking the surrounding
  footnote / caption context for its kind; a whitespace-only run
  (inter-tag indentation) still collapses to nothing.

- **extract: the OCR-markdown parser tolerates CRLF frontmatter and no
  longer splits on a marker quoted in body prose.** `strip_frontmatter`
  matched only the LF-fenced `---` block, so a CRLF-lineended polyocr
  product had its whole frontmatter fall through as body and failed the
  scan with `content before the first page marker`; it now recognises
  both line endings. `scan_pages` located every `<!-- page … -->` with
  an unanchored substring search, so the marker string quoted inside a
  page's text was mistaken for a page break; marker detection is now
  line-anchored (start of text, or right after a newline), leaving a
  quoted literal in the body.

- **glean: paper-audit report JSON escapes U+2028 and U+2029.** The
  hand-rolled `json_str` serializer in `crates/glean/src/audit/report.rs`
  escaped quotes, backslashes, and control characters below `0x20` but
  emitted the Unicode line and paragraph separators verbatim. Both are
  legal JSON yet terminate JavaScript string literals, so a hint or
  token carrying one produced audit JSON that a JavaScript consumer
  could not parse. They now serialize as `\u2028` / `\u2029`.

- **ops, cli: queue-driven gleans now record a pipeline run.** The
  registry-mediated glean path — the one every `glean.submit` queue
  job takes — passed a `GleanParams` whose `pipeline_run_id` was
  always `None`, so every production `node_paper_audit` row landed
  with a NULL run id and `bookrack runs show` could never aggregate
  the paper side. `Ops::glean_paper` now opens a `glean` row in the
  paper catalog's `pipeline_runs` registry, threads the id onto the
  audit row, and on exit closes the run and refreshes its rollup via
  `compute_run_summary` (best-effort: lifecycle failures log and
  never block the glean). Because paper-side runs live in
  `papers_catalog.db` next to the audit rows they group, `bookrack
  runs list` / `runs show` now read both catalogs and merge,
  newest-first; a `runs` invocation never creates the papers
  database as a side effect.
- **dbkit, catalog, corpus, refs: SQLite stores open in WAL with a
  5 s busy timeout.** Every production handle now routes through three
  new `bookrack_dbkit` helpers — `open_production`,
  `open_production_query_only`, `open_production_strict_read_only`
  — so the per-connection PRAGMAs are applied in one place. A
  reader scanning the catalog during an ingest commit no longer
  fails with `control-plane rpc error -32603: catalog error`; reads
  see a committed snapshot through the EXCLUSIVE-window upgrades a
  writer briefly takes. The catalog and dbkit suites both gain a
  `BEGIN EXCLUSIVE` regression test that fails closed if the WAL or
  busy-timeout PRAGMAs are ever dropped.
- **cli: destructive confirmation gates are now symmetric across
  every write verb.** `bookrack vectors drop` and `bookrack papers
  vectors drop` previously dispatched the RPC with no prompt at
  all; `bookrack papers vectors reset` forwarded the user's `--yes`
  flag straight to the daemon, so calling it without `--yes` came
  back as a raw `-32012` instead of a `Type RESET to continue`
  prompt. A new `run_destructive` helper centralises the non-pinned
  destructive flow: it merges `yes: true` into the outgoing params,
  prompts via `confirm_destructive` when neither `--yes` nor a
  daemon-exempt `--resume` is set, and bails with a directed
  message on a non-TTY caller instead of hanging on `read_line`.
  Both `vectors drop` variants gain a `--yes` flag and a Soft
  prompt; `papers vectors reset` adopts the same Hard `RESET`
  prompt the book-side reset uses; the existing `vectors reset`
  flow moves onto the shared helper so the two paths cannot drift
  apart again. A `destructive_confirmation_decision(user_yes,
  confirmation_exempt)` predicate is exposed for unit-level
  coverage of the four-cell matrix without touching stdin.

- **cli: `--data-dir` / `--library` are now enforced on
  daemon-routed commands instead of silently ignored.** The global
  flags previously printed a one-line warning when they disagreed
  with the library a running daemon was serving and then let the
  command run against the daemon's library anyway, so a caller who
  thought they had switched libraries silently mutated the other
  one. The pre-flight now returns a typed
  `BookrackCliError::LibraryMismatch` (exit code 2) before any
  daemon dispatch, naming both sides and pointing at `bookrack
  quit` as the canonical way to switch sessions. Local-resolving
  commands (`run`, `init`, `doctor`, `audit-profile`, `distill`,
  `runs`) bypass the check — for them the flag is a real switch
  into a different data root. The flag help text is updated to
  describe the dual semantic, and the stale `bookrack exec
  daemon.shutdown` hint that the warning carried is replaced by
  the canonical `bookrack quit` reference.

- **distill: a broken regex pattern fails the book.toml load
  instead of slipping through as silent no-matches.** The runtime
  `match_pattern` used `Regex::new(...).ok()?`, so a syntactically
  bad `[pattern.regex]` in book.toml turned into a stage that
  matched nothing and the operator never saw a diagnostic. The
  dispatcher now compiles the regex eagerly while decoding the
  `pattern` table and surfaces the failure as a new
  `ParseError::InvalidPattern { pattern, reason }`; `match_pattern`
  switches to `.expect` since the loader vouches for compile
  success.

- **embed: retry backoff is panic-free across the full attempt
  range.** `embed_batch` computed the per-attempt sleep as
  `backoff_base * 2u32.pow(attempt)`. `2u32.pow` panics on
  `attempt >= 32`, and `Duration::Mul<u32>` panics even earlier
  when `backoff_base` is non-trivial; a worker that accumulated
  enough transient failures could be killed by overflow on the
  retry path itself. The factor is now `saturating_pow` and the
  multiplication is `Duration::saturating_mul`, with the existing
  `.min(MAX_BACKOFF)` clamp keeping the cadence bounded.

- **control-client: `subscribe` now serializes concurrent callers.**
  The previous check-then-swap on an `AtomicBool` let a second
  subscriber slip past while the first was still issuing the
  `events.subscribe` RPC; if the first attempt then errored, the
  second already held a `broadcast::Receiver` against a server that
  had never been told to broadcast. The flag is now a
  `tokio::sync::Mutex<bool>` held across the RPC, so the second
  caller waits on the outcome and either reuses the established
  subscription or retries the handshake.

- **distill: an unparseable page marker now errors instead of
  collapsing to page 0.** `SplitPages` used `parse::<u32>().unwrap_or(0)`
  on the page and sheet captures, so a digit run that overflowed `u32`
  silently became page or sheet `0` — and every subsequent body line
  was attributed to that phantom page. The parser now returns
  `ParseError::InvalidPageMarker { marker, byte_offset }` so the
  operator can locate the bad line in the source.

- **vectors: a failed `drop_index` no longer poisons the sidecar.**
  Both `drop_ann_index` and the pre-rebuild drop in `build_ann_index`
  used to log every `Table::drop_index` failure at `debug` and
  continue on to rewrite `vectors_meta.json`, so a real I/O,
  permission, or dataset failure would leave the sidecar advertising
  `brute-force` or a fresh `built_at` while the on-disk index was
  still partially there. The drop now routes through a single helper
  that tolerates only the "index does not exist" shape (both
  lancedb's direct variant and the wrapped lance-core form lancedb
  0.30 returns) and bubbles every other error, so the sidecar update
  never lands without a successful drop.

- **control-client: per-RPC timeout protects the CLI against a hung
  daemon.** Every `ControlClient::call_raw` and `await_jobs` used to
  wait forever, so a daemon that wedged after accepting a request
  left the operator with only Ctrl-C as a way out. The client now
  carries an optional default timeout, set by `connect_with_default
  _timeout` (CLI default: 60s); on elapse it reclaims the pending
  slot and returns the new `ControlError::Timeout`. `await_jobs`
  gains a matching stall timeout that resets on every event, so a
  daemon that stops emitting progress fails the wait instead of
  hanging it.

- **cli: `distill verify` no longer fabricates an empty `reference.db`
  on a typo.** Passing a path that did not exist (or pointed at a
  directory) handed control through to `Refs::open`, which silently
  created an empty SQLite file at the bad location; the diff loop
  then compared every freshly drafted entry against an empty
  `reference_entries` table and the report tagged the entire book
  as `added`. The verify path now guards the location up front, in
  the same shape as `list`, and surfaces `not found` / `expected a
  file` errors with the original path embedded.

- **runtime: wizard writes `config.toml` through the canonical TOML
  serializer.** `wizard::runner::write_root_config` previously
  interpolated `ollama_url` and `embed_model` into a hand-rolled
  `format!` body. A `"` / newline / backslash / U+2028 inside either
  value escaped the basic string and the next daemon start failed
  with `RootConfigMalformed`, leaving the user with a wizard that
  reported success and a daemon that refused to boot. The wizard now
  goes through `bookrack_config::render_root_config_toml`, which
  derives `Serialize` on `RootConfig` and serializes via the `toml`
  crate so every escape is handled by the same writer that
  `load_root_config` already parses.

- **runtime: paper-side `contributor_add` no longer collides on a
  reused ordinal.** `papers.metadata.contributor_add` computed the
  ordinal for a new curator-added contributor as `existing.len()`,
  which becomes wrong as soon as any earlier row has been removed: a
  series `add(0) → add(1) → add(2) → remove(0) → add` would try to
  insert `ordinal = 2` even though that ordinal still exists on the
  surviving row, and SQLite refused the insert on the
  `(intake_id, scope, role, ordinal, origin)` UNIQUE key. The handler
  now picks `max(existing.ordinal where role = req.role) + 1`,
  matching the book-side writer surface.

- **refs: physical index names no longer collide across `.` / `_`.**
  `crates/refs/src/indexes.rs` previously built the per-book generated
  column and partial index names by flattening `.` to `_`, so an
  `IndexSpec` with `field = "a.b"` produced the same physical name as
  `field = "a_b"`, and `slug = "a"` + `field = "b_c"` collided with
  `slug = "a_b"` + `field = "c"`; the second declaration was masked by
  the `duplicate column name` no-op branch and silently never built.
  The encoding now passes each slug and field through an injective
  char-level map (`_` to `_u`, `.` to `_d`) joined with `__`, and a
  spec list that declares the same `field` twice is rejected with a
  new `RefsError::DuplicateIndex` instead of being silently coalesced.

## [0.7.0] - 2026-06-26

### Added

- **Reference-book pipeline (preview).** A new `bookrack-distill`
  stage runner and `bookrack-refs` read store land the third
  bookrack item kind alongside books and papers: a `Reference`
  variant on `core::ItemKind`, a `reference.db` per library with the
  baseline schema (`reference_books`, `reference_entries`,
  `reference_entry_overlays`, a `reference_entries_resolved` view
  that merges payloads through `json_patch`, and an FTS5 trigram
  sidecar), the staged transform `Source → Pages → Blocks → Raws →
  Splits → Drafts` built from segment / splitter / extractor /
  finalize stages, and the three controlled vocabularies (property,
  quality-flag, stage catalogs) with a cross-catalog validator. The
  surface lands as three `bookrack distill {build,verify,list}` CLI
  subcommands and two MCP tools `reference.lookup` and
  `reference.overlay_set`.

  **This is a preview.** The feature is not finished:

  - **OCR Markdown is the only supported input.** The distill
    pipeline reads the polyocr Markdown product of one reference
    book; born-digital sources are not yet wired in.
  - **Operators must author a `book.toml` per book.** The pipeline
    is config-driven: anchor rules, stage chain, property writes,
    and lookup indexes are all declared in a per-book TOML file.
    There is no auto-detection. The expected schema is documented
    by the controlled vocabularies shipped under
    `crates/distill/data/`; mis-shaped configs surface as
    `ParseError::CatalogViolation` at load time.
  - **No queue integration.** A `Reference` job submitted to the
    queue worker today panics the spawn-blocking task with
    `unreachable!`; the CLI runs distill locally in-process
    instead.

  Treat the surface as unstable until a follow-up release lifts the
  preview marker.

- CLI shared render layer behind three new top-level flags:
  `--json` switches every reading subcommand from the default
  human renderer (tables, key-value cards, one-line summaries) to
  the daemon's structured payload; `--quiet` suppresses progress
  spinners and confirmation chrome for non-interactive use; and
  `--no-color` disables ANSI styling even when stdout is a tty. The
  flags resolve once into a process-wide `RenderCtx` so individual
  subcommands stay free of mode plumbing. Reading subcommands that
  previously dumped JSON only now branch on the context; writing
  subcommands respect `--quiet` on their progress and confirmation
  surfaces.

- The session lock records the data-root path the daemon is
  serving as a new `library_root=<abs path>` line. The line is
  append-only (Phase 1's "unknown keys ignored" rule still
  applies), so an older client reads the file unchanged. The CLI
  warns on stderr when the shell's intended library selection
  (`--data-dir` / `--library` / `BOOKRACK_DATA_DIR`) disagrees with
  the running daemon's recorded root, so an operator does not
  silently send writes against the wrong library.

- CLI subcommand help is filled out across the surface: every
  `bookrack <subcommand>` carries a one-line summary and a long
  help body, and the global flags (`--data-dir`, `--library`,
  `--audit-profile`) move under a shared **Common Options** group
  so they no longer scroll past the subcommand's own arguments.
  Argument-level help is filled in on `ingest`, `remove`,
  `vectors`, and the `papers` action arms.

- `intake.ocr` control-plane method and the matching `bookrack intake
  ocr <ocr_md> --from-pdf <pdf>` top-level CLI subcommand. The handler
  enqueues a single OCR-intake job onto the persistent ingest queue;
  the worker dispatches it as a book ingest whose source is the OCR
  markdown product paired with the scan PDF anchor, by way of a new
  `LibraryHandle::ingest_ocr` runner.
- `bookrack queue` top-level CLI subcommand covering the existing
  control-plane methods that previously had no one-shot entry point:
  `queue list` (→ `queue.list`), `queue pause` / `queue resume` /
  `queue clear` (→ the matching `queue.*` RPC), and `queue cancel
  <job-id-prefix>` (→ `ingest.cancel`). The shared `QueueAction`
  grammar gains `List` and `Cancel` variants.
- `bookrack libraries info [--name <NAME>]` and `bookrack libraries
  default <NAME>` round out the `libraries` subcommand: `info` prints
  the per-library status card the daemon serves via `library.info`,
  `default` moves the registry's default-library pointer through
  `library.set_default`. Both RPCs were already on the control plane;
  this lifts them out of the `bookrack exec library.*` catch-all into
  first-class top-level commands.
- `bookrack logs` is now a top-level subcommand for the daemon's
  log stream. `--tail N` snapshots the most recent N events via
  the `logs.tail` RPC and exits; `--follow` (the default with no
  other flag) subscribes to the broadcast and streams new events
  as they arrive; both together emit the snapshot first and then
  switch to the live stream. `--level TRACE|DEBUG|INFO|WARN|ERROR`
  (case-insensitive) drops every event below the given severity.
  Human mode renders each event as `HH:MM:SS LEVEL target | message`;
  the top-level `--json` flag emits newline-delimited `LogEvent`
  records so `jq -c` pipelines stay clean. The existing
  `bookrack exec logs follow|tail [<n>]` keeps working as an
  unsurfaced compatibility alias.

### Removed

- `bookrack repl` standalone control-socket REPL client and the
  in-process reedline REPL hosted by `bookrack run` (including its
  `--legacy-repl` transition flag). Operators reach the daemon
  through one-shot subcommands, `bookrack exec <method> '<json>'`
  for ad-hoc control-plane RPCs, the desktop tray, or MCP. The
  `cmd::repl_client` module, the `tests/repl_e2e.rs` integration
  test, the `reedline` and `shlex` workspace dependencies, and the
  `ReplCli` / `ReplCommand` wrapper types from the former
  `bookrack-repl-grammar` are deleted; the surviving crate is
  renamed to `bookrack-cli-grammar` and keeps its leaf
  `clap::Subcommand` types (`IngestArgs`, `WriteMetadataAction`,
  `WriteVectorsAction`, `CorpusAction`, `StampsAction`,
  `QueueAction`, `RemoveArgs`, `DryrunArgs`, `IntakeAction`,
  `Papers*`) for the top-level CLI to consume.

### Changed (breaking)

- `corpus.rebuild`, `vectors.reembed`, `remove`, and their
  `papers.*` peers now require `plan_id` on the execute leg. The
  transitional unpinned fallback that ran the legacy path with a
  deprecation warning is removed; a missing `plan_id` returns
  `-32602 INVALID_PARAMS` pointing at the dry-run leg. All
  in-tree clients (one-shot CLI subcommands, the tray) already
  drive the two-step pinned protocol.

### Changed

- Every predictable CLI failure now flows through a typed
  `bookrack_cli::error::BookrackCliError` enum and the same
  `color-eyre` reporter, ending the old split between
  `eprintln!`+`std::process::exit(2)` for daemon-not-running, an
  ad-hoc lock-conflict path in `bookrack run`, and `doctor`'s
  hand-rolled `std::process::exit(1)`. Variants
  (`DaemonNotRunning`, `DaemonUnreachable`, `StaleSessionLock`,
  `SessionLockUnreadable`, `DoctorUnhealthy`) each carry their
  own exit code and one-line message; unexpected errors still
  fall through to the full `color-eyre` cause chain so internal
  bugs stay debuggable. `helpers::connect_or_exit` is renamed to
  `helpers::connect` and returns `Result<Arc<ControlClient>>`;
  every call site uses `?` for propagation. The
  `oneshot_subcommands_consistent_no_daemon` integration test
  continues to expect exit 2 and a `bookrack daemon not running`
  hint on stderr.
- Destructive-action confirmation runs through a single
  `bookrack_cli::render::confirm::confirm_destructive` helper with
  two strengths: `Soft` accepts a case-insensitive `yes` / `y`
  (used by `corpus rebuild`, `remove`, `vectors reembed`, the
  `papers.*` peers, and `libraries fork`); `Hard { token }`
  requires the operator to retype the literal sentinel (used by
  `vectors reset` for the `RESET` token). Prompts move from stdout
  to stderr so a piped stdout stays clean, and `libraries fork`
  now prints `Forked library to '<name>' at <path> (<mode>).` on
  success instead of dumping the daemon's JSON response. The
  legacy `crate::util::confirm` / `confirm_token` /
  `confirm_vectors_reset` are removed.
- `bookrack queue list`, `bookrack libraries list`, `bookrack libraries
  info`, `bookrack papers list`, `bookrack papers find`, and
  `bookrack papers show` render a human table or key-value card by
  default instead of the daemon's raw JSON. The top-level `--json`
  flag restores the legacy pretty-printed payload for scripts.
  `queue list` shows an 8-character UUID prefix in the `id` column;
  `queue list --long` prints the full UUIDv7 for copy-paste.
  `papers list` / `papers find` collapse to columns `id`, `title`,
  `author`, `year`, `container` with `…` truncation, and append a
  `(showing N of TOTAL; ...)` hint when the result set is truncated.
- `bookrack ingest <path>`, `bookrack papers ingest <path>`, and
  `bookrack intake ocr <ocr_md> --from-pdf <pdf>` wait for the
  enqueued job(s) to reach a terminal state by default and print a
  one-line human summary on stdout (`Ingested <basename> as <id8>
  in 12.4s (done)`, `OCR-ingested <basename> ...`) instead of
  exiting at queue-ack with a JSON job-id list. The historical
  immediate-return behaviour is available under `--no-wait`, and the
  top-level `--json` flag switches the wait-summary to a
  `JobOutcomeReport` payload for scripts. The CLI subscribes to the
  event stream before submitting the RPC so a fast worker cannot
  race past the wait loop's first `recv`.
- The persistent queue document schema bumps to `v4`: `QueueJob` grows
  an `intake_ocr` sidecar that carries the `from_pdf`, `expected_pages`,
  and `allow_partial` fields the OCR ingest path needs. The field is
  optional and defaults to absent, so a `v3` document loads unchanged
  and reads as a plain book ingest. The upgrade is one-way — an older
  daemon will not understand a `v4` document.
- The workspace migrates its flexible error-reporting type from
  `anyhow` to `eyre`, paired with `color-eyre` at the CLI entry
  point. Every `anyhow::Result` becomes `eyre::Result` and every
  `anyhow!` / `bail!` is the `eyre` equivalent; the CLI binary
  installs `color-eyre`'s report renderer and panic hook so cause
  chains render with rustc-style coloured prefixes. The wire
  surfaces (JSON-RPC error codes, MCP error payloads) are
  unchanged.

### Fixed

- `crates/runtime`: destructive plan registry pins a fingerprint
  of the target set at dry-run time and re-checks it on execute,
  so catalog drift between the two legs aborts with a typed error
  instead of silently acting on a different set of intakes.
- `crates/runtime`: `queue.clear` rolls the in-memory queue back
  to its pre-clear state when the on-disk `save_atomic` fails,
  matching the ordering the worker loop and `pause` / `resume`
  paths already use.
- `crates/runtime`: `events.subscribe` subscribes to the broadcast
  channel before assembling the initial snapshot bundle, closing
  the window where a state change between snapshot and subscribe
  was never delivered.
- `crates/runtime`: `library.fork` canonicalizes the requested
  target path before its self-clone guard runs, so a target that
  resolves to the source library is caught regardless of how the
  operator spelled the path.
- `crates/runtime`: library forks use SQLite `VACUUM INTO` for the
  catalog / corpus snapshots so the clone is a consistent
  point-in-time copy even when the source database has open
  writers.
- `crates/runtime` (Windows): the control-plane accept loop keeps
  running after a named-pipe rebind failure instead of exiting,
  and the first `NamedPipeServer` is held through the
  `BoundListener` so a fast first connection cannot race the
  second pipe's bind.
- `crates/corpus`: the four `index_meta` stamps
  (`embed_model`, `vector_dim`, `chunk_version`, `normalize_version`)
  are written in one SQLite transaction, so an interrupted update
  no longer leaves the stamps mutually inconsistent.
- `crates/ingest`: the no-op fast path now considers `chunk_version`
  and `normalize_version` in addition to the embed model and
  `extractor_version`, so a bumped chunk or normalize constant no
  longer reads as "already up to date".
- `crates/ingest`: ANN-index rebuild is skipped when the
  post-embed-loop `OPTIMIZE` call fails, so a transient LanceDB
  failure cannot leave the chunks table with a stale index marked
  as fresh.
- `crates/extract`: ISBN, Roman-numeral, and PDF `/Info`
  `CreationDate` parsing tightened to reject the obvious
  false-positive shapes that surfaced from the first corpus sweep.
- `crates/extract` (TXT adapter): UTF-16 decode failures record
  `had_errors` on the `Provenance` block, so a partially decoded
  TXT source no longer reports clean extraction.
- `crates/audit-profile` and `crates/glean`: ratio overlays whose
  values fall outside the documented `0.0..=1.0` range are
  rejected at load time instead of silently clamping at use.
- `crates/glean`: a paper with no extracted author keeps its
  extraction-quality signals on the audit verdict rather than
  collapsing to a single `MissingAuthor` flag.
- `crates/mcp` (reference tools): a `reference.db` open failure on
  startup surfaces as a tool-side error instead of panicking the
  request handler.
- `crates/distill`: `book.toml` validation surfaces malformed
  regexes and negative bounds at load time, before the pipeline
  runs, instead of letting them degrade to silent "no match".
- `crates/cli/distill`: `book.toml` `[[indexes]]` rows whose
  `kind` does not match a known index variant are rejected at
  load time.
- `crates/cli`: the global `--audit-profile` flag is now plumbed
  into `papers.metadata.reaudit`, so the override actually reaches
  the paper-side audit (the book-side path was already correct).
- `crates/diagnose`: the book-basename scrubber is bounded to one
  path component, so it cannot accidentally rewrite an unrelated
  prefix of a longer path string in a log line.
- `crates/ops`: the data-root directory-size walk is best-effort
  across unreadable subdirectories instead of returning `None` for
  the whole library when one child is permission-denied.
- `crates/cli` (doctor): the redundant `bail!` on the daemon path
  is dropped and the error reporter quieted, so a failing
  `bookrack doctor` shows the underlying check failure once rather
  than wrapping it in a generic envelope.

## [0.6.1] - 2026-06-16

### Fixed

- `bookrack-runtime` raises its crate-level `recursion_limit` to
  `256` so the trait solver can prove `Send` on the
  `methods!`-generated dispatch future under `tokio::spawn`. The
  macro collapses 30+ control-plane handlers into one async match;
  combined with the layered `portable_atomic` shim pulled in
  transitively through `lance` on targets without native 128-bit
  atomics (Linux x86_64 without `cmpxchg16b`), the default limit of
  128 was just past the depth required to walk every handler's
  future and every wrapper type. Targets with native 128-bit atomics
  (macOS aarch64, macOS x86_64 with the feature) stayed under the
  default limit, which is why local builds passed while CI's Linux
  job failed with `E0275`. Zero runtime cost; the knob only widens
  the compile-time search budget.

## [0.6.0] - 2026-06-16

### Added

- `Provenance.fallbacks: Vec<FallbackEvent>` captures the silent
  fallback paths an adapter took during extraction — lossy decode,
  oversize-window truncation, malformed metadata strings parsed
  anyway. Each event names a namespaced kind from
  `bookrack_extract::fallback_kinds` and rides into the envelope; a
  paired `tracing::warn!(event = "extract.fallback", ...)` fires at
  the same time so the live log and the envelope record never drift.
  The seven known paths covered: TXT BOM-UTF8 lossy substitution
  (`txt:utf8_lossy_substitution`), TXT strict-UTF8 fall-through to
  GB18030 (`txt:gb18030`, detail = the `Utf8Error`), HTML lossy
  decode (`html:utf8_lossy`), HTML `<head>` window exceeding 256 KiB
  without a closing tag (`html:head_truncated_256k`), PDF
  `/Info CreationDate` missing the spec `D:` prefix
  (`pdf:info_creation_date_no_d_prefix`), EPUB nav entry with
  `depth() == 0` saturating (`epub:nav_depth_saturate`), and EPUB
  `as_isbn` accepting an identifier without the `urn:isbn:` prefix
  (`epub:isbn_substring_fallback`). The new field is
  `#[serde(default, skip_serializing_if = "Vec::is_empty")]` so an
  older envelope deserialises with an empty vector and an envelope
  written by this build remains readable by an older binary that
  ignores the field.

- The publisher audit names the specific sub-rule that produced its
  verdict. `PublisherVerdict` carries `WhitelistMatch`
  (`ExactLower` / `Normalized` / `AbbrevExpand`) on whitelist hits and
  `WatermarkKind` (`UrlSubstring` / `EmailSubstring` / `ContactToken`
  / `PromoToken` / `AsciiDistribution` / `CjkToken`) on watermark hits.
  Each rule has a namespaced identifier under
  `bookrack_metadata::publishers::rules` and rides into the audit
  report as `Flag::PublisherRuleHit { rule }` alongside the existing
  `PublisherWhitelisted` / `SourceWatermark` grade-driving flags. The
  new flag is observability-only — it does not strengthen or weaken
  the field grade on its own.

- `library.find_books` honours the `categories` filter end to end:
  `BookFilter` and `IntakeFilter` carry the list, the catalog's
  `find_intakes` SQL adds an EXISTS sub-query against
  `node_categories` keyed on the book scope, and the MCP / RPC
  layers drop the warning that the field was ignored. The match is
  "at least one tag in the list".

- `metadata.advance` control-plane method resumes CHUNK→EMBED for
  a book parked at the metadata gate by `--hold-for-metadata`. The
  REPL grammar's existing `Advance` action and the CLI's
  `metadata advance` subcommand now reach the control plane
  instead of bailing through the placeholder error. `metadata.approve`
  also triggers the resume implicitly when the book is parked,
  matching the operator expectation that "approve" unblocks the
  pipeline without a separate command.

- `ingest.submit` accepts `hold_for_metadata: true`, persisted onto
  the per-job `QueueJob` record and forwarded to the ingest
  pipeline's existing `IngestParams::hold_for_metadata` knob so the
  worker parks the book at STRUCTURE when the audit verdict is
  `needs_work`. `bookrack ingest --hold-for-metadata` and the REPL
  `ingest --hold-for-metadata` flag now reach this code path
  instead of being silently ignored.

- `ingest.submit` accepts `recursive: true`, which expands every
  directory in `paths` to its supported-format files via the
  existing `bookrack_runtime::queue::collect_supported_files`
  walker before enqueueing. `bookrack ingest --recursive` and the
  REPL `ingest --recursive` flag now reach this code path instead
  of bailing through the placeholder error.

- `library.set_default` control-plane method re-points the
  registry's default-library pointer at one of its registered
  libraries; the change is in-memory only and fires the existing
  `library.changed` event. The REPL `use <library>` built-in
  drives it instead of bailing through the phase-unavailable
  shim, parallel to the in-process REPL's `use` command.

- `logs.tail` control-plane method snapshots the most recent `n`
  events from the daemon's in-memory log ring buffer (default 100,
  capped at 1024). Peer of the existing `session.logs_tail` MCP
  tool; shares the same `bookrack_obs` ring buffer. The REPL
  `logs [n]` built-in now drives it instead of bailing through the
  `print_phase_unavailable` shim.

- Paper-side metadata audit lands as a peer of `bookrack-metadata`
  inside the `bookrack-glean` crate. `PaperAuditProfile`,
  `PaperAuditData`, `PaperFlag`, `PaperReport`, and `audit_paper`
  carry their own signal set (DOI / arXiv format checks, ISSN
  MOD-11 and ORCID MOD 11-2 checksums, CSL-type-driven required
  field matrix, abstract length floor, sentinel contributor
  detection, body-script vs declared-language mismatch); the
  shipped default and a `paper_audit_*.local.toml` overlay drive it
  the same way `bookrack-audit-profile` drives the books audit. The
  pipeline writes the verdict and confidence through
  `update_audit_rollup` and posts a `pending` row to `node_reviews`
  with `reviewed_by = bookrack-glean:<profile>`.

- `bookrack_glean::reaudit::reaudit_paper` re-runs the audit
  offline from the cached extraction envelope and refreshes only
  the rollup; `build_report` exposes the same computation without
  write-back.

- Paper-side metadata curation surface: nine `papers.metadata.*`
  control-plane methods (`reaudit`, `set`, `clear`, `void`, `ack`,
  `approve`, `reject`, `reopen`, `contributor_add`,
  `contributor_remove`) and the matching `bookrack papers
  metadata <action>` CLI / REPL commands. Override, void, and
  review-state writes route through the existing ItemKind-aware
  catalog APIs; an audit trail row lands in a follow-up.

- Queue document schema bumped to v3: `QueueJob` carries a new
  `hold_for_metadata` field. The field is `#[serde(default)]` so
  any v2 document on disk continues to load with the flag unset.

- Two-step pinned protocol for destructive control-plane RPCs
  (`corpus.rebuild`, `vectors.reembed`, `remove`, and the
  `papers.*` counterparts). The `dry_run` leg computes a target set
  and registers it under a freshly minted `plan_id` in a
  server-held, library-scoped, single-use, TTL-bounded registry;
  the `execute` leg presents the `plan_id` and acts on exactly the
  pinned intake set so catalog drift between the two legs cannot
  leak into the execute pass. `remove` and `papers.remove` now
  return their structured count breakdown over the wire instead of
  printing it to the daemon's stdout. Three new JSON-RPC error
  codes surface lookup failures: `-32013 plan not found`,
  `-32014 plan kind mismatch`, `-32015 plan library mismatch`.
  `bookrack_ingest` and `bookrack_glean` gain an optional
  `only_ids` parameter on `rebuild_from_intakes`, `plan_reembed`,
  and `reembed_all`; when set, the target set is exactly that list
  and every id must resolve to a catalog row in a rebuildable /
  embedded state, else the call aborts with the existing
  `UnknownIntake` / `IntakeNotEmbedded` / `IntakeNotRebuildable`
  errors. The CLI clients now chain dry-run plan and execute under
  the same `plan_id`; a transitional fallback for `execute`
  without `plan_id` preserves the legacy unpinned path behind a
  deprecation warning so older clients keep working.

### Fixed

- `DaemonRuntime::start` no longer leaves an orphan `control.sock`
  on disk when a post-bind bring-up step fails. A new
  `ControlSocketGuard` owns the freshly bound socket between
  `bind` and the final `Ok(Self)` and unlinks the filesystem entry
  on `Drop`; the guard is `disarm`ed once every fallible step has
  cleared, after which cleanup belongs to `run_until_shutdown` as
  before. Without the guard a config / catalog / library / queue
  failure between steps 3b and 11 left the socket inode dangling,
  so an outside client polling `runtime_dir` could attach to a path
  whose owner had already exited.

- `run_write` no longer strands the daemon in
  `Writing { paused: true }` when the dispatcher future is
  cancelled or the handler panics. A `WriteSession` RAII guard
  moved into the blocking task owns the `DaemonState` and
  `McpAvailability` transitions and the write mutex, so all three
  always unwind together. `queue.pause` / `queue.resume` now
  persist the new flag before flipping the in-memory atomic and
  restore the atomic on `save_atomic` failure; the worker loop's
  process-level pause path applies the same ordering, so the
  running atomic and the persisted queue document can no longer
  disagree across a restart when a persist fails.

- `run_until_shutdown` now holds the tty advisory lock across the
  control-accept, MCP, and queue-worker drain timeouts. The
  destructuring pattern previously folded `_tty_lock` into the
  rest binding and dropped it before the drain, so a second
  daemon could acquire the lock while the queue worker was still
  flushing writes.

- `run_write` no longer publishes `library.changed` when the
  handler errored or the spawn-blocking task panicked. The event
  is gated on a successful outcome; the `McpAvailability` and
  `DaemonState` transitions still fire unconditionally to pair
  with the upfront `set_state(Writing)` call. Subscribers no
  longer re-fetch against unchanged state after a failed write.

- `probe_dimension` returns `EmptyEmbedding` instead of an
  unrelated parameter-validation error when the local embedder
  returns an empty probe, matching `bookrack-ingest`'s probe path;
  the RPC surface maps the fault to `-32603 internal error`
  instead of `-32602 invalid params`, since it is a local embedder
  fault rather than a malformed request.

### Security

- Destructive control-plane RPCs that expose a `yes` parameter —
  `corpus.rebuild`, `papers.corpus_rebuild`, `vectors.reembed`,
  `vectors.reset`, `papers.vectors_reembed`,
  `papers.vectors_reset` — now reject requests with `yes = false`
  before any work runs, returning the new
  `-32012 confirmation required` error. The control plane never
  prompts on the caller's behalf; previously the in-process `ask`
  callback was hard-coded to approve, so a client that issued the
  request with the flag unset would silently destroy the chunks
  table or rebuild the corpus tree. `dry_run` (rebuild / reembed)
  and `resume` (reset) paths remain exempt because they do not
  destroy data on this call. The cmd-layer `ask` closure handed in
  from the daemon also flipped to a denial so a future change to
  the short-circuit logic cannot reintroduce the silent path.

### Changed

- Write-class control-plane RPCs (`metadata.*`, `corpus.rebuild`,
  `vectors.{rebuild,reembed,reset,drop}`, `remove`, `dryrun`,
  `stamps.reconcile`, and their `papers.*` counterparts) classify
  downstream errors before responding. Unknown intake ids, unknown
  metadata fields and contributor roles, contributor / node lookup
  misses, and ingest / glean validation refusals (`NeedsOcr`,
  `EmptyExtraction`, `MissingEnvelope`, `EnvelopeMismatch`,
  `IntakeNotEmbedded`, `OcrPagesMissing`, ...) now surface as
  `-32602 invalid params`; unknown `library` parameters surface as
  `-32010 invalid library`. Genuine handler-side faults still surface
  as `-32603 internal error`. MCP / CLI clients can now distinguish
  "fix the request and retry" from "report or escalate" by the error
  code instead of parsing the human-readable message.

- `bookrack_glean::glean_paper`'s no-op fast path now requires
  `extractor_version` parity in addition to the embed model match,
  matching `bookrack_ingest::ingest_book`. A stale stamp falls
  through to the live pipeline instead of returning a cached report.
  `GleanReport` carries `audit_verdict` and `audit_confidence`, both
  populated on the live path from the paper audit and read back
  from `node_publication_attrs` on the no-op path.

- Paper-side maintenance commands brought to parity with the books
  pipeline: `bookrack papers corpus rebuild`,
  `bookrack papers vectors {rebuild,reembed,reset,drop}`, and
  `bookrack papers stamps reconcile`. They expose the same
  rebuild-from-envelopes, reembed, reset, ANN-rebuild, and
  index-stamp reconciliation primitives the book pipeline carries,
  routed through the control plane as `papers.corpus_rebuild`,
  `papers.vectors_{rebuild,reembed,reset,drop}`, and
  `papers.stamps_reconcile`. The `bookrack-glean` crate gains
  `rebuild`, `reembed`, `reset`, and `stamps` modules implementing the
  abstract-leaf-shaped paper variants; the runtime gains matching
  `cmd::papers_{corpus,vectors,stamps}` shims and JSON-RPC handlers,
  registered in the dispatch table and the `is_queue_bound_method`
  set so headless `bookrack-mcp` short-circuits them without
  `--with-queue-worker`. `docs/UPGRADE.md` and the README's Upgrading
  section now document the paper-side bump-to-refresh row alongside
  the book-side commands.

- `bookrack papers dryrun` replaces the placeholder `dryrun_paper`
  stub with a full per-file simulation: EXTRACT runs against the
  real adapter, IDENTIFY runs the same DOI / arXiv / ISSN / venue /
  year / abstract pick that `glean_paper` drives, STRUCTURE is
  predicted statically from the colored block stream, and CHUNK is
  replayed without touching the embedder. The runner walks a path,
  writes a paper-shaped JSONL plus a summary sidecar to
  `<data_root>/dryruns/dryrun-paper-...`, and the per-file report
  surfaces IDENTIFY hit rates so an operator can triage a paper
  cluster before committing the embed run. Routed through the
  control plane as `papers.dryrun`.

- Paper-side IDENTIFY rewritten against the references-truncated,
  full-width-folded raw PDFium page text plus the source filename,
  rather than the structured Body block stream. Filename-encoded
  DOIs (`10.XXX_YYY.pdf`, `arxiv-NNNN.NNNNN.pdf`) and publisher
  templates (`A00-0000`, `RJ-0000-000`) are folded to canonical
  identifiers and used in preference to text scans, since curator
  naming is more reliable than character-level recovery for the few
  publishers that drop, split, or render identifiers in fullwidth
  glyphs.
  `detect_doi` adds a permissive variant that collapses internal
  kerning whitespace and rejects ACM camera-ready placeholders
  (`10.1145/nnnnnnn.nnnnnnn`); `detect_arxiv_id` requires an
  `arXiv:` prefix or a `[cs.XX]`-style subject bracket in body
  text, so a citation's `NNNN.NNNNN` no longer leaks in as the
  paper's own id; `detect_year` falls back through the arXiv id
  prefix, the DOI suffix, an on-page copyright stamp /
  `Vol. NN, YYYY` line, then `biblio_year` unless the raw value is
  the PDF `/Info /CreationDate` shape; `sniff_title` rejects
  production source filenames, rotated arXiv banners, and
  print-management codes; `detect_issn` / `detect_venue` are
  scoped to the metadata-text window so references-section page
  numbers and bibliography venue cues no longer leak into the
  paper's own fields.

- Control-plane method registry, dispatch arm, and queue-bound
  classifier collapsed into one `methods!` macro invocation. The
  three structures previously lived in parallel and had to be
  edited in lockstep; ten `papers.metadata.*` methods and
  `papers.fetch_source` had a dispatch arm but were missing from
  `REGISTRY`, so `daemon.methods` did not list them. The macro
  emits both the public `REGISTRY` const and the `dispatch_normal`
  match body; `is_queue_bound_method` now queries the
  `queue_bound` field on `REGISTRY` entries. Handler signatures
  are normalised to
  `async fn(&Option<Value>, &MethodContext) -> Result<Value, RpcError>`;
  the small `daemon.shutdown` / `events.subscribe` sidebar pair
  whose handler shape does not fit the macro is pinned by a
  `sidebar_methods_appear_in_registry` test.

## [0.5.0] - 2026-06-14

### Added

- Two-store library: a `papers` cluster (`papers_catalog.db`,
  `papers_corpus.db`, `lancedb_papers`, `papers_dir/`) sits beside the
  existing book cluster under the same data root, with parallel
  intake / corpus / vector / metadata schemas. The `config` crate
  exposes paper-side getters; the in-process `LibraryRegistry` owns
  both stores and routes work by item kind, so books and papers share
  one scheduler, one MCP surface, and one search call.

- `bookrack-glean`: paper-side pipeline crate covering
  REGISTER → IDENTIFY → EXTRACT → STRUCTURE → CHUNK → EMBED. Driven
  through the control plane by `glean.submit`, which the queue worker
  consumes as paper-kinded jobs. REGISTER archives the source PDF
  bytes next to the envelope and stamps `intake.source_pdf_path`;
  IDENTIFY runs an offline pass that lifts DOI, arXiv id, venue, and
  abstract from the cached extraction; EXTRACT reuses the shared PDF
  adapter; STRUCTURE runs the paper-only coloring + Section tree
  pass; CHUNK and EMBED reuse the book-side primitives against the
  papers vector store.

- `bookrack papers` subcommand tree (one-shot CLI and REPL): `papers
  ingest [--recursive]` walks `.pdf` directories and forwards each
  path to `glean.submit`; `papers source` streams the archived source
  PDF back from `papers_dir/`; `papers remove` cascades a paper out
  of the papers catalog, corpus, vector store, and `papers_dir/`;
  the `papers <read>` commands mirror the book-side read family
  against the paper backend.

- MCP surface for papers: `library.search` accepts a `kind` switch
  (`book` / `paper` / unset for both); `library.read_context` /
  `library.read_span` and the other library read tools accept a
  `kind` field on their arguments; the `papers.*` read family,
  `papers.fetch_source`, and `glean.submit` expose papers to agent
  clients.

- CSL-JSON item model with two-way conversion in `bookrack-catalog`.
  `Biblio` and `Contributor` gain paper-shaped fields (DOI,
  container-title, volume / issue / pages, publication date parts,
  …) and round-trip through the M8 paper columns without lossy
  detours.

- `KindedNodeId`: every cross-store addressing surface
  (`read_context`, `read_span`, search citations, queue jobs) now
  carries the item kind alongside the intake id, so a hit, a context
  read, or a queued job is unambiguous between the two stores.
  `library.search` citations report the store they came from.

- Extraction envelopes are written with an explicit kind prefix in
  their filename; `bookrack-extract` tolerates the un-prefixed legacy
  layout on read. `bookrack doctor --rename-envelopes [--dry-run]` is
  the one-shot migrator that rewrites existing envelopes into the new
  naming.

- `glean_paper` STRUCTURE now assembles a Section tree from the
  heading-colored block stream: a `BlockKind::Heading{1}` opens a
  Section organizer under the Work root, a `Heading{2}` opens a
  Subsection (auto-opening a Section first when none is outstanding),
  depth-3+ Heading blocks stay as Heading leaves under the deepest
  open organizer, Body blocks attach as Paragraph leaves, and
  `BlockKind::Caption` blocks land as `FigureCaption` structural
  leaves. The abstract leaf is bit-for-bit unchanged (Tier 1 vector
  anchor): same NodeId allocation order, same `intake:{id}:abstract`
  stable anchor, same text / norm hashes, and the page bounds stay
  `NULL`. Body-leaf stable anchors continue to count Body blocks only,
  so a re-glean of a Phase-1 envelope still produces the same body
  hashes. When the heading pass identifies no candidates the tree
  falls back to the flat Phase-1 shape. The STRUCTURE audit row's
  `metric_summary` JSON gains `sections`, `subsections`, and
  `headings` counters alongside the existing `body_leaves`.

- `bookrack_extract::pdf_paper::extract_paper_structured`: a paper-only
  coloring pass that promotes [`BlockKind::Body`] blocks to
  `BlockKind::Heading` / `BlockKind::Caption` using the PDF outline that
  the adapter already attached to the extraction's `toc` first, then a
  port of the `pdffigures2` SectionTitleExtractor rule set over
  `BlockStyle` (font-size median, bold-majority, above-gap ratio,
  numbered prefixes including the CJK `\u{7b2c}…\u{7ae0}` /
  `\u{7b2c}…\u{8282}` families). Cross-page running headers whose
  case-folded text recurs on three or more pages are dropped from the
  candidate pool before promotion. The selected signal is recorded on
  `Provenance::source_of_structure` as `outline` / `heuristic` /
  `mixed` / `none`. `glean_paper` runs the pass against PDF
  extractions inside its EXTRACT stage; book-side adapters are not
  affected. A new `BlockKind::Abstract` variant is reserved for the
  paper structuring pass — book-side adapters never emit it.

- `bookrack doctor --install-pdfium`: downloads the pinned PDFium
  build, verifies its SHA-256 against the pin, and unpacks the
  library into a per-user managed directory that the loader searches
  automatically. The first-run wizard offers the same download when
  the library is missing.

- `metadata.set` / `metadata.clear` accept a `reason` that lands on the
  audit row, closing the gap where field edits — unlike approve / ack /
  reject — could never record their justification. The CLI and REPL
  expose it as an optional `--reason` flag; the MCP write tools require
  it, so an LLM edit always carries its rationale in the audit trail.

- `show_book` (and the `metadata.show` report that embeds it) lists the
  book's active overrides — which fields are curated rather than
  extracted, by whom and when, with notes — alongside the merged
  `effective_biblio`, so curation state is visible without replaying
  the audit trail.

- `metadata.set` accepts a `confirmed` mark (CLI/REPL `--confirmed`,
  MCP optional `confirmed: true`) recording that the curator checked
  the value against the source itself, not an external catalog. The
  audit grades a confirmed override strong unless a validation check
  (ISBN checksum, BCP-47 syntax, year range, language/body mismatch)
  fails. Rewriting the field without the mark drops it.

- `metadata.void` (CLI/REPL `bookrack metadata void`, MCP
  `library.metadata.void`): suppress a field's extracted value with a
  NULL override when the value is known wrong and no correct value is
  at hand — the field reads as absent until one is set. `metadata.clear`
  removes the suppression. The MCP tool requires a `reason`.

- `metadata.reaudit` (CLI/REPL `bookrack metadata reaudit`, MCP
  `library.metadata.reaudit`): re-run the metadata plausibility audit
  from the book's cached extraction envelope — no re-extraction — so
  the stored verdict / confidence reflect the current effective
  metadata after field corrections instead of reporting the
  ingest-time outcome forever. Only the rollup pair and one
  pipeline-audit row are written; the review status is untouched.
  Returns the previous and new verdict / confidence.

- `library.show_metadata_report` (MCP): recompute the metadata
  plausibility audit from the book's cached extraction and return the
  full per-field report — origin (`extracted` / `override` /
  `override_confirmed` / `voided`), grade, flags, and hint per field,
  plus TOC shape flags and copyright-page block candidates — next to
  the stored rollup and review status, so a curator can see why a
  record reads `needs_work` / `low` without re-deriving the signals.
  Pure read, runs the default audit profile; `metadata.reaudit`
  remains the write path that refreshes the stored rollup.

- Contributor curation: `metadata.contributor_add` writes an
  `origin = "user"` attribution (closed role set: `author` /
  `translator` / `editor` / `other`) that survives re-ingest and is
  immediately matched by `find_books` `contributor_name`;
  `metadata.contributor_remove` deletes one row by the
  `contributor_id` now listed in `show_book`, whatever its origin —
  the path for stripping a wrong extracted attribution. CLI/REPL:
  `bookrack metadata contributor-add` / `contributor-remove`; MCP:
  `library.metadata.contributor_add` / `_remove` with a required
  `reason`.

### Changed

- M8 catalog migration: state tables shed their `book_` prefix in
  favour of item-shaped names (`item_review`, `item_pipeline_audit`,
  …) and gain a `kind` column where the table is shared between
  books and papers; scope strings in the catalog API are replaced by
  `core::ItemKind`. New paper-shaped columns land on `biblio`,
  `contributor`, and `intake` (`source_pdf_path`). The migration
  runs automatically at daemon preflight against an older library;
  the per-database backup it writes is clustered by database stem so
  the books-side and papers-side migrations cannot overwrite each
  other.

- All MCP library read tools now reach the catalog and corpus through
  the control plane, closing the last direct-handle path. The
  standalone `bookrack-mcp` process and the in-tree daemon share one
  in-process scheduler for both reads and writes — completing the
  control-plane split started in 0.4.0.

- The extraction envelope type is hoisted out of `bookrack-ingest`
  into `bookrack-extract`, so the book-side ingest pipeline and the
  paper-side glean pipeline consume one shared definition.

- `extract_paper_structured` is now precision-first: it returns an
  empty TOC rather than guess. The pass runs in two cooperating
  stages — outline-guided heading promotion and a strict numbered
  heuristic with sequence validation — both gated so a noise line
  cannot survive: a candidate must carry a numbered prefix
  (`N`, `N.M`, `N.M.P`, Roman, or `Appendix`), be single-line, fit
  under 80 characters, have no math / arrow / geometric-shape
  Unicode, no `@`, no boilerplate prefix (`we`, `the`, `vol.`,
  `https://`, …). The sequence check accepts only candidates that
  advance the ascending series at their level, and the outline pass
  matches anchored entries against block text by label prefix (with
  numeric / Roman stripping) instead of trusting the page anchor
  blindly. Outline anchors that resolve to a sub-body-sized font or
  a multi-line block are rejected. The heuristic absorbs outline-
  promoted blocks into its sequence state, so an outline that skips
  past a section still lets the heuristic recognise the next number.

- The PDF adapter now attaches a `BlockStyle` geometry summary to every
  paragraph it reconstructs — font-size median and 90th-percentile, a
  bold-majority flag aggregated from per-character font weights, line
  count, first-line left coordinate, and a vertical gap above the block
  normalized by the page's median line height. Book-side TXT / EPUB /
  OCR adapters leave the field absent; older envelopes deserialize
  with `style = None` and remain readable. `EXTRACTOR_VERSION` bumps
  5 → 6; PDF sources need re-ingest before the heading heuristics that
  consume the geometry can take effect (see `docs/UPGRADE.md`).

- The PDF text-layer quality gate now counts U+FFFD as
  *replacement-character sites* — a `(FFFD | ' ')+` span counts as one
  signal rather than once per glyph — so a TOC dot-leader fill backed
  by an unmapped font glyph stops dragging an otherwise-clean PDF over
  the 5% OCR threshold. The per-glyph share is still reported as
  `replacement_char_ratio` for recalibration. `EXTRACTOR_VERSION` bumps
  4 → 5; affected sources need re-ingest (see `docs/UPGRADE.md`).

- The PDFium library search is now a chain: `BOOKRACK_PDFIUM_LIB`
  (authoritative when set), then the executable's own directory,
  then the per-user managed directory. A miss reports every searched
  directory and the remedies instead of a raw dynamic-loader error.

- `metadata.set` validates the field name against the curator-editable
  bibliographic set and rejects unknown names, instead of silently
  creating an override row no consumer ever reads; the error carries
  the full editable list. Pipeline-owned bookkeeping columns
  (`source`, `confidence`, `audit_verdict`, `source_format`,
  `enriched_by`) are no longer overridable. `metadata.clear` accepts a
  name outside the set only when a stale override row with that key
  exists, so pre-validation rows stay removable.

- The metadata audit now reads per-field origins and directs its
  suspicion accordingly. A field whose effective value is a curator's
  override is exempt from the source-format prior, the doubtful
  text-layer downgrade, and the PDF/timestamp year heuristics — those
  model the extractor, not the curator — so a verified PDF record can
  finally reach `high` confidence. A confirmed override is graded
  `strong` outright; heuristic flags stay on the report for
  observability while objective validation (ISBN checksum, BCP-47
  syntax, year range, language/body mismatch, emptiness) still
  downgrades. A voided field reads as a deliberate gap (`medium`, a
  `voided` flag) instead of a missing extraction, except `title` /
  `language`, which keep gating the verdict. Stored rollups reflect
  the new grading after the next ingest or `metadata.reaudit`.

### Fixed

- `bookrack dryrun` over the control plane returns the per-book JSONL
  path, the summary sidecar path, and the aggregate summary in the
  RPC body, instead of swallowing the per-book report and the summary
  into the daemon's own stdout / stderr where the client process
  never saw them. `--stdout` now streams the JSONL artifact from the
  client side, summary lands on the client's stderr, and the artifact
  always persists under `<data_root>/dryruns/` (or `--out`) so a long
  walk that the operator missed live can still be inspected after the
  fact.

- `vectors reset` (including `--resume`) and `vectors reembed` append
  pipeline-audit rows for the chunk and embed stages they run, so a
  book's trail no longer ends on a stale failure after a maintenance
  pass re-embedded it successfully. Rows carry `actor_detail` `reset` /
  `reembed` and share one `reset-`/`reembed-`-prefixed run id per
  invocation.
- Metadata edits arriving over MCP are attributed to `actor_kind=llm`
  / `actor_detail=mcp` on their audit rows and write outcomes, as the
  tool descriptions promise. They previously inherited the caller the
  daemon was launched with (`human`/`cli` under `bookrack run`,
  `human`/`gui` under the tray app); headless `bookrack-mcp` had the
  reverse mislabel, recording control-socket edits as `llm`/`mcp`.
- Review status flips no longer clobber `node_reviews.notes`: the
  ingest audit's note (verdict and flagged-field list) survives
  `metadata.approve` / `metadata.ack` / `metadata.reject`. Approve and
  reject previously overwrote it with the review reason — which already
  lives on the audit row — and ack nulled it outright.
- The daemon now migrates every catalog (books and papers) at
  preflight before opening connections, so a newer build started
  against an older library no longer fails mid-write when the first
  stage reaches for a column the running schema does not yet have.

## [0.4.0] - 2026-06-11

### Added

- JSON-RPC control plane: the daemon serves a control socket, and
  every other process is a client of it. The method surface covers
  the write commands with progress events, queue lifecycle
  (`queue.pause` / `queue.resume` / `queue.clear`), `verify.run`,
  `library.fork`, `diagnose.run`, introspection (`daemon.methods`,
  `daemon.mcp_tools`), and a subscribable log/event channel.
- `bookrack repl`: standalone control-socket client process. Reedline
  runs in the client; every command is dispatched as a JSON-RPC call
  over the daemon's control plane. The prompt shows a live
  `[<state-indicator>bookrack:<library>/queue:<n>] >` status line
  driven by `events.subscribe`. When stdin is not a TTY the client
  runs a batch loop: each line is parsed via the shared
  `bookrack-repl-grammar` and dispatched in sequence, and the
  process exits non-zero on the first RPC failure. When the daemon
  is not running the client exits with code 2 and the message
  `bookrack daemon not running; start it with: bookrack run`.
- `library.read_context` and `library.read_span` MCP tools:
  structural passage reads around a hit, backed by a document-order
  `leaves_in_doc_span` corpus query, so an agent can widen a citation
  to its surroundings without a second search.
- Search citations carry the intake id and structural anchors of the
  cited span.
- `crates/app`: Tauri shell hosting the daemon in-process with a
  minimal Svelte 5 panel — groundwork for the tray GUI, not yet part
  of the release artifacts. Control-plane DTOs and events derive
  ts-rs schemas, generated as `.ts` files for the webview at test
  time.
- `WizardDriver` trait behind the first-run wizard, with the CLI
  driver as the first implementation and room for a GUI driver.
- The daemon raises its soft `RLIMIT_NOFILE` to the hard limit at
  startup, and `bookrack doctor` reports the effective limit. A
  GUI-launched daemon previously inherited a 256-fd default and
  starved mid-batch on LanceDB fragment files.

### Changed

- `bookrack run` defaults to the silent daemon: it no longer reads
  stdin, no longer spawns reedline, and emits no banner. Open an
  interactive REPL with `bookrack repl` in another process.
- One-shot subcommands are rewritten as control-plane clients and
  dispatch their work to the running daemon over the control socket.
- A second `bookrack run` against a live session brings the existing
  daemon to the front and exits cleanly; `bookrack-mcp` gains the
  same re-entry behaviour.
- The ingest queue pauses on process-level failures instead of
  rapidly failing every remaining job; the error is the process's,
  not the books'.
- Ingest error strings keep their flattened source chains, so root
  causes such as `Too many open files` reach the pipeline audit
  instead of an opaque `vector store error`.

### Deprecated

- `bookrack run --legacy-repl`: one-release transition flag (hidden
  from `--help`) that re-enables the in-process reedline REPL for CI
  scripts that fed it via stdin. The flag will be removed in the
  next release after this one; migrate to `bookrack repl` (which
  accepts stdin in batch mode for the same scripted use case).

### Fixed

- The RESET confirmation on destructive vector-store commands
  survives the control-plane client split.
- The daemon process exits after a control-plane shutdown request
  instead of lingering, and the `--legacy-repl` path prints its
  session banner again.
- The hint printed after `library.fork` names the correct
  model-switch command.

## [0.3.0] - 2026-06-08

### Added

- `bookrack run`: single-process daemon-REPL. Acquires the machine-wide
  session lock, serves MCP over streamable-HTTP, hosts a reedline REPL
  on the foreground tty, and drives a persistent ingest queue worker.
- `bookrack exec`: out-of-process discovery surface. Reads the session
  lock without opening any database; subcommands `info`, `tools`,
  `library.<tool>`, `logs {tail,follow}` reach the live daemon over
  MCP and SSE.
- `session.*` MCP tool family: `session.info`, `session.queue_status`,
  `session.logs_tail`, `session.shutdown`. Lets agent clients query
  daemon state, follow logs, and request a graceful stop without
  touching the host process directly.
- `/session/logs` SSE endpoint on the MCP axum router for live log
  streaming with a 15-second keep-alive.
- Service-architecture log pipeline: file + broadcast ring buffer +
  SSE. `LogConfig.console_level` controls the console layer
  independently of the file layer; the headless `bookrack-mcp` binary
  mirrors the file directive to the console for systemd / journalctl.
- `bookrack vectors reset` and `bookrack libraries fork`: in-place
  swap of the embedding model with a clean rebuild of the vector store
  or a copy-on-write side-by-side library.
- `bookrack run` on a fresh install offers the setup wizard inline
  when no library is configured. Non-interactive callers still get the
  resolver error and a pointer at `bookrack init`.
- `bookrack run` runs headless when stdin is not a tty. Shutdown is
  driven by signal handlers or the `session.shutdown` MCP tool.
- `bookrack run` prints a five-line summary (pid, MCP address,
  inspect-with, stop-with) when the session lock is already held, and
  waits for Enter on an interactive tty so a launcher window does not
  vanish.
- Double-click launchers for all three release platforms:
  `Bookrack.app` on macOS (ad-hoc signed, opens Terminal.app on the
  Resources/bookrack-run.command stub), `Start Bookrack.cmd` on
  Windows (runs `bookrack.exe run`, pauses on error), and
  `bookrack.desktop` on Linux (asks the desktop environment to host
  the daemon in its native terminal emulator).

### Changed

- The CLI surface is now eight external subcommands: `run`, `exec`,
  `init`, `doctor`, `verify`, `diagnose`, `libraries`,
  `audit-profile`. Every write command (`ingest`, `metadata.*`,
  `vectors.*`, `corpus rebuild`, `intake ocr`) moves into the
  `bookrack run` REPL; every read command (`books`, `find`,
  `metadata show`, `pipeline-trail`, `vectors status`, `info`) moves
  behind `bookrack exec library.<tool>`. Hard guarantee: every write
  goes through the in-process scheduler, so no two processes ever
  touch the catalog or vector store at the same time.
- macOS release tarball now contains `Bookrack.app` rather than a
  flat layout. Windows and Linux keep the flat layout.

### Fixed

- Queue worker pulls ingest jobs through the in-process
  `LibraryRegistry`, so a `--force` reingest no longer needs an
  external `bookrack` invocation.
- Signal-driven shutdown (SIGINT / SIGTERM / SIGHUP) exits the
  process within ~6s instead of parking on the reedline blocking
  thread.
- `Library.store` refreshes after every successful ingest, so a
  newly-ingested book is searchable in the same daemon session.

## [0.2.0] - 2026-06-07

### Added

- `bookrack run`: daemon-REPL skeleton. Acquires the session tty
  lock, listens for signals, and serves MCP over streamable-HTTP on
  the foreground process. The REPL hosts every write command moved
  off the external CLI.
- `bookrack exec`: out-of-process discovery surface that reads the
  session lock to find the live daemon and calls MCP tools over HTTP.
- `LibraryRegistry`: in-process scheduler that owns the only
  `Catalog`, `Corpus`, and vector-store handles. MCP and the REPL
  both route through it; `bookrack-mcp` opens its own scheduler when
  run standalone.
- Persistent ingest queue under `<data_root>/.bookrack-queue.json`.
  Jobs survive across sessions and resume on the next `bookrack run`.
- TXT chapter-heading detection across Sinographic, Latin, and
  Germanic families; rules live under `<data_root>/audit-rules/`.
- `library.list_metadata` and `library.vectors_status` read MCP
  tools.
- `bookrack audit-profile` top-level command for inspecting and
  comparing audit profiles.

### Changed

- The external CLI shrinks to nine commands: every write command
  (`ingest`, `metadata.*`, `corpus rebuild`, `vectors.*`, `intake
  ocr`, `dryrun`) moves into the REPL grammar of `bookrack run`;
  every library read command moves behind `bookrack exec
  library.<tool>`.
- HTML / quality / language thresholds previously hard-coded in
  `bookrack-extract` are now externalised to `headings.toml` and
  `audit_data.toml`. The extractor version stamp bumps accordingly.
- `bookrack-mcp` acquires the session tty lock too, so a standalone
  MCP daemon and a `bookrack run` daemon cannot start in the same
  data root.

### Fixed

- `Library.store` refreshes after each ingest so a newly-ingested
  book is searchable inside the same daemon session.
- Signal-driven shutdown no longer parks on the reedline blocking
  thread; the process exits within seconds of SIGINT / SIGTERM /
  SIGHUP.
- Broken-pipe panics from the obs layer silently exit instead of
  printing a stack trace.

## [0.1.0-rc4] - 2026-06-05

Re-cut of `v0.1.0-rc3` to drop the `x86_64-apple-darwin` build target.
No behaviour change in the shipped binaries.

### Removed

- Native `x86_64-apple-darwin` release tarball. `lance-linalg`'s build
  script hard-codes `-march=native` for its AVX-512 `dist_table`
  kernel, which is incompatible with cross-compiling on the Apple
  Silicon runner, and the previously-used `macos-13` Intel runner pool
  is being deprecated. Intel macOS users run the
  `aarch64-apple-darwin` binary under Rosetta 2 instead.

## [0.1.0-rc3] - 2026-06-05

Re-cut of `v0.1.0-rc2` to harden the release pipeline. No behaviour
change in the shipped binaries.

### Changed

- Release workflow: `x86_64-apple-darwin` is now cross-compiled on the
  `macos-14` Apple Silicon runner instead of running natively on
  `macos-13`. GitHub's Intel macOS runner pool is being deprecated and
  was queuing for hours.
- Release workflow: `windows-latest` pinned to `windows-2025-vs2026`,
  pre-empting GitHub's mid-June 2026 implicit redirect.
- Release workflow: protoc is installed inline from
  `protocolbuffers/protobuf` GitHub releases instead of via
  `arduino/setup-protoc`. The third-party action has been unmaintained
  since early 2024 and still runs on Node 20.

## [0.1.0-rc2] - 2026-06-05

Re-cut of `v0.1.0-rc1` to fix the release pipeline on Windows. No
behaviour change in the shipped binaries.

### Fixed

- Release workflow: SHA-256 verification of the PDFium archive and the
  packaged release tarball now picks `sha256sum` when present and falls
  back to `shasum -a 256`. Git Bash on Windows runners has no `shasum`,
  which broke the Windows job at the verification step.

## [0.1.0-rc1] - 2026-06-05

First release candidate. Pre-release while pre-production hardening
(schema migrations, approximate-nearest-neighbour indexing, metadata)
is finalised; small-batch testing precedes a stable v0.1.0 cut.

### Added

- End-to-end pipeline: EPUB / TXT / PDF source ingest with
  text normalization, prose chunking, embedding via a local Ollama
  daemon, dense storage in LanceDB, and cited-passage search.
- CLI surface: `ingest`, `query`, `books`, `metadata`, `intake ocr`,
  `corpus rebuild`, `vectors {status,rebuild,drop,reembed}`, `dryrun`,
  `info`, `verify`, `remove`, `pipeline-trail`, `diagnose`,
  `libraries list`, `stamps reconcile`.
- MCP server (`bookrack-mcp`): streamable-HTTP transport bound to
  `127.0.0.1:8765/mcp` by default for agent clients (e.g. Claude
  Code).
- `bookrack init`: five-step interactive install wizard. Picks a data
  root, probes the PDFium dynamic library, probes Ollama for the
  configured embed model, exercises the full
  ingest → embed → query pipeline against a tempdir, then writes
  `<data_root>/config.toml` and a pointer in the platform-default
  registry.
- `bookrack doctor`: one-screen install health check. Exits non-zero
  on any FAIL row; `--json` for machine consumption.
- `bookrack-embed::probe_ollama`: lightweight `/api/tags` probe with a
  2-second default timeout, reused by the wizard and doctor.
- Portable-mode data root: a `bookrack-data/` directory beside the
  running binary is detected automatically and wins over the registry
  default. A self-contained tarball is movable to any disk without
  environment configuration.
- Platform-default registry at `<config>/bookrack/registry.toml`,
  written by `bookrack init` so subsequent `bookrack` invocations find
  their data root from any working directory.
- Per-data-root configuration file `<data_root>/config.toml` for
  `ollama_url`, `embed_model`, `mcp_addr`, `log_directive`. Resolution
  precedence is env var > root config > hardcoded default.
- Audit profiles `default`, `trust-source`, and `strict`, selectable
  per command via `--audit-profile`. A local overlay TOML under
  `<data_root>/audit-rules/audit_profile.local.toml` adjusts
  thresholds without rebuilding the binary.
- Restartable ingest: long runs survive a host idle-sleep window
  idempotently. On macOS the README documents `caffeinate -i` for
  unattended overnight runs.
- Rebuildable derived layers: `bookrack corpus rebuild` regenerates
  `corpus.db` from the opaque store, and `bookrack vectors reembed`
  reruns the embedder over chunk text in place. Both accept
  `--stale-only` to scope the refresh to partitions whose stored
  stamps lag the running binary.
- `bookrack diagnose`: scrubbed `.tar.gz` bundle of crash reports,
  recent logs, and a small catalog snapshot for bug reports.

### Documentation

- README with installation, prerequisites, and operating notes.
- `docs/UPGRADE.md`: bump-to-refresh matrix mapping each
  behaviour-sensitive dependency and stamp constant to the cheapest
  CLI invocation that restores a consistent library.
- `crates/extract/PDFIUM_VERSION.md`: pinned PDFium version with
  per-platform SHA-256 checksums (Linux x86_64, Windows x86_64, macOS
  arm64, macOS x86_64).

[Unreleased]: https://github.com/Collegium-Siderum/bookrack/compare/v0.14.0...HEAD
[0.14.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.13.0...v0.14.0
[0.13.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.11.0...v0.12.0
[0.11.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/Collegium-Siderum/bookrack/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/Collegium-Siderum/bookrack/compare/v0.1.0-rc4...v0.2.0
[0.1.0-rc1]: https://github.com/Collegium-Siderum/bookrack/releases/tag/v0.1.0-rc1
