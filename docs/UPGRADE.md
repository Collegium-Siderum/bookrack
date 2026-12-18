# Upgrading bookrack

A bookrack binary is a versioned reader and writer of four on-disk
stores. Most upgrades are transparent: install the new build, open the
library, keep working. Some upgrades require derived content to be
rebuilt before search returns correct results. This document is the
runbook for the cases that need action.

## Installing a new build

A release is an archive of binaries, not an installer: upgrading is
extracting the new one and using it in place of the old. Nothing the
binary needs to find is stored beside it — the registry under the
platform config directory names the data roots, the daemon's own state
and the managed native libraries live under the platform data
directory, and an MCP client holds a URL — so none of them move.

1. Stop the daemon: `bookrack quit`.
2. Extract the new archive beside the old directory — on macOS a new
   `Bookrack.app`, on Linux and Windows a new directory — and clear the
   quarantine or SmartScreen tag as on first install.
3. From the new directory, run `bookrack doctor`. It opens every store
   through its read-only door, so nothing is migrated by the check, and
   it reports which PDFium library will be used: the one the archive
   bundles beside the executable is searched before the per-user copy
   `setup pdfium` manages, so an older managed copy does not
   shadow it.
4. Start it: `bookrack run`. The first open of each catalog migrates it
   forward, after taking the snapshot described under *Downgrading*.
   The release notes name any row of the matrix below that applies.
5. Delete the old directory. The one thing that does live beside a
   binary is a portable layout, `bookrack-data/` next to it: move the
   directory beside the new binary first, then point the registry
   entry `init` wrote for it, which still names the old path, at the new
   one with `bookrack libraries add <name> <new path> --repoint`.

### A moved PDFium build

A release that moves the pinned PDFium build cannot load a library of
the previous build. What to do depends on where the binary finds the
library; `bookrack doctor` reports the library it found, or every
directory it searched.

- **Beside the executable.** The release archive ships the matching
  library there, and it is searched before the per-user copy, so
  nothing needs to change.
- **The per-user managed copy.** Each build installs into, and
  searches, a directory named for its own PDFium release under the
  platform data directory — `bookrack/pdfium/chromium/8125/` for this
  one. Run `bookrack setup pdfium` from the new build: it
  installs beside the previous build's copy instead of replacing it, so
  a binary of the previous build still on the machine keeps loading its
  own. Builds before 0.14.0 installed the library file directly into
  `bookrack/pdfium/`; only they read that file, and it can be deleted
  once none is left. Delete the file alone, not the directory: the
  directories the newer builds install into sit inside it. `bookrack
  doctor` names that file on its `PDFium library` row while it is
  there.
- **`BOOKRACK_PDFIUM_LIB`.** Retired: a build from 0.15.0 on ignores
  it and searches the executable's directory and then the managed copy.
  Make sure one of those holds the pinned build, running `setup pdfium`
  if neither does (`setup pdfium --from <ARCHIVE>` installs from a
  local copy of the pinned release archive), then unset the variable.

Restart the daemon afterwards. Once a load has failed, a running daemon
does not try again.

### A library selected by its path

From 0.15.0 a library is selected by its registry name alone. The global
`--data-dir` flag is gone, `BOOKRACK_DATA_DIR` is retired and ignored,
and a `bookrack-data/` directory beside the binary is no longer served
unless it is registered. A root an earlier build reached that way and
the registry does not carry has to be registered once before the new
build serves it: `bookrack libraries register <path>` records it under
the name its manifest carries. Earlier builds registered such a root
themselves when a daemon started on it, so `bookrack libraries list`
usually shows it already.

A launcher or service unit that exported the variable now starts the
daemon on the registry's libraries instead of that root: name the
library with `--library <name>` on its command line, then unset the
variable.

### Which libraries a start mounts

From 0.15.0 `bookrack run` with no library named mounts every
registered library whose `mount_at_start` is on — every entry, until
`bookrack libraries add <name> <path> --no-mount-at-start` turns one off
— and `bookrack --library <name> run` mounts that library alone, where
an earlier build mounted every registered library either way. A
launcher that passes `--library` to `run` and expects the rest to be
served drops the flag. A start no longer fails because a library
cannot come up: the daemon serves the rest, or none, and `bookrack
status` names each library it does not serve with the reason.

### Every library-level call names its library

From 0.15.0 nothing is routed to a library the call did not name. A
command that acts on one library — `search`, `list`, `show`, `ingest`,
the `metadata`, `vectors`, and `papers` verbs, `verify`, `diagnose`,
`remove` — takes `--library <name>` and is refused with exit code 2
without it, before it connects to the daemon, where an earlier build
sent it to the registry default or to the only served library.
`libraries info` takes the name as `--name` as well, and `doctor`
without a library reports the process alone. A script or shell alias
that ran such a command bare adds the flag.

Over the control socket and MCP, every library-level method and tool
requires its library — `library`, or `name` for the control plane's
`library.info` — and answers a call naming none with `-32602`, the
mounted libraries in the hint, where an earlier build routed it. Each
library tool's published input schema lists `library` as required, so
an agent reading the schema learns the change from it; an agent prompt
or client configuration that relied on the default names the library
on every call. `daemon.methods` files `doctor.gather` under a new
selection, `optional`.

### A registry names no default library

From 0.15.0 a registry's `default = "<name>"` selects nothing. The
commands that act on one library in the calling process — `runs`,
`retrieval`, `distill build`, `verify` and `list`, `index-profile
current` and `apply`, the `doctor` repairs — take `--library <name>` as
the daemon-routed ones do, and are refused with exit code 2 without it,
where an earlier build resolved the registry's default. Which libraries
a daemon mounts when it starts is each entry's `mount_at_start`
(*Which libraries a start mounts* above), never the default.

Nothing needs rewriting: the key is left where it is, reported by
`libraries list`, `config effective`, `doctor`, and the daemon's log as
a key this build ignores, and kept by every registry write, so an older
build sharing the registry still finds its default. Delete the line by
hand once no older build reads the file. `bookrack libraries default`
is refused for this release and removed in the next; a script that ran
it drops the call. The control plane no longer serves
`library.set_default` (`-32601`), and the `default` marks are gone from
`daemon.status`, `library.list`, the MCP `session.info` tool,
`bookrack status`, and `libraries list`; a client that read the default
from one of them names the library it wants instead.

### A moved library is repointed

From 0.15.0 `bookrack libraries add <name> <path>` no longer rewrites
an entry that records another root. A library that moved — its root
copied or remounted at a new path, carrying the manifest it had — is
pointed at the new path with `bookrack libraries add <name> <path>
--repoint`, which checks that the root's manifest records the uuid the
entry caches and changes nothing but the path. A script that moved an
entry by running `add` on the new path adds `--repoint`; one that
registered a copy under the original's name registers it under another
name with `--new-uuid`.

### A root with no manifest

From 0.15.0 a registered root that carries no identity manifest is
judged by what it holds, whatever its entry caches. An entry with no
cached uuid over an empty root, which earlier builds served as an empty
library, is refused as a volume that is not connected; one over a root
holding library data is refused as a lost manifest, and `bookrack
libraries reissue <name>` writes the manifest back — under a new uuid,
asked first, since the entry caches none. A read-only root holding
library data passes the identity check unverified whether or not its
entry caches a uuid. A library that runs under an index profile only the registry
cache named keeps running; one whose reference is gone from both is
refused until `libraries reissue <name> --index-profile <profile>`
names it back.

### A queue file under a library's root

Builds before 0.10.0 kept the ingest queue as `.bookrack-queue.json`
under the served library's data root, and later builds moved it into
the daemon state directory when the daemon started. From 0.15.0 nothing
moves it: the daemon reads `queue.json` in its state directory alone. A
root that still holds `.bookrack-queue.json` beside a state directory
holding no `queue.json` has its file moved there by hand, renamed
`queue.json`, before the daemon starts — `bookrack doctor` names the
directory in its `daemon state` row — or deleted to start with an empty
queue. A job in such a file that names no library is failed when the
daemon starts; submit it again with `--library <name>`.

## Compatibility model in one paragraph

Each on-disk store records the build parameters of the data it holds:
`catalog.db` carries the schema revision and a per-row
`extractor_version`, `corpus.db` carries `embed_model` / `vector_dim` /
`chunk_version` / `normalize_version` in `index_meta`, and the LanceDB
chunks table is gated by those same stamps at serve time;
`translate.db` carries `tm_embed_model` / `tm_vector_dim` /
`tm_schema_version` in `translate_meta`, the stamps of the translation
memory derived from it, checked by every MCP translate tool that reads
or extends that memory. Every store
also carries a `min_reader_version` value the writer last stamped;
opening a store whose stamp exceeds this binary's `READER_VERSION`
fails with `ReaderTooOld`. A binary whose `index_meta` stamps differ
from the stored ones — after a chunking or normalization bump, or when
configured with another embedding model or vector width — refuses to
serve until the affected derived layer is rebuilt. `extractor_version`
does not gate serving: a book extracted by an older extractor stays
searchable with the content it already has, the `--stale-only` listings
name it, and re-ingesting its source refreshes it, so a library can be
brought up to date a few sources at a time.

## Bump-to-refresh matrix

The column "refresh command" lists the cheapest CLI invocation that
restores a consistent library after the dependency or constant in the
left column moves. Run them in the order listed; later steps assume
earlier ones already happened.

| Dependency or constant bumped | Stamp it advances | Layers that go stale | Refresh command |
|---|---|---|---|
| `rbook`, `scraper`, `encoding_rs`, `pdfium-render`, and the crates under them that parse or decode (`quick-xml`, `zip`, `percent-encoding`, `html5ever`, `markup5ever`, `tendril`, `web_atoms`, `selectors`, `cssparser`); the PDFium binary (`PDFIUM_RELEASE_TAG` and its archive digests) | `extractor_version` | extract → structure → chunks → vectors | re-ingest the affected sources |
| `bookrack_extract::EXTRACTOR_VERSION` (manual bump) | `extractor_version` | same as above | re-ingest the affected sources: `bookrack ingest` (books), `bookrack glean` (papers) — see *Re-ingesting a source file* below |
| Externalised extract-side knobs (HTML block / skip tags, PDF quality thresholds, language codes / ratios) — bumped 3 → 4 | `extractor_version` | same as above | re-ingest the affected sources |
| `Block` carries per-paragraph `BlockStyle` geometry on the PDF path (font-size median / p90, bold-majority flag, line count, first-line left, normalized above-gap) — bumped 5 → 6 | `extractor_version` | same as above | re-ingest the affected PDF sources (book-side TXT and EPUB partitions read fine without a refresh, as their `style` is `None` on both old and new envelopes) |
| PDFium `chromium/7763` → `chromium/7881` with `pdfium-render` 0.9.4, `rbook` 0.7.12 (bringing `quick-xml` 0.42 and `zip` 9), `encoding_rs` 0.8.44, `tendril` 0.5.1, `web_atoms` 0.2.6 — bumped 6 → 7 | `extractor_version` | same as above | re-ingest the affected sources; a book the new extractor reads as the old one did only has its stamp advanced, see *Re-ingesting a source file*. Books extracted at version 6 keep serving meanwhile, so the refresh can run a few sources at a time. The PDFium fixes apply to every PDF parsed after the upgrade, without a refresh. A library of the previous PDFium build no longer loads — see *A moved PDFium build* above |
| PDFium `chromium/7881` → `chromium/8125` with `pdfium-render` 0.9.5 — bumped 7 → 8 | `extractor_version` | same as above | re-ingest the affected sources; a book the new extractor reads as the old one did only has its stamp advanced, see *Re-ingesting a source file*. `chromium/8125` takes a font's weight from the `/FontWeight` its descriptor declares, where earlier builds estimated it from the stem width, so a PDF whose fonts declare a weight can read with different bold flags on its paragraphs: re-ingesting such a book runs the full pipeline; its chunks keep the vectors already stored, since their text is unchanged. EPUB and TXT books only have their stamp advanced. Books extracted at version 6 or 7 keep serving meanwhile, so the refresh can run a few sources at a time; coming from version 6, one re-ingest covers this row and the one above. The PDFium fixes apply to every PDF parsed after the upgrade, without a refresh. A library of the previous PDFium build no longer loads — see *A moved PDFium build* above |
| `regex`, `regex-automata`, `regex-syntax`, `aho-corasick`, `bookrack_extract::rule::RULE_ENGINE_VERSION` | the fingerprint recorded on every book ingested through a rule file | none until a rule is submitted again — a rule-text book keeps serving as it was ingested | submit each rule again with `bookrack ingest --rule` — see *Re-ingesting a source file* below |
| `text-splitter`, `icu_*`, `bookrack_text::CHUNK_VERSION` | `chunk_version`, on the book store and the papers store | chunks → vectors, on both | `bookrack vectors reembed` (books); `bookrack papers vectors reset` (papers) |
| `unicode-normalization`, `bookrack_text::NORMALIZE_VERSION` | `normalize_version` | chunks → vectors | `bookrack vectors reembed` (books); `bookrack papers vectors reembed` (papers) |
| Embedding model name or vector width | `embed_model` / `vector_dim` | chunks → vectors | `bookrack libraries fork` (try it side by side) or `bookrack vectors reset` + `bookrack papers vectors reset` (in place) — see [Switching the embedding model](#switching-the-embedding-model); the translation memory is restamped separately, see the next row |
| Embedding model name or vector width, or `bookrack_vectors::TM_SCHEMA_VERSION` (manual bump) | `tm_embed_model` / `tm_vector_dim` / `tm_schema_version` in `translate_meta` | the translation memory (`lancedb_translate/`) | the MCP tool `translate.tm_rebuild` over the whole library; until it runs, `translate.tm_search` and `translate.seal` refuse the memory and `translate.fetch_segment` reports it unavailable. A forked library starts without a memory and needs the same rebuild before its first seal |
| `catalog.db` / `papers_catalog.db` schema bump | catalog `user_version` | none — migrated forward in place (one exception, see below: a catalog below v18 that holds OCR-path rows is refused) | open the library (migration is automatic) |
| `reference.db` schema bump | reference store `user_version` | none — migrated forward in place, after a snapshot | open the library (migration is automatic); `bookrack distill build` and the `reference.overlay_set` tool migrate it too. A read never does: `bookrack distill list` and `bookrack distill verify` refuse a store that is behind, naming both versions |
| `corpus.db` schema bump | corpus `schema_version` | corpus tree | `bookrack corpus rebuild` |
| `papers_corpus.db` schema bump | papers corpus `schema_version` | papers corpus tree | `bookrack papers corpus rebuild` |
| A `bookrack-distill` stage's behaviour, or a book's `parser.stages` | that book's `parser_version` (declared in its `book.toml`, bumped by hand) | the book's distilled entries in `reference.db` | `bookrack distill verify <path>` to see the diff, then `bookrack distill build <path>` |
| `rusqlite`, `lancedb` | engine-level | normally none — upstream guarantees backward compatibility for reads | open the library |
| Workspace `READER_VERSION` (manual bump) | per-store `min_reader_version` on next write | none on its own — a guard against older binaries | open the library |
| `bookrack_index_profile::SCHEMA_VERSION` (manual bump) | the `schema_version` field of every profile file under `<config_dir>/bookrack/index-profiles/` | none — profile files are read, not derived | nothing for the operator: the bump ships with a reader for the previous schema, or a rewrite command, in the same change; a file above the binary's version is refused, naming both |

For every row whose stale layers are `chunks → vectors` — a chunking or
normalization version bump, or an embedding-model / vector-width change
— prefer `bookrack index-profile apply <profile>`: it derives the row's
refresh command from the stamp comparison, prints the plan, and runs it
after one confirmation. The commands named in the matrix remain the
low-level escape hatch.

The distill row is the one stamp nothing advances for you.
`parser_version` lives in the operator's `book.toml`, and a stage whose
behaviour changed produces different entries from the same source and
the same recipe. Nothing refuses to serve the old entries, so a build
that is never re-run leaves `reference.db` holding what the previous
binary derived. Bump the book's `parser_version` in the same change that
adopts the new behaviour, so the row in `reference.db` records which
pipeline produced its entries. `bookrack distill verify <path>` re-runs
the pipeline in memory and diffs it against the live database, which is
the cheap way to see what a stage change did to a book before rebuilding
it.

### Stamps that advance without a refresh command

Some version dimensions move without invalidating anything on disk, so
they carry no runbook step:

- **Queue document schema** (`QUEUE_SCHEMA_VERSION`, now `10`) — the
  persistent job queue is versioned on its own track. An older
  document loads in a newer binary, and the first write (with a queue
  worker, the worker's start-up save) rewrites it at the newer version.
  Version 10 lets `op` name a maintenance operation on a library's
  derived layers — `vectors_rebuild`, `vectors_drop`,
  `vectors_reembed`, `vectors_reset`, `corpus_rebuild`,
  `stamps_reconcile`, `remove` — beside `ingest`, gives a finished
  maintenance job a `result`, and gives a failed job whose error the
  daemon classifies an `error_code`; a version 9 document loads
  unchanged. A
  maintenance job the daemon was running when it stopped is marked
  `failed` at the next start instead of being run again, with a hint
  naming the command that finishes the work, and `bookrack queue
  retry` without `--job` leaves maintenance jobs where they are.
  Version 9 drops `hold_for_metadata` from `op`. A version 8 or earlier
  document loads with one change for the hold: a job queued with it
  that the worker would run on its own — pending, or running when the
  daemon stopped — loads as `failed`, naming the retired hold, and
  `bookrack queue retry` runs it as a plain ingest; every other job
  keeps its record and loses only the field (see *Retiring the
  metadata hold* below). Version 8 splits a job row into what every job
  has — `id`, `library`,
  `kind`, `priority`, the lifecycle fields — and an `op` object holding
  what one operation reads: for `"type": "ingest"`, the `path`, `force`,
  `hold_for_metadata`, and `audit_profile` that sat on the row itself
  through version 7, plus an `input` naming what the path is: a source
  file, or a rule file with the scan it derives from. A version
  7 document loads with every job converted and nothing lost, with one
  exception: a job queued by `bookrack intake ocr` that had not finished
  — pending, running, failed, or parked for OCR — loads as `failed`,
  with a hint naming `bookrack ingest --rule`, because the OCR intake
  path it was queued for is removed. A finished or cancelled one
  keeps its record. `bookrack queue retry` still selects such a row,
  and the retry fails again, as a source file of an unsupported type:
  leave the row as it is and bring the text in through a rule file.
  Version 7 added `problem` to every job row, the classified diagnostic
  of a failed job; a version 6 document loads with the field absent.
  The bump is one-way: a binary reading a document above its own
  version refuses it and starts nothing, naming both versions. A refused
  document is left exactly as it was found, so the version that wrote
  it still reads every job in it. See *Downgrading* below for what that
  means in practice.
- **Corpus fingerprint** — a 16-hex digest of the five corpus stamps
  (`embed_model` / `vector_dim` / `chunk_version` / `normalize_version`
  / ANN kind) recorded per search in `retrieval_calls`. It is a
  composition of stamps already gated at serve time and gates nothing
  itself.
- **Audit-profile fingerprints** — pin the profile identity that judged
  each audit row (`node_paper_audit`, `book_distill_audit`). Provenance
  only; no derived layer depends on them.

## Commands and when to use each

`bookrack corpus rebuild` — refresh `corpus.db` from the v1 extraction
envelopes recorded in the opaque store, without re-extracting any
source file. Run this after a `corpus.db` schema bump, or to recover
from a deleted `corpus.db` when the chunks table is still on disk.
The L0-only invocation also re-stamps `index_meta` from the existing
chunks, so search keeps running afterwards. Pair with
`--include-vectors` to follow it with a reembed in one command.

`bookrack vectors reembed` — read each book's chunks back from
LanceDB, drop their vectors, and run the active embedder over the
unchanged chunk text. Run this after a `CHUNK_VERSION` or
`NORMALIZE_VERSION` bump — the chunks are re-derived in-place at the
existing vector dimension, so the embedding model must stay the same.
The delete-then-append flow is per-partition, so a long run can be
interrupted and resumed without losing progress.

`bookrack libraries fork <name> --data-dir <path>` — clone the
current data root into a sibling library. The envelope store
(`books/`) is hardlinked by default (falls back to copy when the
target lives on a different filesystem), and `catalog.db` /
`corpus.db` are copied as snapshots. The `lancedb/` directory is
**not** carried over: the new library starts with no vectors and
no `index_meta` stamps. Follow up with `vectors reset` against the
new library to rebuild it under whatever embedding model the
daemon's environment points at. The recommended path for trying a
new embedding model.

`bookrack vectors reset` — drop the chunks table and the
`vectors_meta.json` sidecar, clear the corpus `index_meta` stamps,
demote every `Embedded` intake back to `Extracted`, then re-chunk
from the corpus nodes and re-embed with whatever embedding model
the env points at. **The old vectors are unrecoverable** — there
is no rollback. Use this when switching the embedding model in
place; use `libraries fork` first if you would rather trial the
new model on a clone. Resumable with `--resume` after an
interruption while it re-embeds; one that stopped while clearing the
library is run again whole.

`bookrack vectors rebuild` — rebuild the ANN index on top of the
existing chunks table. Run this after the indexing parameters
(kind / partition count / nprobes) change, or after enough churn has
accumulated to make the current index a bad fit. The chunks
themselves are not touched.

Re-ingesting a source file — the only path that refreshes
`extractor_version`. Run `bookrack ingest <path>` for a book, or
`bookrack glean <path>` for a paper, against the original
file. No `--force` is needed and no catalog state has to be cleared
first: ingest skips a source already on file only when it is
`Embedded` and its stored stamps match this binary's, so a row whose
`extractor_version` is behind is extracted again. The new extraction
is compared with the envelope in the intake store when the extractor
stamp is the only thing out of date: a book whose intake is `Embedded`
and whose embed model, `chunk_version`, and
`normalize_version` are current. When the two match apart from the
version, the envelope is rewritten and the stamp advances, and the
corpus tree, chunks, and vectors stay as they are: the refresh costs
the extraction alone. When they differ, or the envelope is missing,
unreadable, recorded for another source or intake, older than the
stamp, or cannot be rewritten, the full pipeline runs: the corpus tree
and the chunks are derived afresh, a chunk whose text is unchanged
keeps the vector already stored for it, and the rest are embedded. Any
other stale row — a
book in another state or with another stamp behind as well, or a
paper — runs the full pipeline without the comparison. Pointing
`--recursive` at the original source directory
therefore refreshes every stale file under it: the files whose stamps
are current finish as `skipped_duplicate` jobs without doing any work. One
exception: a paper in which no abstract was found has no chunk, and
while no paper of its library has been embedded the papers store
carries no `chunk_version` or `normalize_version` to compare, so
submitting it again runs the pipeline again — extraction, tree, and
audit, with no embedding request — until another paper stamps the
store.
`--force` runs the full pipeline for every file, current or stale,
without the comparison. It does not recompute vectors: a chunk whose
text is unchanged keeps the one stored, so forcing an unchanged source
sends no embedding request. `bookrack vectors reembed` and
`bookrack papers vectors reembed` are what recompute them.

A book ingested through a rule file is refreshed by submitting its rule
again: `bookrack ingest --rule <rule.toml>`, with the member files
still where the rule finds them. That one submission covers a stale
`extractor_version` and a rule fingerprint recorded by an earlier rule
engine alike, and a book the new build reads as the old one did only
has its stamps advanced. No command reports a fingerprint that is
behind. `bookrack find --scope book --format rule-text` lists the books
to submit again, and `bookrack show <id> --json` names each one's rule
file as `source_path`.

A stale book's job ends `done` whether the run only advanced the stamp
or went through the full pipeline; when the comparison ran, the book's
pipeline trail carries an `extract` / `compare` row naming which.
The library goes in the params or in `--library`; a call naming none
is refused (see *Library-level calls name their library* in
[control-plane.md](control-plane.md)):
`bookrack rpc call library.show_pipeline_trail '{"intake_id":<id>,"library":"<name>"}'`.

The intake is keyed on the file's SHA-256, so the refresh needs the
bytes the library first saw. A book's intake store keeps the extraction
envelope, not the source file, so the original has to still be on
disk; a file whose bytes have changed registers as a new intake instead
of refreshing the old one.

Re-ingesting keeps the item's metadata review verdict. A book or paper
that is `approved`, `acknowledged`, or `rejected` keeps that status, its
reviewer, and its review time; the new run replaces only the audit
report in the review row's notes. A row still `pending` is re-stamped
instead, its reviewer naming the latest run's audit profile. A
`--force` re-ingest behaves the same way. The verdict is not checked
against the new extraction, so it
stands even where the new extractor changed the record that was
reviewed — compare the refreshed report with the record to find those.
`bookrack papers metadata reopen <id>` returns a paper to the review
queue; the book side has no matching verb.

A book whose stamp only advanced does not run the metadata step again:
its audit report, its stored verdict, and the fields seeded from the
file name stay as the earlier run left them. `bookrack metadata
reaudit <id>` refreshes the stored verdict and confidence; a `--force`
re-ingest re-seeds the fields and rewrites the report as well.

`corpus rebuild --stale-only` and `vectors reembed --stale-only`, and
their `papers` counterparts, do not refresh the stamp. Both re-derive
from what is already stored — the rebuild from the envelope the older
extractor wrote, the reembed from the chunk text already in the vector
store — and neither touches `extractor_version`, so every intake they
process still reads as stale when they finish. With `--dry-run` they
are a read-only list of intake ids whose stored `extractor_version` is
behind, within each command's own target set: the rebuild considers
intakes that are `Extracted`, `DedupHold`, or `Embedded`, and the
reembed only `Embedded` intakes whose partition holds chunks. An intake
that stopped short of those states is on neither list, so neither is
the full set a refresh has to cover.

Catalog v17 adds `pipeline_run_summary.profile_buckets`, the profile
histogram a run materialises at close. Rollups written before v17 keep
the column NULL, and nothing backfills it: the rows a closed run judged
may since have been re-judged by another, so the count at close cannot
be recovered. `bookrack runs show` counts such a run live and labels
the section `profiles (counted now, not at run close)`; runs closed by
a v17 binary carry the snapshot.

Catalog v18 gives every intake row an item kind and moves the identity
of a row from its source hash to the pair of kind and source hash, so
one file can stand behind a row of each kind. Rows already in
`catalog.db` become `book` and rows already in `papers_catalog.db`
become `paper`; `intake_id` values are kept and none is issued twice.
The same step adds `intake.rule_fingerprint`, NULL on every existing
row.

v18 is also the revision at which the labels written by the OCR intake
path are retired. A catalog below v18 that holds any row carrying one
— `format = ocr-markdown`, `adapter = ocr-pages`, `status = aborted`,
a publication-attributes row with `source = ocr_marker`, a finished
OCR-marker stage, or a derivation edge — is not migrated. Every open
refuses it and names each label with its row count, no pre-migration
snapshot is taken, and the file is left as it was. There is no
in-place repair: remove that library with
`bookrack libraries remove <name> --purge` and ingest its books again,
or keep a 0.14 binary for it. The search runs only while the catalog
is below v18; a catalog already at v18 is opened without it.

The commands that wrote and read those rows are removed with them:
`bookrack intake ocr`, `bookrack intake list-ocr-pending`, and
`bookrack doctor --backfill-ocr-derivation`. The scans a library still
holds no text for are listed by `bookrack find --scope book
--awaiting-text`, and the text of one comes in through a rule file,
`bookrack ingest --rule <rule.toml> --source <scan.pdf>`; see
[Scans waiting for text](operating.md#scans-waiting-for-text).

## Recommended window

A refresh that touches `extractor_version` or the embedding model is
the most expensive. A change of embedding model re-embeds every chunk
through the new model. A refresh of `extractor_version` re-runs every
behaviour-sensitive parser on every book, and embeds only the chunks
whose text the new extraction changed.
Allocate a low-activity window for these runs; on macOS, wrap them in
`caffeinate -i` so the host does not idle-sleep mid-run (see
[Long ingestions](operating.md#long-ingestions)). A reembed that only
changes `CHUNK_VERSION` or
`NORMALIZE_VERSION` re-uses the existing chunk text but still costs
one embedding pass per book.

## Downgrading

The matrix above describes moving forward. Going back is not a
supported operation: a store whose schema was rolled forward in place
refuses an older binary, and this document has no command that reverses
a migration. What there is instead is the snapshot a catalog or
reference-store migration takes before it runs, and the derived stores,
which an older binary rebuilds from the intake store.

### What an older binary refuses

Each store checks its own stamp when it is opened, and refuses rather
than reads:

| Store | Refused when | How it shows |
|---|---|---|
| `catalog.db`, `papers_catalog.db` | `user_version` is above the binary's target | `catalog schema version newer than this binary` |
| every SQLite store and the vector sidecar | `min_reader_version` is above the binary's `READER_VERSION` | `ReaderTooOld` |
| `corpus.db`, `papers_corpus.db` | `schema_version` differs from the binary's, in either direction | a schema mismatch; `bookrack corpus rebuild` writes the binary's own |
| `reference.db` | `user_version` is above the binary's target | `reference.db schema is newer than this build supports`; the library is not mounted. A binary before 0.15.0 mounts it and refuses the reference reads |
| `bookrack-library.toml` | `format_version` is above the binary's | the root is not recognised as a library |
| `queue.json` | `schema_version` is above the binary's | the daemon starts nothing, naming both versions |
| an index-profile file | `schema_version` is above the binary's | the profile does not load, naming both versions |

### The snapshot a migration takes

Before a catalog or reference-store migration runs on a database that
already holds tables, the binary writes a complete copy of it with
`VACUUM INTO` into the backup directory: `BOOKRACK_BACKUP_DIR`, or
`<data root>/backup/` when that is unset — `bookrack doctor` reports
which. The copy is named `<stem>-<timestamp>-from-v<N>.bak`, where
`<stem>` is `catalog`, `papers_catalog` or `reference` and `<N>` the
schema it was migrated from, and the five newest per stem are kept. A
file with no tables in it takes no snapshot. The reference store is
snapshotted because it holds the overlay edits, which no rebuild
restores. Nothing else is snapshotted: the corpus and the vector store
are derived, and the way back for them is a rebuild.

### Going back

1. Stop the daemon with `bookrack quit`, so no writer holds a store.
2. For each catalog the newer binary migrated, move `catalog.db` aside
   together with `catalog.db-wal` and `catalog.db-shm`, and copy the
   snapshot whose `from-v<N>` matches the older binary's schema to
   `catalog.db`. The two siblings go too: a write-ahead log left beside
   a restored copy is replayed over it on the next open. Repeat for
   `papers_catalog.db`, and for `reference.db` with its
   `reference-…-from-v<N>.bak` snapshot: restoring it brings the overlay
   edits back as they were when the snapshot was taken.
3. Anything ingested after the snapshot was taken is not known to the
   restored catalog; ingest those sources again.
4. Run the older binary's `bookrack doctor`. A corpus or vector store it
   refuses is rebuilt with `bookrack corpus rebuild` and `bookrack
   vectors rebuild` (and the `bookrack papers` forms). A reference
   book distilled after the snapshot was taken is not in the restored
   `reference.db`; build it again with `bookrack distill build <path>`.
   Do not rebuild `reference.db` from nothing in place of restoring it:
   that drops every overlay edit.

### The queue document

The queue document is the one piece of state that outlives a data root
swap — it spans libraries, so it lives in the daemon state directory
rather than under any one root, and it is not covered by a snapshot of a
library. `bookrack doctor` reports the directory and the document's
state in its `daemon state` and `queue snapshot` rows.

Two versions of a downgrade:

- **To a binary that gates the queue document** (this version onward) —
  the older binary refuses the document, names both versions, and starts
  nothing. Nothing is lost: run the newer binary again, or move
  `queue.json` aside to start with an empty queue. Queued jobs are file
  paths, so they can be submitted again.
- **To a binary older than that gate** — the older binary loads what it
  understands, drops what it does not, and persists the truncated
  document on its first write. Copy `queue.json` aside before running
  it, and drain the queue first if the jobs matter.

## Declaring the embed model through an index profile

`BOOKRACK_EMBED_MODEL` and the `embed_model` field in a root's
`config.toml` are **gone**. The embed model is declared by the index
profile a library references, and by nothing else.

Why they went: a library's embed model is the semantic identity of its
vectors — which model wrote them, and therefore which model can read
them. That is a fact about the library, so it belongs to the index
profile the library declares, not to a process-level variable or a
per-root override that silently outranks it. The precedence was
backwards enough to need a dedicated check warning you that the profile
you declared was being shadowed.

What you will see:

- **`BOOKRACK_EMBED_MODEL` set in a shell profile or a CI environment**
  is now inert. Nothing reads it, and nothing warns — an environment
  that pins it keeps running, silently resolving the model from the
  library's profile instead. If you relied on it to pin a model, follow
  the migration below before upgrading, or check afterwards that the
  model still resolves the way you expect.
- **`embed_model` or `index_profile` in a `config.toml`** resolves to
  nothing. The library still opens; `bookrack doctor` warns in its
  `config.toml` row, naming the retired key and the way out, until the
  line is deleted.

Migrating, per library. Nothing here rebuilds an index or needs a
running daemon:

1. **Delete the retired lines first.** `bookrack libraries config <name>
   --unset embed_model` (and `--unset index_profile`, if the root
   carries one) removes them while leaving the rest of the file, and its
   comments, alone. A retired line no longer stops a command, but it
   reads as a declaration that nothing honours, so it goes first.
   Unset `BOOKRACK_EMBED_MODEL` in any shell profile or CI environment
   that exports it; it does nothing now, but a variable that does
   nothing is a trap for the next reader.
2. **See what the library's vectors were written with.** `bookrack
   index-profile current --library <name>` prints a `stamps (<pipeline>):`
   line per pipeline. That is the model the built index carries, and the
   one your profile must declare.
3. **Pick a profile that declares that same model** and declare it:
   `bookrack libraries config <name> index_profile=<profile>`.
   `bookrack index-profile list` shows the built-ins and what each
   declares. The declaration is written to the library's manifest; a root
   old enough to have no manifest gets one minted here, which is why a
   new `bookrack-library.toml` may appear.
4. **Confirm the profile matches the vectors you already have.** Re-run
   `index-profile current` and read its `stamps:` line:

   - `stamps (books): consistent with the built index (…)` — the profile
     declares the model your vectors were written with. Done. There is
     one line per pipeline: `(papers)` answers the same question for a
     library that carries papers, and reads `no built index to compare
     against` for one that does not.
   - `stamp mismatch (books): embed.model: profile declares 'X' but the
     built index is stamped 'Y'` — **stop**. The library now resolves to `X`,
     and every query and embed will fail against vectors written by `Y`.
     Go back to step 3 and pick a profile declaring `Y`, or change the
     library deliberately with `index-profile apply` (below).

`index-profile apply` is a different job and is not part of this
migration. It reconciles a library *to* a profile — rebuilding the ANN
index, re-embedding — so it derives an action plan and needs a daemon
already serving that library. Reach for it when you want the library
changed, not when you are only moving where its model is declared.

## Moving the index-profile reference into the manifest

A library's `index_profile` reference now lives in its manifest
(`bookrack-library.toml`), and the registry entry's copy is a cache of
it. A reference declared in the registry entry alone keeps resolving:
resolution reads the manifest first and the entry second, taking the
first that names one.

A reference in the root's `config.toml` does not. That key is retired:
it is ignored, and `bookrack doctor` names it in its `config.toml` row
until the line goes. One offline verb clears it:

```sh
bookrack libraries config <name> --unset index_profile
```

To move a library's reference to its new home, declare it once:

```sh
bookrack index-profile apply <profile> --library <name>
```

or, without the reconciliation plan,

```sh
bookrack libraries config <name> index_profile=<profile>
```

Either writes the manifest and refreshes the registry cache. `bookrack
index-profile current` names the source in effect (`origin`) and lists
any source still holding a different name (`drift`); `bookrack doctor`
warns about the same drift.

Two consequences worth knowing:

- **Sources that disagree no longer refuse to start.** Previously a
  `config.toml` and a registry entry naming different profiles was a
  hard error. Now the higher-priority source wins and the disagreement
  is reported as drift. If you relied on that error to catch a
  misconfiguration, watch `doctor` instead.
- **The reference travels with the data.** Copy a data root to another
  machine and `bookrack libraries register` it: the profile comes along,
  because it is in the manifest. `bookrack libraries scan` refills the
  registry cache for every root it finds, which is also the repair for a
  registry that drifted or was lost.

## Retiring the process-level keys from `config.toml`

`mcp_addr` and `log_directive` are no longer `config.toml` keys. Neither
ever resolved: both are read before a data root is known — the log
subscriber is installed by the binary that then goes looking for a
library, and the MCP listen address is chosen by the same process — so a
value written inside a library was accepted, stored, and never consulted.
Writing one succeeded, restarting the daemon changed nothing, and nothing
said so.

They are now reported by name. A library whose `config.toml` still
carries either line opens as before, and `bookrack doctor` warns in its
`config.toml` row until the line goes; the warning carries both the real
home and the command that deletes the line.

One offline verb clears them:

```sh
bookrack libraries config <name> --unset mcp_addr --unset log_directive
```

`bookrack libraries config <name>` with no arguments still prints the
file, and annotates each retired line it finds.

The knobs themselves are unchanged. Declare the listen address with
`BOOKRACK_MCP_ADDR` or `bookrack run --mcp-addr`, and verbosity with
`BOOKRACK_LOG` (plus `BOOKRACK_LOG_CONSOLE` for the stderr layer);
[`.env.example`](../.env.example) documents both with their defaults.
Nothing about the resolved values changes — only where they may be
written.

## Retiring the metadata hold

A book is embedded as it is ingested. `bookrack ingest
--hold-for-metadata` is gone, and so are `bookrack metadata advance`
and the control-plane method `metadata.advance`; `bookrack metadata
approve` no longer resumes a book: it records the review and nothing
else, as `ack` and `reject` do. Its reply drops `resumed`,
`chunks_written`, and `batches`. Metadata edits take effect without
re-embedding, so nothing is lost by embedding first; to see a source's
audit verdict before it enters the library, run `bookrack dryrun` on
it.

`ingest.submit` still takes `hold_for_metadata` so earlier clients are
served: `false`, which an earlier `bookrack ingest` sends on every
call, is accepted and ignored, and `true` is refused with `-32602`. An
earlier client calling `metadata.advance` gets `-32601`.

A job queued with the hold before the upgrade and not yet run loads as
`failed`: `bookrack queue list` shows it naming the retired hold, and
`bookrack queue retry --job <id>` runs it as a plain ingest. A held job
that had already ended, or failed for another reason, keeps its record.

A book an earlier build parked at the metadata gate stays parked. It
shows as `extracted` in the `status` column of `bookrack list`, and
`bookrack rpc call library.stats` counts it under
`book_state_counts_by_stage.metadata`. To finish it, ingest the same
source again, from the path the book was ingested from:

```sh
bookrack --library <name> ingest <path>
```

The source is already registered and not yet embedded, so the run
reuses its intake and carries it through CHUNK and EMBED. Field
overrides and review decisions recorded while the book was parked are
kept.

`bookrack vectors reset --resume` finishes parked books too, but it
does not take a book: it re-chunks and re-embeds every intake of the
library still at `Extracted`, parked or not.

## Control-socket calls recorded as the control plane

A call that reaches the daemon over its control socket — any `bookrack`
command that routes through a running daemon, and `bookrack rpc call` —
is recorded as the control plane's: the `metadata_audit` rows its edits
leave carry `actor_detail = control_plane`, and its rows in
`mcp_tool_calls` carry `source = control_plane`. An earlier build
recorded the same calls as `cli`. `actor_kind` stays `human`, and MCP
tool calls stay `llm` / `mcp`.

Rows an earlier build wrote are not rewritten, so a library curated
before and after the upgrade holds both values for the same surface.
`library.show_audit_trail` and `library.show_paper_audit_trail` report
each row as it was written. A query that picks out control-socket calls
by `source` or `actor_detail` matches both `cli` and `control_plane`.

Nothing on disk goes stale and there is no refresh command.

## Maintenance writes answer with a queued job

The execute calls of the maintenance writes — `vectors.rebuild`,
`vectors.reembed`, `vectors.reset`, `vectors.drop`, `corpus.rebuild`,
`stamps.reconcile`, `remove`, and their `papers.*` peers — no longer
run the write on the call. Each queues a maintenance job and answers
`{ job_ids: [id], library }` at once; the queue worker runs the job in
turn with the ingests and gleans. The `bookrack` commands wait for the
job and print what they printed before. A client that calls these
methods directly — `bookrack rpc call`, or a script on the control
socket — reads the outcome off the job's `queue.list` row instead of
the reply: once the row is `done`, `result` holds the reply the call
used to give, and once it is `failed`, `problem` and `error_code` hold
the error envelope it used to answer with. While the queue is paused
the calls are refused with `-32018` and nothing is queued. A removal
holds the write mutex while its job runs, so a curation write sent
then answers `-32001` with `retryable: true` until the item is gone.

Nothing on disk goes stale and there is no refresh command.

## Diagnose bundle schema 8

`manifest.json` moved from 7 to 8 because the shape of one file
changed: `queue/queue.json` now holds each job in the version 10 shape
of the queue document, whose `op` may name a maintenance operation
instead of `ingest`, with no `path`, whose finished maintenance
jobs carry `result`, and whose failed jobs may carry `error_code`. An
ingest row is written as before. As with 7, the
rows are written in this build's shape whatever version wrote the
document on disk, and `schema_version` inside the file stays the one
found on disk. The scrubbing contract is unchanged.

Nothing on disk goes stale and there is no refresh command.

## Diagnose bundle schema 7

`manifest.json` moved from 6 to 7 because the shape of one file
changed: `queue/queue.json` now holds each job in the version 9 shape of
the queue document, whose `op` has no `hold_for_metadata`. As with 6,
the rows are written in this build's shape whatever version wrote the
document on disk, and `schema_version` inside the file stays the one
found on disk. A pending job queued with the retired hold appears as the
`failed` row the daemon would load it as. The scrubbing contract is
unchanged.

Nothing on disk goes stale and there is no refresh command.

## Diagnose bundle schema 6

`manifest.json` moved from 5 to 6 because the shape of one file
changed: `queue/queue.json` now holds each job in the version 8 shape of
the queue document (see *Stamps that advance without a refresh command*
above), with the source path at `op.path` rather than `path`. The rows
are written in that shape whatever version wrote the document on disk;
`schema_version` inside the file stays the one found on disk, so a
bundle from a daemon that has not yet rewritten an older document reads
`7` beside version 8 rows. The scrubbing contract is unchanged.

Nothing on disk goes stale and there is no refresh command. A reader
holding bundles of both versions looks for the job path in two places.

## Diagnose bundle schema 5

`manifest.json` moved from 4 to 5 because both the file shape and the
scrubbing contract changed. The manifest and `env.txt` now name the
library the bundle describes — `library` in the manifest, a `library`
line in `env.txt` — because a daemon serving several libraries builds
a bundle about whichever one `bookrack diagnose --library <name>`
selects, and a reader has to know which catalog snapshot they are
looking at. Scrub rule 2 widened from the one data root to every root
the daemon serves plus its state directory, each folded to its own
placeholder (`<DATA_DIR>`, `<OTHER_ROOT>`, `<STATE_DIR>`): the log
stream the bundle copies is shared across libraries, so a line about
one library carries that library's root into every other library's
bundle, and rule 1 only covers roots under a user home or a volume.

As with schema 4, nothing on disk goes stale and there is no refresh
command. The version matters to whoever reads a bundle:

- A bundle stamped 4 or lower from a daemon serving several libraries
  may carry the other libraries' roots verbatim under `logs/` and
  `crashes/` wherever those roots sat outside the rule 1 patterns, and
  it does not say which library its `catalog/` snapshot came from.
  Treat such a bundle as less redacted than its `scrubbed: true`
  claims.
- Roots mounted at collection time are the ones folded. A library
  unmounted before the bundle was built, or a root a retired registry
  entry once named, is covered by rule 1 alone.

## Diagnose bundle schema 4

`manifest.json` inside a `bookrack diagnose` bundle carries a
`schema_version`. It moved from 3 to 4 because the scrubbing contract
changed: rule 5, which replaces runs of two or more CJK characters
with a `<cjk:…>` hash token, no longer treats U+FFFD as the end of a
run. A log file whose bytes were damaged decodes with U+FFFD wherever
the damage was, and a damaged run used to break into pieces too short
for the rule to redact.

Nothing on disk goes stale and there is no refresh command — a bundle
is a product, not a store, and this binary neither reads nor rewrites
one it produced earlier. The version matters to whoever *reads* a
bundle:

- A bundle stamped 3 or lower may carry CJK text the current rule
  would have redacted, in the files listed under `logs/` and
  `crashes/`. Treat an old bundle as less redacted than its
  `scrubbed: true` claims.
- A run of CJK characters and the same run with damaged bytes inside
  it now hash to the same token, so two bundles from one library stay
  comparable across the damage.

Bundles from schema 4 also carry `<section>/read-notes.json` in any
section that could not copy a file verbatim. A file listed there as
`lossy-utf8` is present but decoded with substitutions; one listed as
`unreadable` or `unwritable` is absent from the bundle entirely. A
section with nothing to report writes no such file.

## What never refreshes automatically

bookrack never decides, on its own, that derived content is stale and
re-derives it in the background. The decision is the operator's: run
the refresh command at a time of their choosing. Nothing re-extracts a
source the operator did not name: `extractor_version` moves only when
the source file is ingested again. The `--dry-run` of
`bookrack corpus rebuild --stale-only` or `vectors reembed --stale-only`
compares the on-disk `extractor_version` with this binary's, which is
the closest the tool gets to "tell me what needs work" — a partial
list, as *Re-ingesting a source file* describes, and not a refresh.

## Switching the embedding model

The chunks table is single-dim and tied to one model: stamps in
`corpus.db`'s `index_meta` encode the exact `embed_model` /
`vector_dim` pair, and both the build-side gate (next embed run) and
the serve-side gate (every query) refuse anything else. A library is
not a multi-model index.

The preferred front door is `bookrack index-profile apply <profile>`:
it declares the target profile in the library manifest and refreshes the
registry cache before any action runs (handlers re-read the declaration
per call, so the new model takes effect without a pre-reset restart),
derives the reset from
the stamp comparison, and demands the library name retyped before
executing it. To rehearse, fork first and apply on the copy. The
workflows below drive the same switch through the low-level verbs.

Two supported workflows. Both execute inside the running daemon —
`vectors reset` is dispatched over its control plane — and the embedding
model resolves from the index profile the library declares (or the
built-in default, when it declares none) at the moment the reset runs.
Switching models therefore means pointing the library at a different
profile, with `bookrack libraries config <name> index_profile=<p>`.
That write is offline and lands in the manifest, but a running daemon
keeps serving the old profile until it restarts — so restart it before
the reset, and again after, so the serve path picks up the new stamps.

### Side by side: `libraries fork` then `vectors reset` on the clone

The recommended path. The old library stays intact while a trial
clone runs against the new model.

```sh
# with the daemon serving the source library, <name>:
bookrack libraries fork trial --data-dir /abs/path/to/trial --library <name>
bookrack quit
# point the clone at a profile declaring the new model (offline):
bookrack libraries config trial index_profile=qwen3-4b-quality
# restart against the clone:
bookrack --library trial run
# from a second shell; type RESET at the prompt (--yes skips it):
bookrack vectors reset --library trial
# evaluate the clone, compare with the original library
# decide:
#   keep the new model: bookrack libraries remove <name> --purge
#   discard: bookrack libraries remove trial --purge
```

`fork` hardlinks the envelope store (`books/`) by default, so the
trial library carries no extra envelope bytes. It falls back to a
byte copy automatically when the target lives on a different
filesystem; `--copy-mode copy` forces the byte copy unconditionally.

### In place: `vectors reset`

For users on disk-tight hosts or fully confident in the new model.

```sh
# point the library at a profile declaring the new model (offline):
bookrack libraries config <name> index_profile=qwen3-4b-quality
# restart the daemon so it picks the declaration up:
bookrack quit && bookrack run
# from a second shell; type RESET at the prompt (--yes skips it):
bookrack vectors reset --library <name>
# restart the daemon once the reset completes
```

The old vectors are dropped before the new ones land — there is no
rollback. To "go back" to the previous model, re-declare the old profile
and repeat `reset`; bookrack treats reverse as another reset, not as
undo.

If `reset` is interrupted mid-run (a kill or an embed-backend
outage), rerun with `bookrack vectors reset --resume` to pick up
whatever intakes are still in `Extracted` without redoing the
destructive A-D steps. A reset that stopped while it was still clearing
the library — clearing the stamps, dropping the table, putting the
intakes back to `Extracted` — leaves no intake waiting, so `--resume`
finds nothing to do; run `bookrack vectors reset` again, whole. The
error's hint names whichever of the two applies. When the daemon
itself stopped during a reset, the reset's queue job reads `failed`
and its hint names the whole reset, since the daemon cannot tell
which of the two stages it stopped in.

One instant of a reset leaves the library unable to mount: after the
build stamps are cleared and before the old table is dropped. A
daemon stopped then finds vectors without stamps at its next start,
and reports the library not mounted because its index carries no
build stamps; the reset's queue job reads `failed` with that reason.
Those vectors are the ones the reset was dropping. Move
the side's vector store aside — `lancedb/` for books, `lancedb_papers/`
for papers, under the library's data root — then mount the library
and run the reset again:

```sh
bookrack libraries mount <name>
bookrack vectors reset --library <name>
```

Delete the moved directory once the reset has completed.

### What bookrack does not do

- **Zero-downtime swap, A/B querying, per-book model routing** —
  none are supported. The data model is one model per library; use
  `fork` and run two libraries side by side for any of these.
- **Detect that Ollama silently retagged a model** — bookrack
  compares model name strings, not content digests. If a model tag
  gets new weights upstream with the same dimension, bookrack will
  serve the old library against the new embedder without warning.
