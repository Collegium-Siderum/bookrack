# Configuring bookrack

How bookrack decides which library to serve, where its data root is,
and what knobs govern embedding, search, and the metadata audit. For
running a library day to day see [operating.md](operating.md); the
authoritative, commented list of every environment variable is
[`.env.example`](../.env.example).

## Data-root resolution order

bookrack chooses its data root from six sources on two levels. An
**explicit target** (1–4) names a root or a library outright; a
**default pointer** (5–6) is what a registry supplies when nothing was
named. Any explicit target beats any default pointer; within a level,
the order below settles ties. Highest first:

1. `--data-dir <path>` flag
2. `--library <name>` flag (looked up in the registry named by
   `BOOKRACK_REGISTRY`)
3. `BOOKRACK_DATA_DIR` environment variable
4. A `bookrack-data/` directory next to the running binary (the
   portable layout)
5. The `default` entry of the registry named by `BOOKRACK_REGISTRY`
6. The `default` entry of the platform-default registry at
   `<config_dir>/bookrack/registry.toml` — **only when
   `BOOKRACK_REGISTRY` is unset or blank**; a variable that names a
   registry makes that registry the only one consulted, and this rung
   is not reached. `<config_dir>` is:

   | Platform | `<config_dir>` |
   | --- | --- |
   | macOS | `~/Library/Application Support` |
   | Linux | `$XDG_CONFIG_HOME`, or `~/.config` if unset |
   | Windows | `%APPDATA%` (the Roaming AppData directory) |

`bookrack init` writes step 6's registry file by default, and so does
a daemon brought up on a path-class root that carries an identity
manifest the registry does not know (see the registry section below).
When a path-class source (1, 3, or 4) wins while a registry `default`
is also set, `bookrack doctor` and the `library.info` method state both facts —
which source selected the root, and where the registry default
points — so a default that did not decide the root is visible rather
than silently passed over. It is a statement, not a verdict: on a
daemon serving the registry, an unnamed call still reaches that
default while it is mounted (see [operating.md](operating.md)). A
`default` naming no registered library still counts as declared: an
unnamed call is then refused with the mounted names and `--library` in
the reply, rather than routed to another library.

A path-class root whose manifest identity the registry records at
another path is claimed by no name: it is one library in two places,
and `bookrack doctor` shows it as unregistered rather than under the
recorded entry. `bookrack run` refuses such a root and names both
paths. `libraries add <name> <path>` re-registers a library that
moved; `--new-uuid` gives a copy an identity of its own.

A registry that cannot be read is fatal only to a resolution that
needed it. A root fixed by `--data-dir`, `BOOKRACK_DATA_DIR`, or the
portable layout never consults the registry, so an unreadable or
malformed one does not veto it: the resolution succeeds and the
annotations that would have come from the registry — the registry
default the selection passed over, the library name claimed for a
path-class root — are simply absent. A selection that does need the
registry (`--library`, or
falling through to a `default`) still fails, and it fails naming the
registry rather than reporting that no library is configured.

## Selecting a library on a running daemon

The order above chooses a data root for a command that resolves one
itself. A command that routes through a running daemon does not: the
daemon already serves its libraries, and what travels with the call is
a library *name*.

- `--library <name>` travels as itself. A daemon mounts every
  registered library it could bring up, so any served one is reachable;
  a name the registry does not hold is refused by the daemon as caller
  input, and one bring-up skipped is refused with the reason and the
  `libraries mount` command that brings it in once repaired.
- `--data-dir <path>` and `BOOKRACK_DATA_DIR` name a place on disk,
  which is not a name a daemon can be asked for, so the registry
  translates: the entry whose manifest identity matches the root wins,
  then the entry whose path matches.
- A root **no entry claims** has no registry name. The daemon is asked
  which roots it serves; if that root is among them, the call goes out
  under the name the daemon serves it as — `default` for the root a
  daemon came up on by path — and lands there even when a registered
  library is mounted beside it. If the daemon serves something else,
  the command is refused and names both roots. A root the daemon came
  up on stays the subject of `bookrack status` when selected this way:
  the card is not refused as it would be for `--library`.
- A root whose manifest identity belongs to an entry pointing
  **somewhere else** is refused without asking any daemon: two
  directories claim one library, and acting on either answers for the
  other.

An unreadable registry therefore does veto a routed command that
selected by path, where it does not veto the same path on a local one.

## The library registry

The registry maps short names to data roots and records the machine's
`default`. Its entries are metadata-bearing tables — `data_dir`,
`kind`, `description`, `index_profile`, `uuid`, `created_at` — and the
legacy bare-path form (`name = "/path"`) stays permanently readable; a
write rewrites the file into the table form atomically. Entries record
absolute roots: a relative path given to a registry verb, or to
`--data-dir`, is resolved against the working directory at the time it
is written, never when it is read back. Every data root
also carries a self-describing `bookrack-library.toml` manifest naming
its stable identity and the index profile it runs under, so the registry
is a regenerable cache over the manifests rather than the sole record of
either. Editing an entry's `index_profile` by hand therefore accomplishes
nothing durable: the manifest outranks it, and `doctor` reports the
difference as drift.

An entry that caches a `uuid` is served only from a root whose manifest
carries that uuid. A root with no manifest — which is what an empty
mount point looks like while its volume is not connected — is refused
at bring-up and by `libraries mount`, with the hint to reconnect the
volume first or, if the library really moved, to register it where it
now is; a manifest recording another uuid is refused naming both. A
refused root is left as it was found. An entry with no cached uuid (a
read-only root registered without a manifest) is served as before, and
`doctor` reports the gap.

The commands that write to a library without a daemon — `distill
build`, `index-profile apply`, `libraries config` with an edit, the
`doctor` repairs, and `libraries remove --purge` — refuse the same roots
the same way, before they read or write anything there, with a hint
that ends in running the command again. A root given by path is
checked against the entry registered at that path.

Every registry verb resolves locally with no running daemon, so it
works during a fresh install or a recovery:

```sh
bookrack libraries list                       # entries, marking the default
bookrack libraries info [--name <name>]        # per-library status card
bookrack libraries default <name>              # persist the default pointer
bookrack libraries add <name> <path>           # register a root under a name
bookrack libraries register <path>             # name taken from the manifest
bookrack libraries remove <name> [--purge]     # forget an entry (data kept)
bookrack libraries detect <path>               # is this path a data root?
bookrack libraries scan <parent> | --volumes   # find data roots to register
bookrack libraries config <name> [KEY=VALUE]   # read or edit config.toml
bookrack libraries fork <name> --data-dir <p>  # clone into a sibling library
```

`add` and `register` write an identity manifest to a root that lacks
one (previewed and confirmed first, unless `--yes`); `--new-uuid`
re-mints the identity so a copied root registers as a distinct library.
When the registry records no `default`, the entry they write becomes
it, and the command says so. `remove` never deletes data unless
`--purge` is given, which is gated on a detect verdict and a typed
confirmation. `scan --register` brings every confirmed root it finds
into the registry — turning `scan --volumes --register` into a
one-command rebuild after a reinstall. It records entries only: the
`default` pointer is left for `libraries default`, as it is by every
write that merely refreshes an entry (`index-profile apply`,
`libraries config`). On a running daemon the pointer routes an unnamed
call only while the library it names is mounted; with no pointer, the
only mounted library takes the call, and with several the call is
refused until one is named.

The daemon is a registry writer too. `bookrack run` on a path-class
root (`--data-dir`, `BOOKRACK_DATA_DIR`, the portable layout) that
carries an identity manifest the registry does not know registers it
under the manifest's name before deciding what to serve, so the daemon
comes up serving the whole registry exactly as it would had
`libraries add` run first; the `default` pointer is not touched, so an
unnamed call still reaches whatever it pointed at. A root without a
manifest, a manifest that cannot be read, or a manifest name another
root already holds leaves the registry alone and the daemon serves
that root by itself, saying why in its log. `bookrack status` reports
what a session registered on a `registered_at_startup` row, and
`daemon.status` carries it as `auto_registered`.

## Per-library settings: `config.toml`

`libraries config` edits this file for one library. To see what all
the layers together produce — this file, the environment, `.env`, the
manifest, the registry, and the built-in defaults — use
`bookrack config effective`, which reports the value each knob
resolves to and the layer it came from.

The file holds the preferences that travel with the library, and
resolves `<data_root>/config.toml > hardcoded default`. No environment
variable overrides it: what a process was started under describes the
machine, not the library. The file accepts these keys:

```toml
[search]
top_k          = 5      # passages a query returns
weak_threshold = 0.5    # cosine distance at or above which a hit is
                        # weak; `retrieval show` flags a call whose every
                        # recorded hit sits there
```

Every field is optional. Edit the file by hand, or through the offline
`bookrack libraries config <name> KEY=VALUE ...` verb (with `--unset
KEY` to clear one); the keys are spelled `search.top_k` and
`search.weak_threshold`. An edit does not reach a running daemon until
it re-opens the library.

Where the backends are and how they are run is the machine's, set in
the daemon's environment: `BOOKRACK_OLLAMA_URL` for the Ollama
endpoint, `BOOKRACK_RERANKER_URL` for an operator-run rerank server,
and `BOOKRACK_RERANKER_CTX` / `BOOKRACK_RERANKER_THREADS` for the one
the daemon supervises. A library's embed model is neither: it is the
index profile's fact, and nothing overrides it.

`index_profile` is accepted by the same verb, but written to the
library's manifest rather than to this file, because it is a property of
the library rather than of this machine. See [Retrieval
profiles](#retrieval-profiles-index-profile).

Eight keys are **retired**. Two belong to the library but live
elsewhere: `embed_model` is declared by the library's index profile,
and `index_profile` as a *file* field is superseded by the manifest. Two
belong to the process: `mcp_addr` and `log_directive` are resolved
before any data root is known, and their homes are `BOOKRACK_MCP_ADDR`
(or `bookrack run --mcp-addr`) and `BOOKRACK_LOG` /
`BOOKRACK_LOG_CONSOLE`. Four belong to the machine: `ollama_url`,
`reranker.url`, `reranker.ctx`, and `reranker.threads` describe the
backends a daemon reaches, and are set through the four variables named
above.

A file still carrying any of the eight still loads: the key resolves to
nothing, and is reported instead of refused. So is a key this build does
not know — one another build wrote, or a typo. The file belongs to the
library, and every build that opens the library has to be able to read
it. `bookrack doctor` shows the ignored keys in its `config.toml` row,
`bookrack config effective` lists them under `config_notices`, and
`libraries config <name>` annotates each as it prints the file.
`libraries config <name> --unset <key>` deletes a retired key; an
unknown one is edited out by
hand, since the verb refuses to write or delete a key it does not know.
A known key holding a value of the wrong type is still an error.

A retired `ollama_url` or `reranker.url` is weighed against the endpoint
the daemon resolved. Naming the same one, it is a line to delete and the
`config.toml` row stays `OK`; naming another, the row warns and states
both, because the library used to reach a different backend than the
one now in use. See
[Declaring the embed model through an index
profile](UPGRADE.md#declaring-the-embed-model-through-an-index-profile)
and [Retiring the process-level keys from
`config.toml`](UPGRADE.md#retiring-the-process-level-keys-from-configtoml).

## Environment knobs

`bookrack config effective` reports what every knob below actually
resolves to on this machine, which layer supplied it, and — for the
knobs nothing is set for — every layer each one *can* be set at. It
needs no daemon and works when the data root does not resolve, so it
is also the surface for diagnosing a root that will not open: the
report is printed with the failure at its head, and the command exits
`2`. With no library named and nothing selecting one, nothing has
failed: the `data_dir` row has no value and the note `no library
named`, and the command exits `0`.

A running daemon resolved its configuration when it started, from the
environment it was started under — which need not be the shell this
command runs in. When one is running, the table shows the values the
daemon is using, under a line naming its pid and version, and each row
this shell would resolve differently carries a `from this shell a
restart would resolve …` line. Rows the daemon does not report are
marked `(this shell)`: the caller's own `confirm.timeout_secs` always,
and the library-scoped rows when the selected library is not one the
daemon has mounted. A closing section shows which libraries were
mounted at start and which are now, and whether the queue is paused.
With no daemon, a first line says so and the table is this shell's.

In `--json` the `rows` are always this shell's resolution. A `daemon`
object sits beside them: `{ "reachable": false }` with no daemon;
`{ "reachable": true, "snapshot": false }` for a daemon too old to
report its configuration; and otherwise `reachable`, `snapshot`,
`identity`, `rows`, `libraries`, `differences` (each `{ key, daemon,
shell }`), `mounted_at_start`, `mounted_now`, and `queue_paused`. The
exit code does not depend on whether a daemon answered.

`bookrack config knobs` lists every knob this build has, without
consulting the machine at all: each one's compiled-in default, the
variable that moves it, every other layer it can be set at, its reach,
and when it is read. Use it to find out what can be configured;
`config effective` to find out what is.

Every environment variable bookrack reads is documented, with its
default, in [`.env.example`](../.env.example): the data-root and
registry selectors, the Ollama endpoint, the embed-batch knobs, the
reranker deployment, and the log filters.
Copy that file to `.env` and fill in what you
need. That file and `config knobs` cannot drift apart: a test compares
the two in both directions, so a knob with no stanza and a stanza with
no knob are both build failures.

### Who decides a value

Every knob has one owner, and the `scope` column of `config effective`
says which.

A **daemon value** describes the machine or the process: where Ollama
and the rerank server are, how the supervised rerank server is run, the
embed-batch cadence, the MCP address, the log filters, the daemon state
directory. A flag outranks the environment, the environment outranks
`.env`, and `.env` outranks the built-in default. No library file sets
one. The daemon resolves them when it starts, from the environment it
was started under, so changing one means restarting the daemon.

A **library value** travels with the library — the rows whose scope is
`library`: `search.top_k` and `search.weak_threshold` from its
[`config.toml`](#per-library-settings-configtoml), and the embed model
from the index profile its manifest names. No environment variable
overrides one. The daemon resolves them when it mounts the library, so
an edit takes effect once the library is unmounted and mounted again.

A value a request carries is neither. A search's result count can be
given on the call, and the ANN search overrides — `bypass_index`,
`nprobes`, and `refine_factor` — travel on a search request and nowhere
else; see [Retrieval profiles](#retrieval-profiles-index-profile) for
what a request that omits them gets.

To see what a running daemon resolved, rather than what this shell
would, run `bookrack config effective` while it is up, or call the
read-only control-plane method `daemon.config`, which returns the
daemon's rows, each mounted library's rows, and the libraries mounted
at start ([control-plane.md](control-plane.md)).

A few rows are marked `per_call`: read afresh on every operation
rather than once, so two calls in one process can legitimately differ.

### Retired variables

A variable an earlier release read and this one does not is ignored
when set, and reported by name: `config effective` lists it under
`retired_variables` rather than among the variables no knob reads, and
`bookrack doctor` names it in a `retired variables` row. Each entry
says what replaces it.

| Variable | Replaced by |
|---|---|
| `BOOKRACK_SEARCH_TOP_K`, `BOOKRACK_SEARCH_WEAK_THRESHOLD` | `search.top_k` and `search.weak_threshold` in the library's `config.toml` |
| `BOOKRACK_VECTORS_BYPASS_ANN`, `BOOKRACK_VECTORS_NPROBES`, `BOOKRACK_VECTORS_REFINE_FACTOR` | `bypass_index`, `nprobes`, and `refine_factor` on a search request |
| `BOOKRACK_PDFIUM_LIB` | `bookrack setup pdfium` |
| `BOOKRACK_LLAMA_SERVER_BIN` | `bookrack setup reranker` |
| `BOOKRACK_RERANKER_MODEL` | `bookrack setup reranker` for a pinned model; an operator-run server named by `BOOKRACK_RERANKER_URL` for any other |
| `BOOKRACK_REQUIRE_PDFIUM` | nothing: only the test suite read it, and the suite reads `CI` |

### The MCP address is taken before the daemon reports success

`BOOKRACK_MCP_ADDR` (or `bookrack run --mcp-addr`) is bound during
bring-up, alongside the session lock and the control socket. An address
another process holds refuses the start in one sentence at exit 2,
before any success line is printed — the daemon never comes up serving
nothing, and no health surface reports an address it does not own.
`--no-mcp` starts a session with no MCP surface at all; the control
plane still works.

Port `0` asks the operating system for any free port. The daemon then
reports what it was given: `bookrack run` prints it, `bookrack status`
shows it under `daemon.mcp`, and the session lock records it. The port
differs on every start, so an agent client configured with a fixed
`http://…/mcp` URL wants a fixed port; `:0` is for hosts where a
collision matters more than a stable URL.

### When `.env` is read

`.env` is loaded by the `bookrack` binary as the first thing it does,
before anything reads a variable. The search runs upward from the working directory,
so which file is found depends on where the command was started.

Two consequences follow. A process that reads a variable does so after
the file has been applied, whichever variable it is: there is no
ordering in which one part of a command sees the file and another part
does not. And embedding a bookrack crate as a *library* gets no `.env`
at all — loading a file out of the caller's working directory is a
binary's decision, not a library's, so an embedder configures itself
through the real environment.

Which of the two set a variable is not something a reader of the
environment can tell, so the loader records it and `config effective`
reports it: a value the file supplied is shown at the `dotenv` layer,
sited at the file, and a line the real environment got to first is
shown as a layer that offered a value and lost. It lost at load time,
so it stays lost — a variable that is set but blank, or set to text the
knob cannot parse, offers nothing itself and still does not hand the
file's line its chance back. The value in that case comes from the
built-in default, and the table shows the file's line beneath it. This
holds for the data root as well, on both halves:
a `BOOKRACK_DATA_DIR` written into `.env` wins rung 3 of the ladder
above and is credited to the file, and one the real environment already
carried leaves the file's line reported as a layer that lost. Both
hold whichever rung the root came from. A `--data-dir` or `--library`
flag stops the walk above rung 3, which decides where the root comes
from and not what the variable holds: a `BOOKRACK_DATA_DIR` the flag
outranked is shown as a layer that offered a value and lost, credited
to the environment when the shell set it and to the file when `.env`
did. The rungs below rung 3 — the portable layout and the two registry
defaults — are not shown once a higher rung has won: resolution never
computed what they would have produced.

### How far `.env` reaches

The file is applied to the real process environment, so a line in it is
not confined to a private table of bookrack's own settings. Which
names it may set is a fixed list:

| Admitted | Why |
|---|---|
| `BOOKRACK_*` | this project's own surface, every name in the tables above |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY`, and each in lower case | the outbound HTTP stack reads them, in both spellings |
| `SSL_CERT_FILE`, `SSL_CERT_DIR` | the certificate bundle, on Linux |
| `NO_COLOR` | the CLI's own renderer reads it |
| `RUST_BACKTRACE` | the panic hook prints its name as the remedy |

Everything else is read out of the file and dropped without reaching
the environment. The reason is where the file comes from: dotenv
searches *upward from the working directory*, so an unrestricted file
lets any directory a command is run from rewrite `HOME`, `TMPDIR`,
`XDG_CONFIG_HOME`, or `CI` for that process — a `HOME` that changes
which paths `bookrack diagnose` redacts, an `XDG_*` that moves the
managed directories the registry and the downloaded reranker live in, a
`CI` that turns a skipped dependency check into a hard failure. None of
those is something a project's configuration file is written to do.

The admitted foreign names are admitted because there is a surface with
no other way to set them: a daemon started by a service manager
inherits no `export`, and `.env` is then the only place a proxy or a
certificate bundle can be named at all. The list is matched exactly, so
`Http_Proxy` is not `HTTP_PROXY`.

Proxies are the one place bookrack overrides the environment rather
than reading it: a client aimed at `localhost` or a loopback address is
built with proxies off, whichever variable names one and whichever case
it is spelled in. A proxy is a hop on the way somewhere else, and a
request for this machine handed to one arrives at the proxy host's own
loopback — so a locally served model would otherwise report itself
unreachable on any machine with a proxy exported. `NO_PROXY` stays the
way to exempt anything further.

None of these names is a knob, so no row in the table can report one.
The report says so separately: `config effective` ends with the
variables the file named outside the `BOOKRACK_` prefix, each marked
`set` in this process, `eclipsed` because the environment already
carried one, or `rejected` because the name is not admitted. A refused
line is silent otherwise — the load happens before there is anywhere
to log to — so this section is where a `.env` line that did nothing
becomes visible instead of being mistaken for one that worked.

Names only, never values: a foreign variable is as likely to carry a
credential as it is to be `NO_COLOR`, and a report that prints one is a
report an operator cannot paste into an issue. `--json` carries the
same list as `dotenv_foreign`, alongside `dotenv_path`.

A `BOOKRACK_` name is admitted whatever follows the prefix, so a
misspelt variable, or a knob only another build of bookrack reads,
reaches the process and changes nothing. `config effective` lists
every such variable the process carries, after the section above and
again by name only, saying whether the environment or `.env` set it;
`--json` carries the list as `unclaimed_variables`, each entry with a
`source` of `environment` or `dotenv`. The list is a report, not a
refusal, and leaves the exit status alone. The variables a build does
read are the ones `bookrack config knobs` lists, which is also the set
`.env.example` documents.

`BOOKRACK_NO_DOTENV` turns the load off. It has to come from the real
environment, since a value written inside `.env` is only read if the
file is loaded. `scripts/test-clean.sh` is why it exists: that script
starts the test suite from an empty environment, and without the
suppression cargo's package-root working directory would let dotenv
refill it from the repository's own file.

### Running the test suite against nothing

```sh
./scripts/test-clean.sh                 # the whole workspace
./scripts/test-clean.sh -p bookrack-cli # or a narrowed run
```

`cargo nextest run --workspace` inherits the machine it runs on: its
home directory, its registry, whatever `BOOKRACK_*` variables the shell
exports, and the `.env` above the package root. That is the right loop
for development. `scripts/test-clean.sh` is the contract underneath it:
it starts from an empty environment and lets through only what cargo
itself needs, plus `CI` — that one, because dropping it would turn the
PDF tests from a loud failure into a silent skip, which is the outcome
the script exists to prevent. The home directory it runs under is an
empty one, into which it links the PDFium library `bookrack setup
pdfium` installed in the real one, file by file, so the PDF tests find
it where the product does.

Both are worth running. A difference between them is a test reading the
machine rather than its fixtures. CI runs the scrubbed form as its own
job.

## Values compiled in: `config fixed`

Not every number that shapes bookrack's behaviour is a knob. A page
cap, a retry count, a timeout on an internal call: an operator cannot
change one without a rebuild, and until now could not read one without
opening the source either. `bookrack config fixed` prints them.

```sh
bookrack config fixed                  # the whole table
bookrack config fixed | grep timeout   # or the part that explains a failure
bookrack config fixed --json
```

Each row names the value, what it bounds, and the surface whose
behaviour changes with it — so a response that stopped short or a call
that died on a deadline can be checked against the number that decided
it. Like `config knobs`, the command reads no data root, no daemon and
no `.env`: the table describes the binary, and the same build prints
the same table everywhere.

The three configuration surfaces divide as:

| Question | Command |
|---|---|
| What resolves on this machine, and from where? | `config effective` |
| What can be set, and at which layer? | `config knobs` |
| What is decided at build time? | `config fixed` |

Being listed is not being settable, and the split is deliberate. Many
of these values are ones an operator should not move even given the
choice: raising the read-character cap overruns the context of the
agent the passage is for. Discoverable and adjustable are separate
properties, and only the first is claimed here.

The inventory is checked by a gate rather than kept in step by hand,
and the gate covers the whole workspace: every numeric constant in
every crate carries a marker naming either the key it is registered
under or the reason it is not a setting — a version stamp, a data-format
invariant, a heuristic that would need recalibrating — and the markers
and the registrations are compared in both directions. A registered
value is rendered from the constant itself, so a row cannot report a
number the code no longer holds, and one key can be claimed by only one
crate, which turns the same value given two homes into a build failure
instead of two rows that happen to agree.

A value that is already a knob's compiled-in default is not listed
twice: it stays in `config knobs`, where the rest of its chain is, and
its constant carries a marker saying so.

## Retrieval profiles: `index-profile`

An index profile couples the three retrieval knobs — the embedding
model, the ANN index shape, and the reranker stage — into one named,
statically-checkable atom. Two presets ship compiled into the binary:
`qwen3-0.6b-default` (a product-quantized IVF index, no reranker) and
`qwen3-4b-quality` (an HNSW index with a cross-encoder reranker stage).
A user profile at `<config_dir>/bookrack/index-profiles/<name>.toml`
shadows a built-in of the same name.

A library declares the profile it runs under in its manifest
(`bookrack-library.toml`), so the declaration travels with the data; its
registry entry caches the same name, and `libraries scan` refreshes the
cache from the manifests. Declare one offline with:

```sh
bookrack libraries config <name> index_profile=<profile>
```

Five read-only verbs resolve locally with no daemon. `current` needs a
library and takes it from the ordinary selection — `--data-dir`,
`--library`, `BOOKRACK_DATA_DIR`, then the registry default — so it
reports on the same root every other command would use:

```sh
bookrack index-profile list                 # built-ins + user profiles
bookrack index-profile show <name>          # source and validation result
bookrack index-profile validate <name>      # static checks; non-zero on error
bookrack index-profile current              # what a library runs under, vs its stamps
bookrack index-profile diff <a> <b>         # two profiles, field by field
```

A profile's `[ann]` and `[reranker]` fields are not knobs and have no
priority chain of their own: they are settings a build bakes into an
index, and `current` is where they are read back. The only ones a
running system can still move are `nprobes` and `refine_factor`, on a
search request.

A request that carries neither `nprobes` nor `refine_factor` falls
through to the ANN settings the build stamped beside the vector store
(`vectors_meta.json`). The values in it come from the index profile the
library ran under when the index was built, so a profile edited
afterwards does not move them until `index-profile apply` rebuilds;
`index-profile current` shows both sides. With no ANN index present
nothing decides them, and the search is exhaustive anyway.

`validate` enforces the product-quantization constraints, checks the
cross-encoder reranker contract and the embed section's structure, and
consults an offline model registry. The registry records what is known
about the qualified models rather than which models may be used: a
listed model must be declared at the dimension it emits, while a model
it does not list validates on structure alone, and `index-profile
apply` and `libraries config` accept it.

What the registry does not know — an unlisted embed or cross-encoder
model, a pairing across model families — those two write entrances say
in a `note:` line, once per library: a note already shown for a library
is not shown again until what it says changes. The record of what each
library was shown is `advice-seen.toml` beside the registry file;
deleting it shows every note again. A write under `--json` or `--quiet`
prints no note and records none.

`bookrack doctor` additionally
compares each library's referenced profile against its built index
stamps whenever the profile resolves, whether or not it validates, and
warns on any mismatch. A different model or algorithm version keeps the
daemon from serving a non-empty index; a different declared dimension
does not — opening a library compares the width the backend produces
with the stamp — and is checked against the backend before a reset.

The sixth verb changes things rather than reporting them:

```sh
bookrack index-profile apply <profile> [--library <name>] [--dry-run]
```

`apply` reconciles a library *to* a profile — re-embedding, rebuilding
the ANN index, reconciling stamps — so it derives an action plan and needs
a daemon already serving that library. It prints the plan and asks before
running it; `--dry-run` prints and exits, offline. It selects its library
the same way `current` does, `--data-dir` included. It is the preferred
front door for switching the embedding model or the ANN shape; use
`libraries config` above when you only mean to declare a profile the
library already matches.

A data root the registry does not carry is a valid target for both
verbs: the manifest owns the profile reference, so `current` reports it
and `apply` declares it. There is simply no registry entry to refresh,
and `apply` says so instead of minting one — `libraries add` registers
a root.

## The metadata audit profile

The metadata audit, the filename parser, the EPUB / TXT half-rules, and
the extract-side HTML / quality / language gates all read their toggles
and thresholds from an audit profile. Three built-in presets ship with
the binary:

- `default` — every per-field and TOC-shape signal active. This is the
  active profile at ingest time.
- `trust-source` — every toggle off: the audit substep is skipped, the
  pipeline still seeds base attrs and a `pending` review row, but no
  signal weakens or strengthens a field. Useful for ingesting
  "whatever the source says" and deferring quality calls to a reviewer.
- `strict` — the `default` toggle set, reserved for future upgrades
  that promote selected signals to higher severities.

```sh
bookrack audit-profile list
bookrack audit-profile show trust-source
bookrack audit-profile diff default strict
```

The global `--audit-profile <name>` flag overrides the profile for a
single audit-aware command — `ingest`, `dryrun`,
`metadata reaudit`, and `papers metadata reaudit`. Passing
it on any other subcommand aborts before an RPC is sent, so the value
cannot silently drop.

### Overlays under `audit-rules/`

The shipped `default` profile merges with an optional overlay at
`<data_root>/audit-rules/audit_profile.local.toml`, so a deployment can
adjust individual thresholds, the HTML block / skip tag lists, the PDF
text-quality cutoffs, or the BCP-47 script buckets without recompiling.
Two further on-disk schemas under the same directory follow the same
shipped-default-plus-overlay merge:

- `audit_data.toml` — the reputable-imprint whitelist, the watermark
  token and substring lists, the whitelist normalisation abbreviations,
  the placeholder-title words, and the book-extension lists the ingest
  dryrun walker and the diagnose scrubber consult. Shipped default:
  [crates/audit-profile/data/audit_data.toml](../crates/audit-profile/data/audit_data.toml).
- `headings.toml` — the multi-language chapter / volume marker grammars
  the TXT adapter dispatches across (Sino, Latin, German families
  today). Shipped default:
  [crates/audit-profile/data/headings.toml](../crates/audit-profile/data/headings.toml).

All overlays are user-supplied; bookrack falls through to the shipped
defaults when an overlay is absent or omits a field.

The directory is per data root, and so per library: a daemon serving
several libraries reads each one's overlays from that library's own
root, for the queue jobs it runs, the `metadata.*` /
`papers.metadata.*` re-audits it serves, and the MCP
`library.metadata.reaudit` tool. A library with no
`audit-rules/` of its own gets the shipped defaults — never another
library's overlay.
