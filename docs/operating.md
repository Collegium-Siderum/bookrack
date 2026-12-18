# Operating bookrack

This is the operator's guide to a running library: the daemon
lifecycle, submitting and watching ingest work, scans waiting for text
and rule files,
health checks, and the observability surfaces. For configuration
(where the data root comes from, the registry, per-library settings)
see [configuration.md](configuration.md); for rebuilding derived data
after an upgrade see [UPGRADE.md](UPGRADE.md); for the raw JSON-RPC
control plane see [control-plane.md](control-plane.md).

## The daemon

`bookrack run` starts a foreground daemon. It serves MCP over
streamable-HTTP at `127.0.0.1:8765/mcp` and a local control socket
where the one-shot write subcommands arrive.

Started with no library named, the daemon mounts **every** registered
library whose `mount_at_start` is on — every entry, until `libraries add
--no-mount-at-start` turns one off — and `bookrack --library <name> run`
mounts that library alone. Each one answers reads, and queue jobs route
to their target library by name. A library that cannot come up — its
root missing or on a volume that is not connected, its lock held by
another process, its stores unreadable by this build, its embed backend
unusable, or the reranker backend its index profile declares not to be
had — does not stop the daemon: it is skipped with the reason, its
queued jobs are marked failed with that reason, and a command naming it
is refused with the reason and `bookrack libraries mount <name>`, which
brings it in once it is repaired. A library whose catalog holds rows of
the removed OCR intake path is the exception: nothing repairs it in
place, and its reason names `bookrack libraries remove <name> --purge`
instead. A library the start left out — another one was named, or its
`mount_at_start` is off — is listed the same way, with the mount as its
next step. No library stops the daemon: when none comes up, it serves
none, and `bookrack status` says so. Two starts are refused instead,
each in three parts at exit 2: one whose registry file cannot be read,
and one naming a library the registry does not carry. With no registry
file at all, `bookrack run` on a terminal offers the setup wizard first;
off a terminal it comes up serving none, and the line after the ready
line says how to add a library. The set is not fixed at bring-up:
`bookrack libraries mount <name>` adds a registered library to it and
`bookrack libraries unmount <name>` takes one back out, both without a
restart. `libraries unmount` refuses only a library with queue jobs
still to run; the last mounted library unmounts too, leaving the daemon
serving none. `bookrack libraries fork` mounts the clone it
creates, so a forked library is served on the same command, and
`bookrack init` run while a daemon is running has the daemon create
the library (`library.create`), so it is served before the wizard
closes and the closing screen starts from the first ingest; with no
daemon running, the library mounts at the next start.

A command that acts on a library names it with `--library <name>`,
before or after the subcommand, and one that names none is refused
with exit `2` before anything is sent; the examples below write it as
`--library <name>`. Commands about the daemon itself — `status`,
`queue`, `logs`, `quit` — name none, and `doctor` reports on the
library it is given or, given none, on the process alone.

A library whose index profile declares a reranker takes its backend
when it is mounted, and a library that declares none takes nothing.
Libraries declaring the same model share one backend, each reranked to
its own profile's window: the daemon starts the supervised
`llama-server` when the first of them mounts and stops it once the last
is unmounted. That server serves one model at a time, so while it runs
a library declaring another model is refused, naming the libraries that
hold it; unmount those first. With `BOOKRACK_RERANKER_URL` set nothing
is started, and each library checks that the operator's server answers
when it mounts.

`bookrack libraries list` reads the registry file, so it works with no
daemon and always shows every registered library, with a
`mount_at_start` column saying whether a daemon mounts it when it
starts. When a daemon does answer, a `served` column marks the ones it
holds — `yes` — and the ones it keeps a reason for not serving —
`skipped`, whether the start left it out or could not bring it up, an
operator unmounted it, or a mount of it was refused — with each one's
reason and next step listed under the table (`--json` carries the
reason as `unmounted` on the entry). With no daemon the column is
absent rather than empty: nobody was asked, which is not the same
answer as nobody serving them. `bookrack status` reports the same sets
from the other side, with each library's root and the libraries it
does not serve with their reasons. The
`bookrack run` ready output names what was skipped on the lines after
the ready line.

It takes the session lock plus one data-root lock per mounted library
for its lifetime, and they answer different questions. The session lock
under the runtime directory admits one daemon per runtime directory,
and carries the lines other tools read to find the session. The
data-root lock, `<data_root>/.bookrack.lock`, admits one writer per
library: a second daemon — even from a different
`BOOKRACK_RUNTIME_DIR` — skips a library whose root is already held,
lists it as not mounted with the holder in the reason, and serves the
rest, or none.
Offline commands that would destroy data take it too, so `bookrack
libraries remove --purge` refuses a root a daemon is serving rather
than deleting it underneath. A daemon holds the lock on the root of
every library it serves and of no other, so a purge of a served root
always meets a held lock: give that root back with `bookrack
libraries unmount <name>` first, or stop the daemon with `bookrack
quit`. The root is released once
any call still using that library finishes, so a purge racing a long
read may need a second attempt. Read-only commands take neither.

`bookrack quit` stops a running daemon. `bookrack logs` streams or
snapshots its log ring (see [Observability](#observability)).

### A library whose manifest is gone

Every data root carries an identity manifest, `bookrack-library.toml`,
recording the uuid the registry caches for the library. A root that
carries none is judged by what else it holds:

- **Nothing of a library** — no `catalog.db` and no
  `papers_catalog.db` — is what the mount point of a volume that is not
  connected looks like. The library is not served, and the reason says
  to reconnect the volume.
- **The library's data, with the manifest gone** — deleted, or left
  behind by a copy that skipped it. The library is not served, and the
  reason names `bookrack libraries reissue <name>`, which writes the
  manifest back from the registry entry: the uuid it caches, so the
  library keeps its identity, with its kind, description, creation
  time, and index profile. An entry that caches no uuid gets a new one,
  asked first unless `--yes`; a creation time it does not cache is the
  first intake's; a profile it does not cache is read off the stored
  vectors — none when they were built with the default model, else the
  one profile defined on this host that matches them, and a refusal
  naming `--index-profile` when that is not exactly one. Then run
  `bookrack libraries mount <name>`. `reissue` runs with no daemon in
  between, under the root's lock, and refuses a library a running
  daemon serves.
- **The library's data on a root this process cannot write** — a
  read-only snapshot or optical volume — is not refused for its
  identity: no manifest can be put there to check it against.
  `bookrack doctor --library <name>` shows an `identity: unverified`
  row for it.

A library whose vectors were built under an index profile that neither
its manifest nor its registry entry names any more is not served
either: a library with no profile embeds with the default model, and
its vectors say otherwise. The reason names the profile that matches
the vectors, when one does; `bookrack libraries reissue <name>
--index-profile <profile>` names it back, on a root that carries its
manifest too, and only when the vectors match it. Changing the profile
a library runs under is `bookrack index-profile apply`'s.

## Ingesting

`bookrack ingest <path>` submits one or more files (or a directory
with `--recursive`) to the daemon and streams the queue worker's
progress until the batch reaches a terminal state. `bookrack glean
<path>` is the parallel entry point for academic papers, which live in
a second cluster under the same data root. `bookrack ingest --rule
<rule.toml>` submits a book whose text sits in plain-text files; see
[Ingesting text through a rule file](#ingesting-text-through-a-rule-file).

```sh
bookrack --library <name> ingest /path/to/book.epub
bookrack --library <name> ingest --recursive /path/to/books-dir/
bookrack --library <name> glean --recursive /path/to/papers-dir/
```

The command exits `5` when an awaited batch had any `Failed` or
`Cancelled` job, so a script can branch on ingest success; a batch
whose sources all end in `needs_ocr` (see below) is a success and
exits `0`. `--no-wait` returns at queue-ack without awaiting, and so
always exits `0`.

PDFium parses every PDF source, book or paper, inside the process that
ingests it, with no sandbox around it. Advisories still open against
the pinned build are listed under *Known issues* in
[crates/extract/PDFIUM_VERSION.md](../crates/extract/PDFIUM_VERSION.md).
While any is listed there, a crafted PDF can corrupt the ingesting
process's memory, so ingest PDF files only from sources you trust.

### Long ingestions

Ingestion is restartable: when a host suspends mid-run the embedding
step pauses with it and resumes idempotently once the host wakes. The
output is unchanged either way; only the wall-clock includes the time
spent asleep, which makes a run that crossed an idle-sleep window read
as far slower than it really was.

On every desktop platform the default idle-sleep policy will suspend a
backgrounded shell, so the natural unit to wrap is the `bookrack run`
daemon itself.

macOS — `caffeinate` blocks idle sleep without blocking display sleep:

```sh
caffeinate -i ./bookrack run
```

Linux (systemd) — `systemd-inhibit` takes the same lock the desktop
uses for media playback:

```sh
systemd-inhibit --what=idle --why="bookrack" ./bookrack run
```

Windows (PowerShell) — flip the active power scheme's idle-sleep
timeout to zero for the session, then restore it:

```powershell
powercfg /change standby-timeout-ac 0
.\bookrack.exe run
powercfg /change standby-timeout-ac 30   # restore the previous value
```

For an unattended overnight run, prefer a wrapper that runs the restore
step even when the session exits with an error.

A daemon that ingests into a library with a vector index holds more
file descriptors after each book, and gives them back only when it
exits. After a large batch, restart it — `bookrack quit`, then
`bookrack run`. `bookrack status` shows the count against the limit on
its `daemon.fds` row, and its hint turns to the restart once the count
reaches 75% of the limit; `bookrack doctor` warns on its `fd limit` row
at the same point.

### The queue

Ingest work runs through a persistent queue the worker drains on a
fixed tick. `bookrack queue` inspects and steers it:

```sh
bookrack queue list          # jobs plus a per-state count footer
bookrack queue list --state failed      # one state, failures grouped by cause
bookrack queue list --state pending --limit 20
bookrack queue pause         # stop draining without losing the queue
bookrack queue resume
bookrack queue cancel <id>   # cancel by job id, or any unique part of it
bookrack queue clear         # drop every not-yet-running job
bookrack queue retry                    # re-run every failed job
bookrack queue retry --state needs-ocr  # or one state, or --job <id>
bookrack queue wait                     # wait on every pending or running job
bookrack queue wait --job <id>          # or on named jobs, finished ones included
```

`queue retry` leaves a job whose library is not mounted as it is, with
the error it ended on: it lists such jobs under their library with the
mount to run, and `--job` naming one is refused the same way. Mount the
library, then retry again.

Without `--job`, `queue retry` also leaves maintenance jobs — a vector
reset, a removal, and the other operations on a library's derived
layers — as they are, and lists them apart. Retry one by its id; it
runs again without asking for the confirmation it took when it was
queued. A maintenance job the daemon was running when it stopped is
failed at the next start rather than run again, and its hint names the
command that finishes the work.

`queue wait` reads the queue once, when it attaches, and refuses up
front when a selected job is pending on a paused queue or the daemon has
no queue worker; `ingest` and `glean` make the same
read, and the same refusal, once they have submitted. A refused wait
still prints what the read showed: the jobs that had ended, and the rest
by id. After that the wait follows the event stream, and whatever the
stream does not tell it — a pause, a `queue cancel` or `queue clear`, a
completion dropped because the client or the daemon fell behind — it
learns by reading the queue again: about a minute after the last event
about one of its jobs, at once when the stream reports it dropped
events, and at once when the daemon reports itself degraded, as it does
when the worker pauses the queue after a process-level failure. A job
that ended meanwhile is counted as it ended; a queue found paused with
jobs still pending ends the wait with exit `2` and the report so far.
A job that another client retries while the wait is attaching may be
reported with the outcome of its previous run. Once a job has finished,
running `queue wait --job <id>` again reads its outcome straight from the
queue; a job still pending on a paused queue is refused again until
`queue resume`.

### Scans waiting for text

A scan whose PDF carries no usable text layer is not a failure: the
extract stage records it as a `needs_ocr` intake anchor — its bytes,
a best-effort page count, and the rejection reason — rather than
dropping the job. `bookrack find --scope book --awaiting-text` lists
every scan the library still holds no text for, with its page count
and the reason its text layer was rejected; under `--json` each row
carries an `awaiting_text` object (`source_path` / `stored_path` /
`original_path` / `sha256` / `pages` / `reason`).

bookrack stays engine-agnostic: run any OCR tool over a listed source,
describe its output in a rule file (next section), and bring the text
in with `--source` naming the scan.

```sh
bookrack --library <name> find --scope book --awaiting-text
# ...run an OCR engine over each listed source...
bookrack ingest --rule <rule.toml> --dry-run
bookrack --library <name> ingest --rule <rule.toml> --source <scan.pdf>
```

`--source` takes the scan PDF itself, at any path that holds the same
bytes the library registered. A PDF the library does not hold, or holds
as anything but a scan waiting for text, is refused before a job is
queued: ingest the PDF first, or leave `--source` off for text that
derives from no scan.

The text is ingested as a book of its own, recorded as derived from the
scan. The scan's row stays `needs_ocr` and leaves the
`--awaiting-text` list; `bookrack find --scope book --status needs_ocr`
lists every scan, with and without text.

With `--source`, each unit of the rule stands for one page of the PDF,
so the rule has to number its units: `units.by = "file"` numbers a
unit from its file name and `units.by = "marker"` from the marker's
`sheet` group, while `units.by = "whole"` cannot. The job fails when a
page of the PDF has no unit; `--allow-partial` accepts the text with
pages missing and records the pages it covers. A unit numbered past the
last page of the PDF fails the job either way.

### Ingesting text through a rule file

`bookrack ingest --rule <rule.toml>` ingests one book whose text sits in
plain-text files: the pages an OCR engine wrote, one file per chapter,
or a single file with page markers. The rule file is TOML. It names the
member files, says how they are cut into units — the pages or chapters
a citation counts — and where headings come from. Member patterns
resolve against the directory holding the rule file, so a rule is kept
beside the text it describes.

```toml
schema = 1

[members]
include = ["pages/*.md"]

[units]
by = "file"

[structure]
unit_titles = "none"

[biblio]
title = "An Example Title"
authors = ["A. N. Author"]
language = "en"

[provenance]
text_layer = "doubtful"
```

| Key | Values | Default |
|---|---|---|
| `schema` | `1` | required |
| `kind` | `"book"`; `"reference"` is refused at submission | `"book"` |
| `members.include` | patterns a member's path matches one of | required |
| `members.exclude` | patterns that keep a matching file out | none |
| `members.order` | `"natural"` (digit runs compare by value), `"name"` (bytewise), `"explicit"` | `"natural"` |
| `members.explicit` | the members in order, for `order = "explicit"`; a file the patterns match and the list omits is an error | none |
| `members.frontmatter` | `"first"`, `"each"`, `"none"`: which members open with a `---` front-matter block to drop | `"none"` |
| `units.by` | `"file"` (each member is a unit), `"marker"` (a line matching `units.marker` opens a unit), `"whole"` (all members are one unit) | required |
| `units.marker` | a regular expression; its named groups `label` and `sheet` give the unit's page label and number | required with `by = "marker"` |
| `blocks.split` | `"blank-line"` (lines between blank lines join into one paragraph), `"line"` (every line is a paragraph) | `"blank-line"` |
| `structure.unit_titles` | `"first-line"`, `"filename"` (only with `by = "file"`), `"none"` | `"first-line"` |
| `structure.unit_levels` | `[{ regex, depth }]` matched against a unit's title: the first match sets its depth, and a `label` group replaces its text | every title at depth 0 |
| `structure.headings` | `"builtin"` (the built-in chapter and volume markers), `"patterns"`, `"none"`: headings inside a unit | `"builtin"` |
| `structure.patterns` | `[{ regex, depth }]` for `headings = "patterns"`; a `label` group is the heading text | none |
| `structure.match` | `"trimmed"`, `"raw"` (leading whitespace kept): the form of a line the heading patterns see | `"trimmed"` |
| `biblio.*` | `title`, `subtitle`, `authors` (a list), `publisher`, `year` (an integer), `isbn`, `series`, `language` | unset |
| `provenance.text_layer` | `"born-digital"`, `"doubtful"` for recognised text that may carry recognition errors | `"born-digital"` |
| `completeness.number` | a regular expression whose `n` group reads a unit's number | `^(?P<n>\d+)` |
| `completeness.expect` | `"contiguous"`, `"none"`: whether the numbers are checked for gaps, repeats, and steps backwards | `"contiguous"` |
| `completeness.fail_on_gap` | `true` fails the job on a finding; `false` records it | `false` |

A key outside this table is an error, as is a pattern that does not
compile; the refusal names the key and its line. In a member pattern
`*` matches within one directory level, `?` one character, `[...]` a
character class, and `**/` any number of directories. Members are
decoded as a plain-text source file is.

Under `by = "marker"` every line of text sits below a marker line: text
ahead of the first marker fails the job. A single-file OCR product that
opens each page with a comment line reads as:

```toml
[units]
by = "marker"
marker = '^<!-- page (?P<label>\S*) \(sheet (?P<sheet>\d+)\) -->$'
```

`--dry-run` previews a rule in the calling process: it needs no daemon
and no library, queues and writes nothing, and reports the units and
their numbering, the title, the counts of blocks, table-of-contents
entries and chunks, and the audit verdict the book would receive. It
takes none of `--source`, `--allow-partial`,
`--force`, `--priority`, or `--no-wait`. Without `--dry-run` the rule
file is checked when it is submitted — it parses, and it matches at
least one member — and a rule that fails is refused with exit `2` and
nothing queued. What only reading the members can tell fails the job
instead, with the reason and a hint on the job's row in `bookrack queue
list --state failed`.

A book ingested through a rule is listed with `format` `rule-text`
(`bookrack find --scope book --format rule-text`). Its source is the
rule file — `bookrack show <id> --json` carries the full path as
`source_path` — and its page count is the number of units.

Submitting the same rule again is judged by what it would produce. The
book's identity is its text: the same members reached through a rule
whose only changes are comments and whitespace are skipped as already
in the catalog. A rule changed in a way that alters the result — a
heading pattern, the unit boundaries — runs the pipeline again on the
same book id, and one changed in a way that does not only has its
recorded fingerprint advanced. Members whose text changed are a
different source and register as a new book; the earlier one stays
until it is removed.

## Naming an item

Books and papers are two pipelines with two catalogs, and each numbers
its intakes from one independently. `101` therefore names one book and
one paper, and nothing in the number says which is meant. A command
that already fixes the pipeline resolves that for you, which is why a
bare id works there and has always worked: everything under `bookrack
papers` reads the paper catalog, and the unprefixed write commands —
`metadata`, `remove` — read the book catalog.

An id can also be written with the pipeline in front of it:

```sh
bookrack --library <name> papers show paper:101
bookrack --library <name> papers metadata set paper:101 --field title --value "..."
bookrack --library <name> metadata set book:12 --field title --value "..."
bookrack --library <name> remove book:12
```

Both forms mean the same thing, and every command that takes an intake
id takes either. The prefixed form is what a listing prints, so an id
copied out of one command can be pasted into the next without editing.

The prefix must agree with the catalog the command reads. `bookrack
papers show book:12` names the other catalog, so it is refused while
arguments are being read — before anything is looked up or written —
and exits `2`:

```console
$ bookrack papers show book:12
error: invalid value 'book:12' for '<INTAKE_ID>': "book:12" names the
book catalog, and this command reads the paper catalog. Pass it as
`paper:12`, drop the prefix, or read the item you named with `bookrack
show book:12 --library <name>`.
```

Refusing it is the point: the number is a valid paper id too, so
accepting it would act on a paper the operator never named. The book
side refuses `paper:101` the same way, and for the same reason.

### Reading one item by its id

A typed id needs no namespace to resolve it, so there is a verb that
takes one directly:

```sh
bookrack --library <name> show book:12
bookrack --library <name> show paper:101
bookrack --library <name> show 'reference:names/Ashgrove, Wren'
```

`bookrack show paper:101` and `bookrack papers show 101` are the same
read; both stay. Under the card is the library the record came from,
the one `--library` named.

A keyed `reference:` id reads one entry of a reference book: the key
is everything after the first `/`, tried as written and then in its
latin form (lower case, letters and digits only), so a headword as it
appears in the book finds the entry stored under its normalised key.
The card then carries a `matched as` row with the key that matched,
and a `redirected from` row when the entry was reached through a
redirect. The read is the control plane's `reference.lookup`, the same
call the MCP tool of that name makes.

An id the library does not hold exits `2` with a three-part message
that names the id, the library and the listing command for the kind;
nothing is printed to stdout, in `--json` and `--quiet` as well.

`--json` prints the response as it came off the control plane, and
`--quiet` prints nothing; both skip the card and its library line.

A `reference:` id without a key names a whole reference book, which
`show` does not read: the verb reads one item, and a reference book's
card belongs to the reference query model. The refusal names the keyed
form and `bookrack distill list`, which lists the reference books.

### Browsing and searching both catalogs

Three verbs read across the pipelines rather than within one:

```sh
bookrack --library <name> list
bookrack --library <name> find "Sample Title"
bookrack --library <name> search "a sample phrase"
```

Each takes `--scope`, one of `book`, `paper`, or `all`; `all` is the
default, because reading across the pipelines is what these verbs are
for. The per-pipeline namespaces stay: `bookrack papers list` is
`bookrack list --scope paper`.

`list` and `find` page each side separately, so `--limit` and
`--offset` apply per side and `--scope all` can return up to twice the
limit. Each side reports its own total. `search` has no paging: one
method ranks both corpora against the same query and `--top-k` is the
whole result set.

Filters on `find` divide in two. The shared ones — `--title`,
`--contributor`, `--contributor-role`, `--language`, `--status` — name
a column both catalogs carry; the title is also taken as the one
positional argument, so `find "Sample Title"` is
`find --title "Sample Title"`, and passing both is refused. The
side-specific ones name a column only one has: `--format` on the book
side, `--year` / `--venue` / `--doi` on the paper side. Each of those
requires `--scope`, and a scope that reaches the other side is refused
before anything is sent:

```console
$ bookrack find --year 2020 --scope all
bookrack: --year filters the paper side only
  The paper catalog carries this column and the other one has no equivalent, so the filter has nothing to match on the side this scope also reaches.
  hint: Pass --scope paper to filter on it.
```

`--status` is shared but its vocabulary is not: each catalog enforces
its own, so a status only one side knows is refused by that side.

Under the rows is the library they came from, on the same rule the
single-item card follows. `--json` carries it too, but the payload is
assembled by the command rather than forwarded: `items` holds the rows
of every side that was read, each naming its own `kind` and carrying
the id that addresses it, and `list` / `find` add a `pages` block with
each side's own total. It is not the response of any one control-plane
method — read [control-plane.md](control-plane.md) for those.

One consequence worth knowing: a `--scope all` search is not recorded
in the retrieval sidecar, so it does not appear in `bookrack retrieval
list`. Its results span two corpora and no single corpus fingerprint
describes them. A single-sided search is recorded as usual.

## The status card

```sh
bookrack status
```

One no-argument call answers "is a daemon running, which libraries
does it serve, is it busy". With a live daemon it renders a single card
in three sections — `daemon.*` (version, pid, uptime, state, MCP and
control endpoints, open file descriptors against the limit), `library.*`
(each served library with its root),
`queue.*` (pending,
running, worker) — and a hint pointing at `bookrack doctor` for the
health probes the card deliberately skips (embedder and reranker
reachability involve network round-trips; status stays fast). The rows
come from the daemon over RPC, so they name what is actually served,
not what a lock file once recorded. The card is about the daemon, not
about any one library: `bookrack libraries info --name <name>` reports
one library's chunk and book counts, disk use, and stores. A daemon
serving no library shows `library.served` as `(none)`, and the hint
says how to register a library and mount it. When the daemon does not
serve a registered library — the start left it out or could not bring
it up, an operator unmounted it, or a mount of it was refused — the
card carries a `library.unmounted` section, one line per such library
with its root and the reason, and the hint names the `libraries mount`
command, which serves the library or answers with what to repair first.
A library removed from the registry while the daemon runs drops out of
the section. A daemon too old to report the served set gets a card
without the `library` section, and a hint naming both versions. When
the open descriptors reach 75% of the limit, the `daemon.fds` row says
so and the hint asks for a restart (see *Long ingestions*).

The short card reads the registry in the daemon's place: the
`registry.registered` row counts the registered libraries and
`registry.mount_at_start` those a daemon mounts when it starts, both `0`
when no registry is set. A registry file that exists but could not be
read reads `(unreadable: …)` — reported in the section rather than as a
failure, since the card's own question was answered — and `--json`
carries it as `{"error": "…"}`.

The card distinguishes four verdicts:

| Verdict | How it is decided | Output | Exit |
| --- | --- | --- | --- |
| running | session lock held, control plane answers the probe | full card | 0 |
| not running | no lock, or a leftover lock nobody holds | short card pointing at `bookrack run`, with the registry's counts | 0 |
| stale | lock held, the daemon it records does not answer the probe | error naming the recorded pid, with the steps to find the holder | 3 |
| unprobeable | lock held but records no control socket | short card with the recorded pid | 0 |

"Not running" is an answer, not an error, so it exits 0; a daemon
killed outright releases its flock and lands here, no cleanup needed.
"Stale" means a process still holds the flock but the control plane
the lock records has not answered — the same exit-3 contract as
`bookrack run` against a stale lock. That daemon may still be starting,
so the first step is to retry in a moment. Otherwise `lsof <lock>`
lists the processes that have the lock file open, and the holder is
among them: check a candidate with `ps`, then resume or end it if it
is a bookrack daemon, or stop it if it is something else. Nothing
listed means the holder has already exited and the lock is released;
retry. The lock is released when its holder exits, never by deleting
the file: a held lock stays held when its file is unlinked, and the
next daemon then locks a new file and runs beside the holder.
"Unprobeable" means the lock names no control
address (a daemon started without a control listener, or a hand-edited
lock): the probe made no verdict that the daemon is dead, so status
does not either — but note that under `--quiet`, where the exit code
is the whole answer, this state is indistinguishable from a healthy
daemon; scripts that must tell them apart should parse `--json`
output, where an unreachable control plane surfaces as
`daemon.control: null`.

Other exits follow the standard buckets in
[control-plane.md](control-plane.md): 2 when the invocation carries
`--library` — the card is about the daemon and takes no library, so
any name is refused — or when the daemon exits in the race between
the probe and the connect; RPC failures map to 1 / 2 / 4 as everywhere
else.

`--json` prints the same card as one JSON object
(`{ "daemon": …, "library": …, "queue": … }`); the short cards are
valid JSON objects too, with `daemon.running` saying which shape you
got. `--quiet` prints nothing and lets the exit code answer.

## Health and diagnostics

```sh
bookrack doctor
```

A one-screen health check: the data root resolves, every store under it
is accounted for, PDFium is on disk, the file-descriptor limit is
sufficient — and, when a running daemon answers, how much of it the
daemon already holds — the Ollama daemon is reachable, the embed model is pulled,
each registry entry agrees with its on-disk identity manifest, and each
library's referenced index profile is coherent with its built index
stamps.

The data root, everything under it, the embed model, and the reranker
rows are about one library: the one `--library` names. With no
library named, the report leaves those rows out and covers the
process and the registry alone. The Ollama row then
says only whether the address answers, and one that does not is a
`WARN`, since nothing embeds until a library is served. Such a report
exits `0` unless a process row fails.

The store rows cover the whole data root — the book catalog, corpus and
vector store, the three paper stores, the reference store, and the
directory a schema migration backs databases up into. A store a library
does not use is reported present-and-absent rather than warned about:
`OK` with a note saying it was looked for and is legitimately missing,
which is a different answer from a store nobody checked. A pipeline
whose content is ingested but whose vector index is missing is a `WARN`
— that content answers no search. A store that is there is opened
through its read-only door, so one written by a newer binary or
corrupted is a `FAIL` naming the reason rather than an `OK` naming its
path; those doors take no write lock and materialise nothing, so the
check is safe beside a running daemon. What a store *holds* — intake
counts, missing files, drift against a rebuild — is `bookrack verify`
and, on a running daemon, `bookrack status`. `verify` covers the book
and paper pipelines and `reference.db`, and judges what it finds: on
either pipeline, a store that does not verify or cannot be read, one
store missing beside the other, an intake whose file is gone, or
derived data whose intake is gone exits `1`, as does a `reference.db`
that does not open at this build's schema version; an uninitialised
root, a pipeline the library never used, or a library that never built
its vector index exits `0` (the table is in
`docs/control-plane.md`, under `verify.run`). One more row covers what
those cannot:
free space on the volume holding the data root, warned on below the floor
`bookrack config fixed` reports, since a store that exists is not the same
as a store that can grow.

The `orphaned data` row is the one place the report looks at what a
store holds: it reads `verify`'s lists of derived data whose intake row
is gone — corpus
partitions, pipeline-state rows, and envelopes, on either pipeline. A
removal that ran alongside an ingest of the same item could leave
them; every store holding them opens, no listing shows them, and no
removal reaches them, so no other row reports them. Any of them is a
`WARN` naming the side, the kind, and the intake ids; no command
removes them yet. A check that could not run is a `WARN` with its
reason, and one that ran only in part because a store did not open
says so beside that store's own row.

The `pipeline runs` row covers the registry's open rows — the ones
still reading `running`. A command that dies between registering a run
and closing it leaves a row that looks exactly like a run in flight
and that nothing else ever revisits. To tell the two apart, an open run
holds a lock file under `<data_root>/.run-locks/` for as long as its
process lives; the operating system releases it however the process
ends, so the row reports three cases: a run still owned by a live
process, one whose record is there and unheld — abandoned, and the only
case that warns — and one carrying no record at all, which is reported
but never acted on, since nothing proves its owner is gone. Runs opened
by an earlier version have no record and fall in that third case.

The registry sections need a readable registry: when one is
configured but cannot be read, they report that as a row apiece instead
of dropping out of the report. A registry that does not exist yet, or
lists no library, is one `OK` row saying so and naming `bookrack init`.
When the effective profile enables a reranker, three more rows cover
its backend: the `llama-server`
binary, the reranker model, and whichever server is serving; a report
the daemon answers names the supervised server serving that library's
model. A last row
covers the MCP endpoint itself: it sends a real `initialize` at the
address and checks that bookrack is what answers, so a port taken over
by another service is reported rather than assumed healthy. With a
daemon running the row is about the address that daemon bound; with
none running it is about the configured address, and a free one is
`OK`.

Which of those two the report is comes from the first row. A daemon
answering `doctor.gather` names the control socket it answered on; a
report gathered in-process says so, and warns when a daemon holds the
session lock but did not answer — that fallback is what silently
produces the thinner report. Two further rows cover what belongs to the
daemon rather than to a library: its state directory and the queue
snapshot inside it, whose parse failure is a `FAIL`, since the daemon
reads the same file at start-up and refuses to come up on it.

Each row is
`OK`, `WARN`, or `FAIL`; any `FAIL` exits non-zero so a script can branch
on it. Pass `--json` for a machine-readable report suitable for a bug
attachment.

The native components a doctor row may report missing are installed
by `bookrack setup`, which needs no library and no daemon:

- `bookrack setup` lists each component and whether it is installed.
- `bookrack setup pdfium` downloads the pinned PDFium build, verifies
  its SHA-256, and unpacks it into the per-user managed directory the
  loader searches. A library already there is left alone and nothing is
  downloaded. `--from <ARCHIVE>` installs from a copy of the pinned
  release archive on this machine instead, for a host with no network;
  the archive passes the same checksum, and one that fails it is
  refused with nothing written.
- `bookrack setup reranker` does the same for the pinned reranker
  artifacts — the `llama-server` binary and the cross-encoder model —
  which only a profile with a reranker stage needs. The model alone is
  a ~610 MiB download; the row that asks for it names the size, and
  `bookrack config fixed` reports the free-space floor the disk row
  warns under.

Each component is looked for in two places, in this order, and
nowhere else:

1. The directory holding the `bookrack` executable. A release archive
   ships the PDFium library there.
2. The per-user managed directory `setup` installs into, under the
   platform data directory. It is one directory per pinned build —
   `bookrack/pdfium/<release tag>/` for PDFium and
   `bookrack/llama-server/<tag>/` for llama-server — so two bookrack
   builds on one machine each find the build they bind, and an upgrade
   installs beside the previous copy instead of replacing it.

The reranker model has only the second stop, `bookrack/models/`: model
weights do not ship in release archives. No environment variable
redirects any of the three searches. `bookrack config effective` shows
where each component was found and every place that was checked.

`doctor --install-pdfium` and `doctor --install-reranker` still run the
same installs before the report and print a deprecation warning; they
go in the next minor release.

Two maintenance flags cover one-off repairs on the library `--library`
names — one naming none is refused before anything runs; `--dry-run`
computes either one's plan without touching disk:

- `bookrack --library <name> doctor --rename-envelopes` migrates
  envelope files from older libraries into the kind-prefixed filename
  layout. A legacy file whose new name is already taken is left beside
  the file holding it and reported as skipped; nothing is overwritten.
- `bookrack --library <name> doctor --close-abandoned-runs` closes
  registry rows left at `running` by a command whose process died,
  stamping each
  `abandoned`. See the `pipeline runs` row below for how a run's owner
  is judged; only rows proven ownerless are touched. A catalog the
  pass cannot read — behind this build, newer than it, or damaged — is
  listed on an `UNREAD` line with the reason and left as it is, and
  the command exits `1`: none of that catalog's runs were judged.

Both write into the library directly, so both are refused while a
daemon is serving the library — stop it with `bookrack quit` first.

When something is broken, `bookrack diagnose` bundles crash reports,
recent logs, scrubbed snapshots of the book and paper stores, a
summary of the reference store, and the daemon's queue document into
a `.tar.gz` for issue attachments. The scrubber removes local paths and book titles;
`--no-scrub` keeps them verbatim for a bundle kept locally.

A redaction whose input the host does not expose is reported rather
than skipped quietly: the command warns on stderr, and the bundle's
`manifest.json` lists the shortfall under `scrub_gaps` next to
`scrubbed`. There are two cases, and both leave home paths outside the
generic user-root patterns unredacted. A host that exposes no home
directory at all — neither `HOME` nor the platform lookup — reports
`home_dir`. A `HOME` that names a directory this machine does not have
reports `home_dir_unverified`: the redaction ran, against a prefix
nothing lives under, and `HOME` is writable by anything that can start
the process, a `.env` above the working directory included. Fix either
by correcting `HOME` and running again, or read the bundle before
attaching it.

A file the bundle could not copy verbatim is reported the same way.
One damaged log or crash report costs that file, not the run, and the
section it belongs to gains a `read-notes.json` listing what happened
to it: `lossy-utf8` means the file is in the bundle but held bytes
that are not valid UTF-8, which read back as `U+FFFD`; `unreadable`
and `unwritable` mean it is not in the bundle at all. A section with
nothing to report writes no such file, so the bundle only carries the
notes when there is something to know.

## Observability

`bookrack logs` reads the daemon's log stream: `--follow` (the default
with no other flag) subscribes to the live broadcast, `--tail N`
snapshots the last N events and exits, and `--level` drops everything
below a severity. `--json` emits newline-delimited `LogEvent` records.

`bookrack runs` reports the pipeline-run registry — one row per
top-level command that drives a pipeline over a set of items, grouped
with the audit rows it wrote:

```sh
bookrack --library <name> runs list [--last N] [--command <name>]
bookrack --library <name> runs show <run-id>  # profiles, verdict / flag / coverage histograms
```

Everything `runs show` prints below the header is the rollup the run
materialised when it closed, the `profiles:` section included. The
audit tables themselves hold one row per item, rewritten by whichever
run judges the item last, so a live count would drift after a
`glean --force` or a per-item re-audit; the snapshot does not. A run
closed by a binary older than catalog v17 has no profile snapshot, and
for it the section is counted live and headed
`profiles (counted now, not at run close)` with a note that the
numbers need not add up to `n_books` / `n_papers`.

The registered command names are `ingest`, `distill_build`,
`distill_dryrun`, `glean`, and the whole-library maintenance passes
`reembed`, `reset`, `papers_reembed`, and `papers_reset`; any of them
is a valid `--command` filter. A re-embed whose plan selects no item
registers nothing. The passes write no audit rows, so
`runs show` renders them without the histograms. Of the previews only
`distill_dryrun` registers: it writes the same `book_distill_audit`
rows a build would, so its `runs show` carries the histograms of a
build that never touched `reference.db`. `bookrack dryrun` and
`bookrack papers dryrun` write their report to disk and register
nothing; rows an older build registered under `dryrun` and
`papers_dryrun` remain, and `--command` still selects them.

A run still reading `running` whose owning process is gone prints its
status as `abandoned?` — the question mark marks the column as this
command's reading of the run's liveness record rather than what the
database stores, and the table's footer names the repair that resolves
it. Per-item verbs such
as `metadata reaudit` are deliberately not registered — they
recompute one intake's rollup, and their trail lives on the
`item_pipeline_audit` chain instead.

`bookrack retrieval` inspects the `retrieval_calls` sidecar — one row
per single-store search invocation, stamped with the 16-hex corpus
fingerprint that served it and its per-hit detail:

```sh
bookrack --library <name> retrieval list [--last N] [--corpus-fingerprint <hex>]
bookrack --library <name> retrieval show <call-id>
```
