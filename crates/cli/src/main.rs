// SPDX-License-Identifier: Apache-2.0

//! bookrack command-line entry point.
//!
//! A thin shell over the library pipeline: parse arguments, resolve
//! [`Config`], install the tracing subscriber, open the stores, and call
//! the graduated `ingest_book` / `search` entry points. All orchestration
//! lives in those library functions; this binary only wires inputs to them
//! and renders their reports. Operational tuning comes entirely from the
//! environment via `Config` and the `*Config::from_env` resolvers — the
//! command surface carries no tuning flags, so there is a single source of
//! truth for every default.

mod cmd;
mod init;
mod run;
mod selection_routing;
mod util;

use std::path::PathBuf;

use bookrack_cli::libraries_local::{AddRequest, AddVerb};
use bookrack_cli_grammar::{
    CorpusAction, DistillAction, DryrunArgs, FindArgs, IngestArgs, ListArgs, LogsArgs,
    PapersAction, QueueAction, RemoveArgs, RpcAction, SearchArgs, StampsAction,
    WriteMetadataAction, WriteVectorsAction,
};
use bookrack_config::LibrarySelection;
use bookrack_runtime::cmd::audit_profile::AuditProfileAction;
use bookrack_runtime::cmd::index_profile::IndexProfileAction;
use bookrack_runtime::cmd::libraries::CopyMode;
use eyre::Result;

/// Trailing block shown by `bookrack --help`. Names the environment
/// variables that select the library and the embed backend, opens with
/// `bookrack init` and the first-run sequence that follows it, points
/// at the session as the way to reach library reads, and hands the
/// runtime prerequisite check to `doctor` rather than restating it.
///
/// The first-run sequence is rendered from
/// [`bookrack_cli_grammar::FIRST_STEPS`], the list the wizard's closing
/// screen prints, not copied from it. The read verbs are not
/// enumerated here: `natural_name_hint` already holds that table, and
/// a second copy is one that goes stale on its own schedule.
fn top_after_help() -> String {
    let mut out = format!(
        "\
Environment:
  BOOKRACK_REGISTRY     TOML file mapping --library names to roots
  BOOKRACK_OLLAMA_URL   Ollama endpoint (default http://localhost:11434)
  BOOKRACK_LOG          tracing filter directive (default info; debug for verbose)

First run: `bookrack init` picks a data root, checks Ollama, and writes
the pointer other shells use. Then, with `{example}` standing for the name it
registered the library under:
",
        example = bookrack_cli_grammar::EXAMPLE_LIBRARY,
    );
    for line in bookrack_cli_grammar::first_step_lines() {
        out.push_str(&line);
        out.push('\n');
    }
    out.push_str(
        "
Library reads (search, browse, metadata, status) are served by a running
session: start one with `bookrack run`, then list the live control-plane
surface with `bookrack rpc list`. The reads used most have verbs of their
own; a name this binary does not carry is answered with the verb that
does the same thing.

Prerequisites:
  Run `bookrack doctor` to check Ollama and the embed model.",
    );
    out
}

#[derive(clap::Parser)]
#[command(
    name = "bookrack",
    version,
    about = "Search a local library of books.",
    after_help = top_after_help(),
)]
struct Cli {
    /// Select the named library from the registry.
    ///
    /// The registry is the BOOKRACK_REGISTRY file when set, else the
    /// platform-default registry. A switch on local commands; on
    /// commands that route through a running daemon the name travels
    /// with the call, so any library the daemon serves is reachable. A
    /// root that is not registered yet is registered first, with
    /// `bookrack libraries register <path>`.
    #[arg(long, global = true, help_heading = "Common Options")]
    library: Option<String>,
    /// Select an audit profile by name: the built-ins are `default`,
    /// `trust-source`, and `strict`.
    ///
    /// Without this flag the
    /// `<data_root>/audit-rules/audit_profile.local.toml` overlay is
    /// merged onto the shipped default; with it the overlay is
    /// bypassed and the named preset wins. Applies to `ingest`,
    /// `dryrun`, `metadata reaudit`, and `papers metadata reaudit`;
    /// passing the flag on any other subcommand aborts before any RPC
    /// is sent.
    #[arg(
        long,
        global = true,
        value_name = "NAME",
        help_heading = "Common Options"
    )]
    audit_profile: Option<String>,
    /// Emit machine-parseable JSON instead of the human renderer.
    /// Mutually exclusive with `--quiet`.
    #[arg(
        long,
        global = true,
        conflicts_with = "quiet",
        help_heading = "Output Options"
    )]
    json: bool,
    /// Suppress non-essential stdout on success. Errors still
    /// surface through the reporter.
    #[arg(long, global = true, help_heading = "Output Options")]
    quiet: bool,
    /// Strip ANSI styling from output even when stderr is a TTY.
    #[arg(long, global = true, help_heading = "Output Options")]
    no_color: bool,
    #[command(subcommand)]
    command: Command,
}

impl Cli {
    /// The library selection these top-level flags express.
    fn selection(&self) -> LibrarySelection {
        LibrarySelection {
            library: self.library.clone(),
        }
    }
}

#[derive(clap::Subcommand)]
enum Command {
    /// Report the configuration that actually resolves, and from where.
    Config {
        #[command(subcommand)]
        action: ConfigAction,
    },
    /// Inspect and compare the built-in audit profiles.
    ///
    /// Pure reflection over the profiles compiled into the binary — no
    /// library, no MCP session.
    AuditProfile {
        #[command(subcommand)]
        action: AuditProfileAction,
    },
    /// List, show, and validate index profiles.
    ///
    /// An index profile couples the embedding model, the ANN index
    /// shape, and the reranker stage into one named, statically-checked
    /// atom. Pure reflection over the built-in profiles compiled into
    /// the binary plus any user profiles under the per-user profile
    /// directory — no library, no MCP session.
    IndexProfile {
        #[command(subcommand)]
        action: IndexProfileAction,
    },
    /// Verify schemas and cross-store counts against the live data root.
    ///
    /// Exits 1 when a store does not verify, cannot be read, is missing
    /// beside the other, or an intake's file is gone.
    ///
    /// Compare the book and paper catalog and corpus schemas against the
    /// binary's TableSpecs, check that reference.db opens at this build's
    /// schema version, and tally the cross-store counts: catalog intakes,
    /// vectors-meta chunk count, and intake-file existence on disk.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "verify --library demo",
        "verify --library demo --json",
    ])]
    Verify,
    /// Inspect the library registry.
    ///
    /// The registry maps short names to data roots: the file named by
    /// `BOOKRACK_REGISTRY` when set, else the platform-default
    /// registry.
    Libraries {
        #[command(subcommand)]
        action: LibrariesAction,
    },
    /// Bundle crash reports and logs into a scrubbed `.tar.gz`.
    ///
    /// Collects the data root's crash reports, recent logs, and a small
    /// catalog snapshot. The bundle is suitable for attaching to a bug
    /// report.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "diagnose --library demo",
        "diagnose --days 20 --library demo",
    ])]
    Diagnose {
        /// Output path for the bundle. Defaults to
        /// `<data_dir>/diagnostics/diagnose-<unix_ms>.tar.gz`.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        /// Time window for recent logs and audit rows, in days.
        #[arg(long, default_value_t = bookrack_diagnose::DEFAULT_DAYS)]
        days: u32,
        /// Skip the scrubber so paths and book titles ride through
        /// verbatim. Appropriate only for bundles kept locally.
        #[arg(long)]
        no_scrub: bool,
    },
    /// Start the daemon session and serve MCP for the terminal's lifetime.
    ///
    /// Warm the library registry, acquire the machine-wide session lock,
    /// and serve MCP over streamable HTTP. The foreground task idles
    /// until a shutdown signal arrives (Ctrl-C, SIGTERM, SIGHUP, or the
    /// control-plane `daemon.shutdown` RPC).
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "run",
        "run --library demo",
    ])]
    Run {
        /// Override the MCP listener address. Defaults to the value
        /// from `BOOKRACK_MCP_ADDR` (and falls back to the built-in
        /// loopback address from there). Must be a loopback address;
        /// any other refuses the start.
        #[arg(long, value_name = "ADDR")]
        mcp_addr: Option<std::net::SocketAddr>,
        /// Skip binding the MCP listener. The session lock is still
        /// taken and the registry is still opened; useful when another
        /// tool already owns the MCP port.
        #[arg(long)]
        no_mcp: bool,
        /// Override the runtime directory. Falls back to
        /// `BOOKRACK_RUNTIME_DIR` or the platform default.
        #[arg(long, value_name = "PATH")]
        runtime_dir: Option<PathBuf>,
    },
    /// Call control-plane methods on the running session directly.
    ///
    /// The escape hatch under the typed commands: `rpc list` prints
    /// the method table the running daemon answers, `rpc call` sends
    /// one method by name with a JSON params object. Ordinary use does
    /// not need it — every routine operation has a typed command —
    /// and `docs/control-plane.md` documents each method's params and
    /// response shape.
    ///
    /// Reads `${BOOKRACK_RUNTIME_DIR}/bookrack.tty.lock` to discover
    /// the session; never opens a catalog, corpus, or vector store.
    Rpc {
        #[command(subcommand)]
        action: RpcAction,
    },
    /// Run a one-screen health check.
    ///
    /// Each row is one check with a status and a note: the data root
    /// and how it was resolved, the daemon state directory, the
    /// catalog, papers, and reference stores with their schema stamps,
    /// open pipeline runs, free disk under the root, the file-descriptor
    /// limit, the PDFium library, the registry and its index-profile
    /// coherence, the Ollama daemon and whether the configured embed
    /// model is pulled, the reranker backend and model, and the MCP
    /// endpoint. With a daemon running the report is gathered inside it
    /// and a row says so; without one it is gathered in-process. Exits
    /// with a non-zero status when any row fails, so a script can
    /// branch on the result.
    ///
    /// The repair flags are mutually exclusive, act on the library
    /// `--library` names, and replace the report with the repair's own
    /// summary; `--dry-run` qualifies one of them. The two deprecated install flags run first and the report
    /// follows.
    #[command(
        after_long_help = bookrack_cli_grammar::examples![
            "doctor",
            "doctor --json",
            "doctor --close-abandoned-runs --dry-run --library demo",
        ],
        group(clap::ArgGroup::new("repair").multiple(false).args([
            "rename_envelopes",
            "close_abandoned_runs",
        ])),
    )]
    Doctor {
        /// Deprecated: use the top-level `--json` instead.
        #[arg(long, hide = true)]
        json: bool,
        /// Deprecated: use `bookrack setup pdfium`. Installs the pinned
        /// PDFium build before gathering the report.
        #[arg(long)]
        install_pdfium: bool,
        /// Deprecated: use `bookrack setup reranker`. Installs the
        /// pinned llama-server build and reranker model before
        /// gathering the report.
        #[arg(long)]
        install_reranker: bool,
        /// Rename legacy-named envelope files under the books and
        /// papers opaque stores to the kind-prefixed shape produced by
        /// `envelope_filename`. Idempotent; already-prefixed files are
        /// skipped.
        #[arg(long)]
        rename_envelopes: bool,
        /// Close `pipeline_runs` rows still marked running whose owning
        /// process is gone, stamping each `abandoned`. Only rows proven
        /// ownerless are touched: a run still in flight, and one that
        /// kept no liveness record, are both left alone. An offline
        /// repair: it writes the catalog directly, so it is refused
        /// while a daemon is serving the library — stop it with
        /// `bookrack quit` first.
        #[arg(long)]
        close_abandoned_runs: bool,
        /// With `--rename-envelopes` or `--close-abandoned-runs`, compute
        /// the plan without touching the disk or database. Refused
        /// without one of them.
        #[arg(long, requires = "repair")]
        dry_run: bool,
    },
    /// Submit one or more files, or one rule file, for ingest.
    ///
    /// Requires a running bookrack daemon; the command exits with code
    /// 2 if no daemon is found. `--rule --dry-run` is the exception: it
    /// previews a rule in this process and needs neither a daemon nor a
    /// library.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "ingest /path/to/book.epub --library demo",
        "ingest --rule /path/to/rule.toml --dry-run",
        "ingest --rule /path/to/rule.toml --source /path/to/scan.pdf --library demo",
    ])]
    Ingest(IngestArgs),
    /// Submit one or more papers for ingest.
    ///
    /// The paper-side pipeline verb, symmetric with the book-side
    /// `ingest`. Requires a running bookrack daemon; the command exits
    /// with code 2 if no daemon is found.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "glean /path/to/paper.pdf --library demo",
        "glean /path/to/papers-dir/ --recursive --library demo",
    ])]
    Glean(bookrack_cli_grammar::PapersIngestArgs),
    /// Inspect or mutate the persistent ingest queue.
    ///
    /// Covers `list`, `pause`, `resume`, `clear`, and
    /// `cancel <job-id-prefix>`.
    Queue {
        #[command(subcommand)]
        action: QueueAction,
    },
    /// Edit one book's metadata.
    Metadata {
        #[command(subcommand)]
        action: WriteMetadataAction,
    },
    /// Write to the book-side vector store: rebuild, reembed, reset, or drop.
    ///
    /// Prefer `bookrack index-profile apply`; this namespace is the
    /// low-level escape hatch.
    Vectors {
        #[command(subcommand)]
        action: WriteVectorsAction,
    },
    /// Rebuild the corpus tree from the opaque envelope store.
    Corpus {
        #[command(subcommand)]
        action: CorpusAction,
    },
    /// Reconcile corpus index stamps.
    ///
    /// Prefer `bookrack index-profile apply`; this namespace is the
    /// low-level escape hatch.
    Stamps {
        #[command(subcommand)]
        action: StampsAction,
    },
    /// Drop a book from every store.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "remove 12 --library demo",
        "remove --sha a1b2c3d4 --yes --library demo",
    ])]
    Remove(RemoveArgs),
    /// Browse, curate, and export papers on the paper-side surface.
    ///
    /// Browse the paper catalog, curate its metadata, or export one
    /// paper's bibliographic record as CSL-JSON; `glean` submits a
    /// paper. The book-side counterparts are `metadata`, `corpus`,
    /// `vectors`, and `stamps`.
    Papers {
        #[command(subcommand)]
        action: PapersAction,
    },
    /// Filter both catalogs from one verb.
    ///
    /// The same page `list` prints, narrowed by the columns both
    /// catalogs carry. `--format` and `--awaiting-text` filter the book
    /// side and `--year` / `--venue` / `--doi` the paper side, so each
    /// of those requires `--scope` naming the side that has it.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "find --title \"Sample Title\" --library demo",
        "find --year 2020 --scope paper --library demo",
        "find --scope book --awaiting-text --library demo",
    ])]
    Find(FindArgs),
    /// Browse both catalogs from one verb.
    ///
    /// Reads the book catalog and the paper catalog and prints a
    /// section for each, so a page covers the library rather than one
    /// pipeline. `--scope` narrows it to one side; the namespaced form
    /// — `bookrack papers list` — stays and means the same thing.
    ///
    /// Under `--json` the payload is assembled by this command: the
    /// rows of both sides in one `items` array, with a `pages` block
    /// carrying each side's own total. It is not the response of any
    /// one control-plane method.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "list --library demo",
        "list --scope paper --limit 20 --library demo",
    ])]
    List(ListArgs),
    /// Search both pipelines from one verb.
    ///
    /// Ranks passages from the book corpus and the paper corpus
    /// against the same query and prints them interleaved, each cited
    /// by the item it came from. `--scope` narrows it to one corpus.
    ///
    /// A merged search is not recorded in the retrieval sidecar: its
    /// results span two corpora and no single corpus fingerprint
    /// describes them. A single-sided one is recorded as usual.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "search \"a sample phrase\" --library demo",
        "search \"a sample phrase\" --scope book --top-k 5 --library demo",
    ])]
    Search(SearchArgs),
    /// Show one item by its typed id.
    ///
    /// The id names its own pipeline (`book:12`, `paper:101`), so the
    /// verb needs no namespace to fix which catalog is read. The
    /// namespaced forms — `bookrack papers show 101` — stay, and mean
    /// the same thing.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "show book:12 --library demo",
        "show paper:101 --library demo",
    ])]
    Show {
        /// Item to show, as `<kind>:<id>`.
        id: String,
    },
    /// Simulate an ingest without writing the live stores.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "dryrun /path/to/book.epub --library demo",
        "dryrun /path/to/book.epub --stdout --library demo",
    ])]
    Dryrun(DryrunArgs),
    /// Ask the running bookrack daemon to shut down.
    ///
    /// Exits with code 0 whether or not a daemon was found.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "quit",
        "quit --quiet",
    ])]
    Quit,
    /// Run the interactive install wizard.
    ///
    /// Walks the operator through a five-step install: pick a data
    /// root and the library's name, check the PDFium library, probe
    /// Ollama, smoke-test the ingest → embed → query pipeline
    /// end-to-end in a tempdir, and finally write the library's
    /// identity manifest and register it under its name. Run after a
    /// fresh tarball install. With a daemon running, the daemon
    /// creates the library and serves it before the wizard closes. A
    /// root that already holds a library, or a name the registry
    /// already holds, is refused before anything is probed;
    /// `libraries register` brings in an existing library.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "init",
        "init --data-dir /path/to/library --name mylib --non-interactive",
    ])]
    Init {
        /// Where the library's data root should live.
        ///
        /// Required in `--non-interactive` mode; otherwise the wizard
        /// prompts.
        #[arg(long, value_name = "PATH")]
        data_dir: Option<PathBuf>,
        /// The name to register the library under: a letter or a
        /// digit, followed by letters, digits, `-`, `_`, and `.`.
        ///
        /// Defaults to the data root's directory name; without
        /// `--non-interactive` the wizard asks, offering that.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
        /// Skip every prompt. Requires `--data-dir`.
        #[arg(long)]
        non_interactive: bool,
        /// Deprecated: has no effect. A root that already holds a
        /// library is refused either way; `libraries register` brings
        /// it in.
        #[arg(long, hide = true)]
        force: bool,
        /// Skip the end-to-end smoke step. Useful when developing the
        /// wizard itself or when Ollama is intentionally offline.
        #[arg(long)]
        no_smoke: bool,
    },
    /// Install the native components this build manages.
    ///
    /// The PDF adapter's PDFium library and the reranker's llama-server
    /// and model are not part of the binary: each is a pinned,
    /// checksum-verified build kept in a per-user directory of its own.
    /// With no component named, lists each one and whether it is
    /// installed. Needs no library and no daemon.
    Setup {
        #[command(subcommand)]
        component: Option<SetupComponent>,
    },
    /// Build, verify, or list distilled reference-book entries.
    ///
    /// Operates directly on `<data>/reference.db` and the per-book
    /// `<data>/reference/<slug>/book.toml` directories. Does not go
    /// through the daemon's control plane.
    Distill {
        #[command(subcommand)]
        action: DistillAction,
    },
    /// Inspect `pipeline_runs` — the registry of every top-level
    /// operator invocation.
    ///
    /// Each row carries its `pipeline_run_summary` rollup.
    Runs {
        #[command(subcommand)]
        action: bookrack_cli_grammar::RunsAction,
    },
    /// Inspect `retrieval_calls` — the sidecar over single-store search
    /// invocations.
    ///
    /// Every call is recorded with the corpus fingerprint that served it
    /// and its per-hit detail.
    Retrieval {
        #[command(subcommand)]
        action: bookrack_cli_grammar::RetrievalAction,
    },
    /// Stream or snapshot the running daemon's logs.
    ///
    /// `--follow` (the default with no other flags) subscribes to the
    /// broadcast for as long as the command runs. `--tail N` snapshots
    /// the last N events from the daemon's in-memory ring through the
    /// `logs.tail` RPC and exits. Combine both for `tail | follow`
    /// semantics. Human mode renders each event as
    /// `HH:MM:SS LEVEL target | message`; `--json` emits the
    /// underlying `LogEvent` payload as newline-delimited JSON.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "logs",
        "logs --tail 20",
    ])]
    Logs(LogsArgs),
    /// Print a one-screen status card: daemon, served library, queue.
    ///
    /// Answers "is a daemon running, which library does it serve, is
    /// it busy" in one call. Exits 0 when a daemon answers or none is
    /// running, 3 when the session lock is stale (a held lock whose
    /// daemon stopped answering).
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "status",
        "status --json",
    ])]
    Status,
}

#[derive(clap::Subcommand)]
pub(crate) enum ConfigAction {
    /// Print every knob's effective value with the layer that supplied it.
    ///
    /// `libraries config` edits one library's `config.toml`; this
    /// reports the value every layer together produces — flags, the
    /// environment, `.env`, that file, the manifest, the registry,
    /// platform conventions, and the built-in defaults. Needs no
    /// running daemon: it is the surface for the case where the daemon
    /// will not start, so a data root that does not resolve still
    /// yields a report, with the failure stated at its head.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "config effective",
        "config effective --library demo --json",
    ])]
    Effective,

    /// List every knob this build has, with where each can be set.
    ///
    /// The inventory beside `config effective`'s report: the same knobs
    /// from the same resolvers, asked what they would be with nothing
    /// set anywhere. It reads no data root, no daemon, and no `.env`,
    /// so the answer is a property of the binary rather than of this
    /// machine — which is what makes it the list to check a `.env`
    /// against, or to hand someone asking what can be configured.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "config knobs",
        "config knobs --json",
    ])]
    Knobs,

    /// List the values compiled into this build that no layer moves.
    ///
    /// The surface for a value an operator cannot set but still has to
    /// quote: the cap a response stopped at, the timeout a call died
    /// on, the retry count a log implies. Each row names what the
    /// value bounds and which surface changes with it. Like `config
    /// knobs` it reads no data root, no daemon and no `.env`, so the
    /// answer describes the binary rather than this machine.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "config fixed",
        "config fixed --json",
    ])]
    Fixed,
}

#[derive(clap::Subcommand, Debug)]
pub(crate) enum LibrariesAction {
    /// List every entry in the registry.
    ///
    /// A key the registry carries that this build ignores, such as a
    /// retired `default`, is reported on stderr.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries list",
        "libraries list --json",
    ])]
    List {
        /// Deprecated: use the top-level `--json` instead.
        #[arg(long, hide = true)]
        json: bool,
    },
    /// Print the per-library status card.
    ///
    /// The card is what the daemon serves over `library.info`:
    /// configured paths, embed model, vector-store shape, and catalog
    /// counts.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries info --name demo --json",
        "libraries info --name demo",
    ])]
    Info {
        /// Library short name. The global `--library` names it too; a
        /// command naming neither is refused.
        #[arg(long, value_name = "NAME")]
        name: Option<String>,
    },
    /// Retired: a registry names no default library any more.
    ///
    /// Refused with what replaced it: `--library` on every command that
    /// acts on one library, and `mount_at_start` for what a daemon
    /// mounts when it starts.
    #[command(hide = true)]
    Default {
        /// The library a registry default once named.
        name: String,
    },
    /// Mount a registered library into the running daemon.
    ///
    /// The daemon opens the library's stores, takes its data root's
    /// lock, and serves it from then on — no restart. The name has to
    /// be in the registry already; register a new root with
    /// `libraries add` first.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries mount demo",
        "libraries mount demo --json",
    ])]
    Mount {
        /// Registry name of the library to start serving.
        name: String,
    },
    /// Unmount a library, releasing its data root.
    ///
    /// The daemon stops serving the library and lets go of its root
    /// lock, so an offline command can touch that root. Refused for a
    /// library with queued work; the last mounted library unmounts too,
    /// leaving the daemon serving none.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries unmount demo",
        "libraries unmount demo --json",
    ])]
    Unmount {
        /// Registry name of the library to stop serving.
        name: String,
    },
    /// Clone the current library into a sibling at a new data root.
    ///
    /// Shares `books/` (the envelope store) via hardlinks by default,
    /// and registers the new library so `--library <name>` resolves it.
    /// The new library has no vector store; run `vectors reset` against
    /// it to rebuild under whatever model the env points at.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries fork demo-fork --data-dir /path/to/library --library demo",
        "libraries fork demo-fork --data-dir /path/to/library --yes --library demo",
    ])]
    Fork {
        /// Short name to register in the library registry.
        new_name: String,
        /// Path where the new data root lives.
        ///
        /// A relative path is resolved against the working directory.
        /// Must not already contain a library.
        #[arg(long)]
        data_dir: std::path::PathBuf,
        /// How the envelope store is shared. `hardlink` (default)
        /// keeps disk usage flat; `copy` duplicates bytes outright.
        #[arg(long, value_enum, default_value_t = CopyMode::Hardlink)]
        copy_mode: CopyMode,
        /// Skip the destructive-action confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Probe whether a path looks like a bookrack data root (read-only).
    ///
    /// Resolves locally with no daemon. Exits 0 when the path is a
    /// confirmed or probable data root, 1 when it is not (or its
    /// manifest is unreadable), and 2 for a missing or non-directory
    /// path.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries detect /path/to/library",
        "libraries detect /path/to/library --json",
    ])]
    Detect {
        /// Path to probe.
        path: std::path::PathBuf,
    },
    /// Walk a parent directory (or mounted volumes) and list the
    /// bookrack data roots found (read-only).
    ///
    /// Resolves locally with no daemon and always exits 0. Give exactly
    /// one of a parent directory or `--volumes`.
    #[command(group(clap::ArgGroup::new("scan_target").required(true).args(["parent", "volumes"])))]
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries scan /path/to/library",
        "libraries scan --volumes",
    ])]
    Scan {
        /// Parent directory whose immediate subdirectories are probed.
        parent: Option<std::path::PathBuf>,
        /// Scan mounted volumes instead of a parent directory.
        #[arg(long)]
        volumes: bool,
        /// Register every confirmed data root found. Probable roots are
        /// listed but skipped — bring those in with an explicit `add`.
        #[arg(long)]
        register: bool,
        /// Kind recorded for roots registered with `--register`,
        /// overriding what each manifest declares.
        #[arg(long, value_enum)]
        kind: Option<KindArg>,
    },
    /// Register an existing data root under an explicit name.
    ///
    /// Resolves locally with no daemon. Writes an identity manifest to
    /// the root when it has none (previewed and confirmed first, unless
    /// `--yes`), then records the registry entry. Run again on the
    /// entry's own root, it updates the entry; a name the registry
    /// gives to another root is refused, and `--repoint` moves that
    /// entry here when this root carries its identity.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries add demo /path/to/library",
        "libraries add demo /path/to/library --yes",
        "libraries add demo /path/to/library --no-mount-at-start",
        "libraries add demo /path/to/library --mount",
        "libraries add demo /path/to/moved/library --repoint",
    ])]
    Add {
        /// Registry name to record the root under. Wins over the
        /// manifest's birth name; a mismatch is a legal alias.
        name: String,
        /// Data root to register.
        path: std::path::PathBuf,
        /// Library kind for the entry, overriding the manifest's.
        #[arg(long, value_enum)]
        kind: Option<KindArg>,
        /// Free-form description for the entry.
        #[arg(long)]
        description: Option<String>,
        /// Re-mint the root's identity uuid before registering, so a
        /// copied data root registers as a distinct library.
        #[arg(long)]
        new_uuid: bool,
        /// Move the registered entry NAME to this root: the library
        /// moved. The root's manifest must record the uuid the entry
        /// caches; only the entry's data root changes, with
        /// `mount_at_start` when a flag names it. Refused for a library
        /// a running daemon serves.
        #[arg(long, conflicts_with_all = ["new_uuid", "kind", "description"])]
        repoint: bool,
        /// Ask a running daemon to mount the library once it is
        /// registered. With no daemon running, says when it is served.
        #[arg(long)]
        mount: bool,
        /// Leave the library out of the set a daemon mounts when it
        /// starts; `libraries mount` brings it in. Recorded on the entry.
        #[arg(long, conflicts_with = "mount_at_start")]
        no_mount_at_start: bool,
        /// Mount the library when a daemon starts, as an entry does by
        /// default: puts back an entry that says otherwise.
        #[arg(long)]
        mount_at_start: bool,
        /// Skip the manifest-write confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Register an existing data root under its own name.
    ///
    /// The name is taken from the root's manifest, or from the directory
    /// name when it has no manifest.
    ///
    /// Resolves locally with no daemon. Give `--name` to register under
    /// an alias when the derived name is already taken.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries register /path/to/library",
        "libraries register /path/to/library --name demo",
    ])]
    Register {
        /// Data root to register.
        path: std::path::PathBuf,
        /// Alias to register under, when the derived name collides.
        #[arg(long)]
        name: Option<String>,
        /// Library kind for the entry, overriding the manifest's.
        #[arg(long, value_enum)]
        kind: Option<KindArg>,
        /// Free-form description for the entry.
        #[arg(long)]
        description: Option<String>,
        /// Re-mint the root's identity uuid before registering.
        #[arg(long)]
        new_uuid: bool,
        /// Leave the library out of the set a daemon mounts when it
        /// starts; `libraries mount` brings it in. Recorded on the entry.
        #[arg(long, conflicts_with = "mount_at_start")]
        no_mount_at_start: bool,
        /// Mount the library when a daemon starts, as an entry does by
        /// default: puts back an entry that says otherwise.
        #[arg(long)]
        mount_at_start: bool,
        /// Skip the manifest-write confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Drop a registry entry. The data root stays on disk unless
    /// `--purge` is given.
    ///
    /// Resolves locally with no daemon. `--purge` additionally deletes
    /// the data root, gated on a confirmed/probable detect verdict and a
    /// typed confirmation.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries remove demo",
        "libraries remove demo --yes",
    ])]
    Remove {
        /// Registry name to forget.
        name: String,
        /// Also delete the data root from disk. Irreversible.
        #[arg(long)]
        purge: bool,
        /// Skip the confirmation prompt (`--purge` still requires the
        /// detect gate to pass).
        #[arg(long)]
        yes: bool,
    },
    /// Read or edit a registered library's `config.toml`.
    ///
    /// Resolves the library's data root from the registry with no
    /// daemon, then reads or edits its `config.toml` in place. With no
    /// `KEY=VALUE` arguments (and no `--unset`), prints the file. The
    /// change does not reach a running daemon until it restarts.
    ///
    /// `index_profile` is the exception: it is a data contract rather
    /// than a per-machine preference, so it is written to the library
    /// manifest and only cached in the registry entry.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries config demo",
        "libraries config demo search.top_k=8",
    ])]
    Config {
        /// Registry name whose config is read or edited.
        name: String,
        /// `KEY=VALUE` pairs to set. Accepted keys: `index_profile`,
        /// `search.top_k`, `search.weak_threshold`.
        #[arg(value_parser = parse_key_val, value_name = "KEY=VALUE")]
        sets: Vec<(String, String)>,
        /// Key to remove from the file; accepts the same keys.
        /// Repeatable. Unsetting `index_profile` clears it from the
        /// manifest and refreshes the registry entry's cached copy.
        #[arg(long, value_name = "KEY")]
        unset: Vec<String>,
    },
    /// Write a library's lost identity manifest back from the registry.
    ///
    /// For a data root that still holds the library's data and no
    /// longer carries its manifest. Resolves locally with no daemon,
    /// under the root's lock; refused for a library a running daemon
    /// serves. The uuid, kind, description, creation time, and index
    /// profile come from the registry entry. A uuid it does not cache
    /// is minted, asked first unless `--yes`; a profile it does not
    /// cache is matched to the stored vectors.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "libraries reissue demo",
        "libraries reissue demo --index-profile qwen3-0.6b-default",
    ])]
    Reissue {
        /// Registry name of the library.
        name: String,
        /// Index profile to record: the one the stored vectors were
        /// built under. On a root that carries its manifest, names back
        /// the profile a manifest naming none lost.
        #[arg(long, value_name = "NAME")]
        index_profile: Option<String>,
        /// Write the manifest under a new identity without a prompt,
        /// when the registry caches no uuid.
        #[arg(long)]
        yes: bool,
    },
}

/// Split a `KEY=VALUE` argument on its first `=`. Rejects an empty key or
/// an argument with no `=`, so clap reports the fault and exits 2 before
/// any dispatch.
fn parse_key_val(raw: &str) -> Result<(String, String), String> {
    let (key, value) = raw
        .split_once('=')
        .ok_or_else(|| format!("expected KEY=VALUE, got '{raw}'"))?;
    if key.is_empty() {
        return Err(format!("empty key in '{raw}'"));
    }
    if value.is_empty() {
        return Err(format!(
            "empty value in '{raw}'; use --unset {key} to clear a key"
        ));
    }
    Ok((key.to_string(), value.to_string()))
}

/// A native component `bookrack setup` installs.
#[derive(clap::Subcommand, Debug)]
enum SetupComponent {
    /// Install the pinned PDFium library, which PDF ingest binds.
    ///
    /// Downloads the pinned release archive, verifies its checksum, and
    /// unpacks the library into this build's managed directory; a
    /// library already there is left alone and nothing is downloaded.
    /// `--from` installs from a copy of that archive on this machine
    /// instead, for a host with no network: it passes the same checksum
    /// and replaces what is installed.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "setup pdfium",
        "setup pdfium --from /path/to/pdfium-archive.tgz",
    ])]
    Pdfium {
        /// A local copy of the pinned PDFium release archive.
        #[arg(long, value_name = "ARCHIVE")]
        from: Option<PathBuf>,
    },
    /// Install the pinned llama-server build and reranker model.
    ///
    /// Downloads whichever is missing and verifies each checksum; what
    /// is already installed is left alone. Only a library whose index
    /// profile enables a reranker stage uses them.
    #[command(after_long_help = bookrack_cli_grammar::examples![
        "setup reranker",
        "setup reranker --json",
    ])]
    Reranker,
}

/// CLI mirror of [`bookrack_config::LibraryKind`], deriving clap's
/// `ValueEnum` so `--kind` lists its choices and completes without the
/// foundational `config` crate taking a clap dependency.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub(crate) enum KindArg {
    /// A primary, long-lived library.
    Prod,
    /// A library used for testing or evaluation.
    Test,
    /// A disposable scratch library.
    Scratch,
}

impl From<KindArg> for bookrack_config::LibraryKind {
    fn from(kind: KindArg) -> Self {
        match kind {
            KindArg::Prod => bookrack_config::LibraryKind::Prod,
            KindArg::Test => bookrack_config::LibraryKind::Test,
            KindArg::Scratch => bookrack_config::LibraryKind::Scratch,
        }
    }
}

/// clap's default "did you mean" tip only sees top-level subcommand
/// names, so a user typing `bookrack ls` lands on a suggestion of
/// `bookrack logs`. This wrapper parses normally, then on a
/// `InvalidSubcommand` error checks the offending token against a
/// hand-maintained map of natural-name aliases and prints a friendlier
/// tip before exiting through clap's own renderer.
fn parse_cli_with_natural_name_hints() -> Cli {
    match <Cli as clap::Parser>::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if err.kind() == clap::error::ErrorKind::InvalidSubcommand
                && let Some(typed) = invalid_subcommand_token(&err)
                && let Some(hint) = natural_name_hint(&typed)
            {
                eprintln!("tip: did you mean {hint}?");
            }
            err.exit();
        }
    }
}

/// Pull the offending token out of clap's `InvalidSubcommand` error
/// context, or `None` if the context shape is unexpected.
fn invalid_subcommand_token(err: &clap::Error) -> Option<String> {
    err.context().find_map(|(kind, value)| {
        if matches!(kind, clap::error::ContextKind::InvalidSubcommand)
            && let clap::error::ContextValue::String(s) = value
        {
            Some(s.clone())
        } else {
            None
        }
    })
}

/// Map a natural-language guess at a command name to the real
/// invocation. Returns the hint string already shaped for the user
/// (multiple options joined with ` or `), or `None` for tokens not in
/// the table — those fall through to clap's own similarity tip.
///
/// A read with a top-level verb of its own is pointed at that verb.
/// The rest point at the `bookrack rpc call library.<tool>` proxy that
/// talks to the running daemon session, which is the whole surface
/// those reads have.
fn natural_name_hint(typed: &str) -> Option<String> {
    let suggestions: &[&str] = match typed {
        "list" | "ls" => &["`bookrack list`"],
        "find" => &["`bookrack find`"],
        "show" => &["`bookrack show book:<id>`"],
        "stats" => &["`bookrack rpc call library.stats`"],
        "categories" | "tags" => &["`bookrack rpc call library.categories`"],
        "search" | "query" => &["`bookrack search`"],
        // The paper side has a namespace, the book side does not: a
        // book is the unprefixed subject, and the verbs that narrow to
        // it take `--scope book`.
        "books" => &[
            "`bookrack list --scope book`",
            "`bookrack search --scope book`",
        ],
        // Submission is top-level on both sides: a paper goes through
        // `glean`, a book through `ingest`. Only a namespaced `ingest`
        // reaches this table, since the top-level one parses.
        "ingest" => &["`bookrack glean`", "`bookrack ingest`"],
        _ => return None,
    };
    Some(suggestions.join(" or "))
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    // First, before anything reads a variable: every later read then
    // sees one environment, whether it goes through `Config::resolve`
    // or straight to `std::env`.
    let _ = bookrack_config::load_dotenv();
    // Install the color-eyre report and panic hooks. The hooks render
    // `eyre::Report` cause chains and panics with rustc-style colored
    // prefixes when stderr is a TTY, and as plain text when it is not.
    //
    // Two default sections are suppressed because they are noise on a
    // CLI tool's predictable user-input failures (missing file, bad
    // arg, unreachable network endpoint): the `Location:` source line
    // and the `EnvSection` (which carries the `Backtrace omitted. Run
    // with RUST_BACKTRACE=1 ...` hint). These remain available on
    // panics through the panic hook itself.
    //
    // A failure to install is fatal only for the reporter — the
    // program still runs, just with the default `Debug` formatting.
    if let Err(e) = color_eyre::config::HookBuilder::default()
        .display_location_section(false)
        .display_env_section(false)
        .install()
    {
        eprintln!("bookrack: failed to install error reporter: {e}");
    }
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(err) => {
            // Typed user-error variants render as a single
            // operator-facing line and pick their own exit code, so
            // predictable failures stay quiet. `classify_eyre` walks
            // the eyre chain so `.context("...")` wrappers around an
            // RPC call still surface their JSON-RPC error code as the
            // matching CLI exit code. Anything not classifiable falls
            // through to color-eyre's full `Debug` cause chain so
            // unexpected errors stay debuggable.
            if let Some(cause) = bookrack_cli::error::classify_eyre(&err) {
                let cli_err = cause.as_cli();
                if !cli_err.is_self_reported() {
                    report_cli_error(cli_err);
                }
                std::process::ExitCode::from(cli_err.exit_code())
            } else {
                eprintln!("{err:?}");
                std::process::ExitCode::FAILURE
            }
        }
    }
}

/// Print a classified failure on stderr.
///
/// Under `--json` the whole `Problem` goes out as one object, so a
/// scripted caller gets structured output on the failure path too.
/// Otherwise the parts are stacked: the summary on the `bookrack:`
/// line, the detail indented under it, and the hint last — the place
/// a reader's eye lands, and where the next step belongs.
///
/// Errors that carry no `data` print exactly the single line they did
/// before, so nothing gains a blank second line it did not need.
// Parallel implementation: problem-rendering.
fn report_cli_error(cli_err: &bookrack_cli::error::BookrackCliError) {
    let problem = cli_err.problem_data();
    if bookrack_cli::render::ctx().output().is_json() {
        let rendered = bookrack_core::Problem {
            summary: cli_err.to_string(),
            data: problem.unwrap_or(bookrack_core::ProblemData {
                detail: None,
                hint: None,
                retryable: false,
            }),
        };
        match serde_json::to_string_pretty(&rendered) {
            Ok(json) => eprintln!("{json}"),
            Err(e) => eprintln!("bookrack: {cli_err} (error object unrenderable: {e})"),
        }
        return;
    }

    eprintln!("bookrack: {cli_err}");
    let Some(problem) = problem else { return };
    if let Some(detail) = problem.detail {
        eprintln!("  {detail}");
    }
    if let Some(hint) = problem.hint {
        eprintln!("  hint: {hint}");
    }
}

async fn run() -> Result<()> {
    let cli = parse_cli_with_natural_name_hints();

    // Install the process-wide render context from the global output
    // flags. Subcommand renderers read from `bookrack_cli::render::ctx()`
    // to decide between human and JSON formatting; legacy per-command
    // `--json` flags (kept as hidden aliases on `doctor` and
    // `libraries list`) merge into the global view at their dispatch
    // arms below.
    {
        use bookrack_cli::render::{ColorMode, OutputMode, RenderCtx};
        let output = if cli.json {
            OutputMode::Json
        } else if cli.quiet {
            OutputMode::Quiet
        } else {
            OutputMode::Human
        };
        let color = if cli.no_color {
            ColorMode::Never
        } else {
            ColorMode::Auto
        };
        if cli.no_color {
            // SAFETY: run() executes on the single startup task before
            // any subcommand spawns its own work; `set_var` is sound
            // here and propagates `NO_COLOR` to color-eyre's error
            // formatter for the remainder of the process.
            unsafe { std::env::set_var("NO_COLOR", "1") };
        }
        bookrack_cli::render::init(RenderCtx::new(output, color));
    }
    // Printed ahead of every check, so a deprecated command that then
    // fails still says what replaces it.
    for notice in deprecation_notice(&cli.command) {
        eprintln!("{notice}");
    }
    // A locally resolving command keeps its selection to itself: the
    // name is resolved through the config crate, and nothing goes on a
    // wire. A daemon-routed one hands its selection to the
    // control-plane client, which puts the name on every call it
    // prepares, and refuses a library-level call that names none
    // before it connects.
    if !selection_routing::resolves_root_locally(&cli.command) {
        bookrack_cli::library_param::init(
            cli.selection()
                .library
                .map(bookrack_cli::library_param::Selected::named),
        );
    }
    let json_global = cli.json;

    // The audit-profile gate runs ahead of every dispatch, including
    // the four below that return before the shared resolver: a global
    // flag the subcommand does not consume is refused as operator
    // input rather than parsed and discarded.
    let audit_profile = cli.audit_profile.clone();
    if audit_profile.is_some() && !accepts_audit_profile(&cli.command) {
        return Err(bookrack_cli::error::BookrackCliError::LocalUserError {
            message: "--audit-profile is only consumed by `ingest`, \
                      `dryrun`, `metadata reaudit`, and \
                      `papers metadata reaudit`; remove it for this subcommand"
                .to_string(),
        }
        .into());
    }

    // `doctor` resolves on its own — it has a daemon-running path
    // (control plane) and a daemon-not-running fallback that probes
    // the data root directly without going through `Config::resolve`,
    // so an unconfigured install surfaces as a row instead of an
    // opaque resolver bail.
    if let Command::Doctor {
        json,
        install_pdfium,
        install_reranker,
        rename_envelopes,
        close_abandoned_runs,
        dry_run,
    } = &cli.command
    {
        let healthy = cmd::cli_client::doctor::run(
            &cli.selection(),
            *json || json_global,
            *install_pdfium,
            *install_reranker,
            *rename_envelopes,
            *close_abandoned_runs,
            *dry_run,
            None,
        )
        .await?;
        // The doctor renderer already drew the per-check table plus
        // the summary line. Surface the failure through a typed
        // `BookrackCliError::DoctorUnhealthy` so the top-level reporter
        // maps it to exit code 1 without printing a redundant
        // `bookrack: …` prefix on top of the table.
        if !healthy {
            return Err(bookrack_cli::error::BookrackCliError::DoctorUnhealthy.into());
        }
        return Ok(());
    }
    if let Command::Setup { component } = &cli.command {
        return match component {
            None => bookrack_cli::setup_cmd::status(json_global),
            Some(SetupComponent::Pdfium { from }) => {
                bookrack_cli::setup_cmd::install_pdfium(from.as_deref(), json_global).await
            }
            Some(SetupComponent::Reranker) => {
                bookrack_cli::setup_cmd::install_reranker(json_global).await
            }
        };
    }
    if let Command::Init {
        data_dir,
        name,
        non_interactive,
        force: _,
        no_smoke,
    } = &cli.command
    {
        return init::run(init::Args {
            data_dir: data_dir.clone(),
            name: name.clone(),
            non_interactive: *non_interactive,
            no_smoke: *no_smoke,
        })
        .await;
    }

    // `run` owns its own configuration bootstrap (lock acquisition,
    // obs init, library warm-up). Dispatching it before the shared
    // `Config::resolve` below keeps that ownership clean and lets the
    // daemon emit its lock-conflict message without first paying the
    // resolve cost.
    if let Command::Run {
        mcp_addr,
        no_mcp,
        runtime_dir,
    } = &cli.command
    {
        let selection = cli.selection();
        return run::run_daemon(run::RunOpts {
            selection,
            mcp_addr: *mcp_addr,
            no_mcp: *no_mcp,
            runtime_dir: runtime_dir.clone(),
        })
        .await;
    }

    // `rpc` is the escape hatch onto an already-running daemon. It must
    // NOT open a database — the "no DB handle outside the scheduler"
    // invariant is what gives the daemon its single-writer
    // guarantee — so it dispatches before Config::resolve as well.
    if let Command::Rpc { action } = &cli.command {
        return cmd::cli_client::rpc::run(action, None).await;
    }

    // Every remaining write/read subcommand reaches the daemon
    // through the control plane and never touches the local data
    // root from this process. The `AuditProfile` reflection runner
    // is the lone exception — it reads compiled-in profiles and
    // needs no config.
    let selection = cli.selection();
    match cli.command {
        Command::Config { action } => match action {
            ConfigAction::Effective => {
                let daemon = cmd::cli_client::helpers::daemon_config_view(None).await;
                bookrack_cli::config_effective::run(&selection, &daemon)
            }
            ConfigAction::Knobs => bookrack_cli::config_knobs::run(),
            ConfigAction::Fixed => bookrack_cli::config_fixed::run(),
        },
        Command::AuditProfile { action } => bookrack_runtime::cmd::audit_profile::run(action),
        Command::IndexProfile { mut action } => {
            match &mut action {
                IndexProfileAction::Current { json } => *json = *json || json_global,
                IndexProfileAction::Diff { json, .. } => *json = *json || json_global,
                _ => {}
            }
            // The two verbs that act on one library take it from
            // `--library`, and are refused here when it names none.
            //
            // `apply` orchestrates control-plane calls (planning offline
            // under `--dry-run`), so it dispatches to the daemon client;
            // every other verb resolves locally.
            match action {
                IndexProfileAction::Apply {
                    name,
                    pipeline,
                    dry_run,
                    yes,
                } => {
                    cmd::cli_client::index_profile::run(
                        &name, &selection, pipeline, dry_run, yes, None,
                    )
                    .await
                }
                IndexProfileAction::Current { json } => {
                    let library = bookrack_cli::library_param::offline_library(
                        &selection,
                        "index-profile current",
                    )?;
                    bookrack_runtime::cmd::index_profile::current(library, json)
                }
                other => bookrack_runtime::cmd::index_profile::run(other),
            }
        }
        Command::Verify => cmd::cli_client::verify::run(None).await,
        Command::Libraries { mut action } => {
            if let LibrariesAction::List { json } = &mut action {
                *json = *json || json_global;
            }
            match action {
                // `list` renders the on-disk registry directly, so it
                // works with no daemon and shows every registered
                // library, not just the ones a daemon has warm. Which
                // of them a daemon does hold is a separate question,
                // asked here and answered best-effort: no daemon means
                // no column, not a column of noes.
                LibrariesAction::List { json } => {
                    if bookrack_cli::render::ctx().is_quiet() {
                        // Quiet suppresses the listing but still reads
                        // the registry, so a malformed file is reported
                        // through the exit code.
                        // root identity: registry
                        bookrack_config::list_libraries()?;
                        Ok(())
                    } else {
                        let daemon = cmd::cli_client::helpers::daemon_library_view(None).await;
                        bookrack_runtime::cmd::libraries::list(json, daemon.as_ref())
                    }
                }
                // Retired: a registry names no default library. Kept
                // hidden for one minor so a script that still runs it is
                // told what replaced it, rather than meeting an unknown
                // subcommand.
                LibrariesAction::Default { .. } => {
                    Err(bookrack_cli::error::BookrackCliError::InputRefused {
                        problem: no_default_library(),
                    }
                    .into())
                }
                // `detect` / `scan` are read-only and resolve locally,
                // never touching a daemon.
                LibrariesAction::Detect { path } => bookrack_cli::libraries_local::detect(path),
                LibrariesAction::Scan {
                    parent,
                    volumes,
                    register,
                    kind,
                } => bookrack_cli::libraries_local::scan(
                    parent,
                    volumes,
                    register,
                    kind.map(Into::into),
                ),
                // `add`, `register`, and `remove` write the registry
                // offline. What a running daemon serves is asked first,
                // best-effort: it gates a move of a served library and
                // decides the lines said about the daemon afterwards.
                LibrariesAction::Add {
                    name,
                    path,
                    kind,
                    description,
                    new_uuid,
                    repoint,
                    mount,
                    no_mount_at_start,
                    mount_at_start,
                    yes,
                } => {
                    let daemon = cmd::cli_client::helpers::daemon_library_view(None).await;
                    let registered = bookrack_cli::libraries_local::add(
                        AddRequest {
                            verb: AddVerb::Add,
                            key: Some(name),
                            path,
                            kind: kind.map(Into::into),
                            description,
                            new_uuid,
                            repoint,
                            mount_at_start: mount_at_start_choice(
                                mount_at_start,
                                no_mount_at_start,
                            ),
                            yes,
                        },
                        daemon.as_ref(),
                    )?;
                    cmd::cli_client::libraries::after_registration(
                        registered,
                        mount,
                        daemon.as_ref(),
                        None,
                    )
                    .await
                }
                LibrariesAction::Register {
                    path,
                    name,
                    kind,
                    description,
                    new_uuid,
                    no_mount_at_start,
                    mount_at_start,
                    yes,
                } => {
                    let daemon = cmd::cli_client::helpers::daemon_library_view(None).await;
                    let registered = bookrack_cli::libraries_local::add(
                        AddRequest {
                            verb: AddVerb::Register,
                            key: name,
                            path,
                            kind: kind.map(Into::into),
                            description,
                            new_uuid,
                            repoint: false,
                            mount_at_start: mount_at_start_choice(
                                mount_at_start,
                                no_mount_at_start,
                            ),
                            yes,
                        },
                        daemon.as_ref(),
                    )?;
                    cmd::cli_client::libraries::after_registration(
                        registered,
                        false,
                        daemon.as_ref(),
                        None,
                    )
                    .await
                }
                LibrariesAction::Remove { name, purge, yes } => {
                    let daemon = if purge {
                        None
                    } else {
                        cmd::cli_client::helpers::daemon_library_view(None).await
                    };
                    bookrack_cli::libraries_local::remove(name, purge, yes, daemon.as_ref())
                }
                LibrariesAction::Config { name, sets, unset } => {
                    bookrack_cli::libraries_local::config(name, sets, unset)
                }
                LibrariesAction::Reissue {
                    name,
                    index_profile,
                    yes,
                } => {
                    let daemon = cmd::cli_client::helpers::daemon_library_view(None).await;
                    let reissued = bookrack_cli::libraries_reissue::reissue(
                        bookrack_cli::libraries_reissue::ReissueRequest {
                            name,
                            index_profile,
                            yes,
                        },
                        daemon.as_ref(),
                    )
                    .await?;
                    cmd::cli_client::libraries::after_registration(
                        reissued,
                        false,
                        daemon.as_ref(),
                        None,
                    )
                    .await
                }
                other => cmd::cli_client::libraries::run(other, None).await,
            }
        }
        Command::Diagnose {
            out,
            days,
            no_scrub,
        } => cmd::cli_client::diagnose::run(out, days, no_scrub, None).await,
        Command::Ingest(args) if args.dry_run => {
            cmd::cli_client::ingest::dry_run(&selection, &args, audit_profile)
        }
        Command::Ingest(args) => cmd::cli_client::ingest::run(args, None, audit_profile).await,
        Command::Queue { action } => cmd::cli_client::queue::run(action, None).await,
        Command::Metadata { action } => {
            cmd::cli_client::metadata::run(action, None, audit_profile).await
        }
        Command::Vectors { action } => cmd::cli_client::vectors::run(action, None).await,
        Command::Corpus { action } => cmd::cli_client::corpus::run(action, None).await,
        Command::Stamps { action } => cmd::cli_client::stamps::run(action, None).await,
        Command::Remove(args) => cmd::cli_client::remove::run(args, None).await,
        Command::Papers { action } => {
            cmd::cli_client::papers::run(action, None, audit_profile).await
        }
        Command::Find(args) => cmd::cli_client::listing::find(args, None).await,
        Command::List(args) => cmd::cli_client::listing::list(args, None).await,
        Command::Search(args) => cmd::cli_client::listing::search(args, None).await,
        Command::Show { id } => cmd::cli_client::show::run(id, None).await,
        Command::Glean(args) => cmd::cli_client::papers::glean(args, None).await,
        Command::Dryrun(args) => cmd::cli_client::dryrun::run(args, None, audit_profile).await,
        Command::Distill { action } => bookrack_cli::distill_cmd::run(&selection, action).await,
        Command::Runs { action } => bookrack_cli::runs_cmd::run(&selection, action),
        Command::Retrieval { action } => bookrack_cli::retrieval_cmd::run(&selection, action),
        Command::Logs(args) => cmd::cli_client::logs::run(args, None).await,
        Command::Status => cmd::cli_client::status::run(None).await,
        Command::Quit => cmd::cli_client::quit::run(None).await,
        Command::Doctor { .. } => unreachable!("Doctor is dispatched above"),
        Command::Init { .. } => unreachable!("Init is dispatched above"),
        Command::Setup { .. } => unreachable!("Setup is dispatched above"),
        Command::Run { .. } => unreachable!("Run is dispatched above"),
        Command::Rpc { .. } => unreachable!("Rpc is dispatched above"),
    }
}

/// Closed white-list of the subcommands that consume the global
/// `--audit-profile` flag. Every other variant is rejected up front in
/// `main` so the flag cannot silently drop on a path that does not
/// thread it into the RPC params.
///
/// The match is exhaustive on purpose: when a new command joins the
/// audit-profile-aware set, the new variant fails to compile here
/// until its arm is added.
fn accepts_audit_profile(command: &Command) -> bool {
    use bookrack_cli_grammar::{PapersAction, PapersMetadataAction, WriteMetadataAction};
    match command {
        Command::Ingest(_) => true,
        Command::Glean(_) => true,
        Command::Dryrun(_) => true,
        Command::Metadata { action } => matches!(action, WriteMetadataAction::Reaudit { .. }),
        Command::Papers { action } => matches!(
            action,
            PapersAction::Metadata {
                action: PapersMetadataAction::Reaudit { .. }
            }
        ),
        Command::Config { .. }
        | Command::AuditProfile { .. }
        | Command::IndexProfile { .. }
        | Command::Verify
        | Command::Libraries { .. }
        | Command::Diagnose { .. }
        | Command::Queue { .. }
        | Command::Vectors { .. }
        | Command::Corpus { .. }
        | Command::Stamps { .. }
        | Command::Remove(_)
        | Command::Distill { .. }
        | Command::Runs { .. }
        | Command::Retrieval { .. }
        | Command::Logs(_)
        | Command::Find(_)
        | Command::List(_)
        | Command::Search(_)
        | Command::Show { .. }
        | Command::Status
        | Command::Quit
        | Command::Doctor { .. }
        | Command::Setup { .. }
        | Command::Init { .. }
        | Command::Run { .. }
        | Command::Rpc { .. } => false,
    }
}

/// The warnings a deprecated form prints on stderr before it runs,
/// each naming what replaces it; empty for every other command. One
/// invocation can carry more than one deprecated flag, and each gets
/// its own line.
fn deprecation_notice(command: &Command) -> Vec<&'static str> {
    let mut notices = Vec::new();
    if let Command::Doctor {
        install_pdfium,
        install_reranker,
        ..
    } = command
    {
        if *install_pdfium {
            notices.push(
                "warning: `bookrack doctor --install-pdfium` is deprecated; use `bookrack setup \
                 pdfium`",
            );
        }
        if *install_reranker {
            notices.push(
                "warning: `bookrack doctor --install-reranker` is deprecated; use `bookrack \
                 setup reranker`",
            );
        }
    }
    if let Command::Init { force: true, .. } = command {
        notices.push(
            "warning: `bookrack init --force` is deprecated and has no effect; a root that \
             already holds a library is registered with `bookrack libraries register <path>`",
        );
    }
    notices
}

/// The refusal the retired `libraries default` earns: a registry names
/// no default library, so there is none to set.
fn no_default_library() -> bookrack_core::Problem {
    bookrack_core::Problem::new("there is no default library any more")
        .detail(
            "A command that acts on one library names it with --library, and which libraries \
             a daemon mounts when it starts is each registry entry's mount_at_start.",
        )
        .hint(
            "Run `bookrack --library <name> ...` to act on a library, and \
             `bookrack libraries add <name> <path> --mount-at-start` to have a daemon mount it \
             when it starts.",
        )
}

/// The entry's `mount_at_start` a `libraries add` or `register` asks
/// for: one of the two exclusive flags, or neither, which leaves the
/// entry as it is.
fn mount_at_start_choice(mount_at_start: bool, no_mount_at_start: bool) -> Option<bool> {
    match (mount_at_start, no_mount_at_start) {
        (true, _) => Some(true),
        (_, true) => Some(false),
        (false, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use bookrack_cli_grammar::help_gate;
    use bookrack_config::Config;

    use super::*;
    use clap::Parser;

    #[test]
    fn selection_carries_the_flags_through() {
        let cli = Cli::try_parse_from(["bookrack", "--library", "test", "verify"])
            .expect("a lone --library parses");
        let selection = cli.selection();
        assert_eq!(selection.library.as_deref(), Some("test"));
    }

    #[test]
    fn libraries_default_parses_the_name_argument() {
        let cli = Cli::try_parse_from(["bookrack", "libraries", "default", "prod"])
            .expect("`libraries default <name>` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Default { name },
            } => assert_eq!(name, "prod"),
            _ => panic!("expected `libraries default`"),
        }
    }

    #[test]
    fn libraries_default_requires_a_name() {
        let parsed = Cli::try_parse_from(["bookrack", "libraries", "default"]);
        assert!(parsed.is_err(), "the name argument is required");
    }

    #[test]
    fn libraries_add_parses_name_path_and_flags() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "libraries",
            "add",
            "prod",
            "/roots/prod",
            "--kind",
            "test",
            "--new-uuid",
            "--yes",
        ])
        .expect("`libraries add` parses");
        match cli.command {
            Command::Libraries {
                action:
                    LibrariesAction::Add {
                        name,
                        path,
                        kind,
                        new_uuid,
                        yes,
                        ..
                    },
            } => {
                assert_eq!(name, "prod");
                assert_eq!(path, std::path::PathBuf::from("/roots/prod"));
                assert!(matches!(kind, Some(KindArg::Test)));
                assert!(new_uuid);
                assert!(yes);
            }
            _ => panic!("expected `libraries add`"),
        }
    }

    #[test]
    fn libraries_add_requires_name_and_path() {
        assert!(
            Cli::try_parse_from(["bookrack", "libraries", "add", "prod"]).is_err(),
            "add needs both a name and a path"
        );
    }

    #[test]
    fn libraries_register_takes_an_optional_alias() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "libraries",
            "register",
            "/roots/prod",
            "--name",
            "alias",
        ])
        .expect("`libraries register` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Register { path, name, .. },
            } => {
                assert_eq!(path, std::path::PathBuf::from("/roots/prod"));
                assert_eq!(name.as_deref(), Some("alias"));
            }
            _ => panic!("expected `libraries register`"),
        }
    }

    #[test]
    fn libraries_remove_parses_purge_and_yes() {
        let cli = Cli::try_parse_from(["bookrack", "libraries", "remove", "prod", "--purge"])
            .expect("`libraries remove` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Remove { name, purge, yes },
            } => {
                assert_eq!(name, "prod");
                assert!(purge);
                assert!(!yes);
            }
            _ => panic!("expected `libraries remove`"),
        }
    }

    #[test]
    fn libraries_config_parses_sets_and_unsets() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "libraries",
            "config",
            "prod",
            "search.top_k=7",
            "index_profile=fast-local",
            "--unset",
            "ollama_url",
            "--unset",
            "search.weak_threshold",
        ])
        .expect("`libraries config` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Config { name, sets, unset },
            } => {
                assert_eq!(name, "prod");
                assert_eq!(
                    sets,
                    vec![
                        ("search.top_k".to_string(), "7".to_string()),
                        ("index_profile".to_string(), "fast-local".to_string()),
                    ]
                );
                assert_eq!(
                    unset,
                    vec![
                        "ollama_url".to_string(),
                        "search.weak_threshold".to_string()
                    ]
                );
            }
            _ => panic!("expected `libraries config`"),
        }
    }

    #[test]
    fn libraries_config_prints_file_with_no_pairs() {
        let cli = Cli::try_parse_from(["bookrack", "libraries", "config", "prod"])
            .expect("`libraries config <name>` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Config { name, sets, unset },
            } => {
                assert_eq!(name, "prod");
                assert!(sets.is_empty());
                assert!(unset.is_empty());
            }
            _ => panic!("expected `libraries config`"),
        }
    }

    #[test]
    fn libraries_config_rejects_a_pair_without_equals() {
        for argv in [
            vec!["bookrack", "libraries", "config", "prod", "search.top_k"],
            vec!["bookrack", "libraries", "config", "prod", "=value"],
            vec!["bookrack", "libraries", "config", "prod", "search.top_k="],
        ] {
            let Err(err) = Cli::try_parse_from(argv.iter().copied()) else {
                panic!("a malformed pair must error: {argv:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ValueValidation,
                "argv: {argv:?}"
            );
        }
    }

    #[test]
    fn index_profile_verbs_parse() {
        for argv in [
            vec!["bookrack", "index-profile", "list"],
            vec!["bookrack", "index-profile", "list", "--json"],
            vec!["bookrack", "index-profile", "show", "qwen3-0.6b-default"],
            vec![
                "bookrack",
                "index-profile",
                "validate",
                "qwen3-0.6b-default",
            ],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    #[test]
    fn index_profile_refuses_allow_unknown_model() {
        for verb in [vec!["list"], vec!["validate", "x"]] {
            let argv: Vec<&str> = ["bookrack", "index-profile"]
                .into_iter()
                .chain(verb.iter().copied())
                .chain(["--allow-unknown-model"])
                .collect();
            let Err(err) = Cli::try_parse_from(&argv) else {
                panic!("--allow-unknown-model must not parse: {argv:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::UnknownArgument,
                "argv: {argv:?}"
            );
        }
    }

    /// The library selector on the library-selecting verbs is the
    /// global flag, accepted after the subcommand as well as before it,
    /// and it reaches the verb as a [`LibrarySelection`] rather than as
    /// a subcommand-local field. The bare form parses too, and the verb
    /// refuses it for naming no library.
    #[test]
    fn index_profile_selection_comes_from_the_global_flags() {
        for argv in [
            vec!["bookrack", "index-profile", "current"],
            vec!["bookrack", "index-profile", "current", "--json"],
        ] {
            let cli = Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
            assert!(cli.library.is_none());
            let Command::IndexProfile { action } = cli.command else {
                panic!("must parse as index-profile");
            };
            assert!(matches!(action, IndexProfileAction::Current { .. }));
        }

        // The selector, on either side of the subcommand, lands in the
        // same selection.
        for argv in [
            vec!["bookrack", "index-profile", "current", "--library", "x"],
            vec!["bookrack", "--library", "x", "index-profile", "current"],
        ] {
            let cli = Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
            assert_eq!(cli.selection().library.as_deref(), Some("x"));
        }
        // A data root is no selector: the flag is unknown on either side
        // of the subcommand.
        for argv in [
            vec!["bookrack", "index-profile", "current", "--data-dir", "/x"],
            vec!["bookrack", "--data-dir", "/x", "index-profile", "current"],
        ] {
            let Err(err) = Cli::try_parse_from(argv.iter().copied()) else {
                panic!("--data-dir must be refused: {argv:?}");
            };
            assert_eq!(err.kind(), clap::error::ErrorKind::UnknownArgument);
        }
    }

    #[test]
    fn index_profile_diff_requires_two_names() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "index-profile",
            "diff",
            "qwen3-0.6b-default",
            "qwen3-4b-quality",
        ])
        .expect("two names parse");
        let Command::IndexProfile {
            action: IndexProfileAction::Diff { a, b, json },
        } = cli.command
        else {
            panic!("must parse as diff");
        };
        assert_eq!(a, "qwen3-0.6b-default");
        assert_eq!(b, "qwen3-4b-quality");
        assert!(!json);

        let Err(err) = Cli::try_parse_from(["bookrack", "index-profile", "diff", "only-one"])
        else {
            panic!("diff must require both names");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn index_profile_apply_grammar_covers_defaults_and_pipeline_enum() {
        use bookrack_runtime::cmd::index_profile::PipelineFilter;

        // Bare form: every flag at its default.
        let cli = Cli::try_parse_from(["bookrack", "index-profile", "apply", "some-profile"])
            .expect("bare apply parses");
        let Command::IndexProfile {
            action:
                IndexProfileAction::Apply {
                    name,
                    pipeline,
                    dry_run,
                    yes,
                },
        } = cli.command
        else {
            panic!("must parse as apply");
        };
        assert_eq!(name, "some-profile");
        assert_eq!(pipeline, PipelineFilter::All);
        assert!(!dry_run);
        assert!(!yes);

        // Full form with every flag set, the library selector included.
        let cli = Cli::try_parse_from([
            "bookrack",
            "index-profile",
            "apply",
            "some-profile",
            "--library",
            "x",
            "--pipeline",
            "papers",
            "--dry-run",
            "--yes",
        ])
        .expect("full apply parses");
        assert_eq!(cli.selection().library.as_deref(), Some("x"));
        let Command::IndexProfile {
            action:
                IndexProfileAction::Apply {
                    pipeline,
                    dry_run,
                    yes,
                    ..
                },
        } = cli.command
        else {
            panic!("must parse as apply");
        };
        assert_eq!(pipeline, PipelineFilter::Papers);
        assert!(dry_run);
        assert!(yes);

        // The pipeline filter is a closed enum and the name is required.
        assert!(
            Cli::try_parse_from([
                "bookrack",
                "index-profile",
                "apply",
                "p",
                "--pipeline",
                "everything"
            ])
            .is_err()
        );
        let Err(err) = Cli::try_parse_from(["bookrack", "index-profile", "apply"]) else {
            panic!("apply must require a profile name");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn libraries_scan_accepts_register_and_kind() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "libraries",
            "scan",
            "/parent",
            "--register",
            "--kind",
            "prod",
        ])
        .expect("`libraries scan --register` parses");
        match cli.command {
            Command::Libraries {
                action: LibrariesAction::Scan { register, kind, .. },
            } => {
                assert!(register);
                assert!(matches!(kind, Some(KindArg::Prod)));
            }
            _ => panic!("expected `libraries scan`"),
        }
    }

    /// The three catalog- or store-touching repairs each return before
    /// the report path, so two at once could only resolve by statement
    /// order with the loser silently dropped. The grammar refuses the
    /// pair instead.
    #[test]
    fn doctor_repair_flags_are_mutually_exclusive() {
        for pair in [
            ["--rename-envelopes", "--close-abandoned-runs"],
            ["--close-abandoned-runs", "--rename-envelopes"],
        ] {
            let parsed = Cli::try_parse_from(["bookrack", "doctor", pair[0], pair[1]]);
            assert!(
                parsed.is_err(),
                "{pair:?} must be refused by the grammar, not resolved by order",
            );
        }
    }

    /// `--dry-run` qualifies a repair; alone it has nothing to dry-run
    /// and used to print the ordinary report as if the flag were absent.
    #[test]
    fn doctor_dry_run_requires_a_repair_flag() {
        assert!(
            Cli::try_parse_from(["bookrack", "doctor", "--dry-run"]).is_err(),
            "--dry-run with no repair flag must be refused",
        );
        for repair in ["--rename-envelopes", "--close-abandoned-runs"] {
            Cli::try_parse_from(["bookrack", "doctor", repair, "--dry-run"])
                .unwrap_or_else(|e| panic!("{repair} --dry-run must parse: {e}"));
        }
    }

    #[test]
    fn accepts_audit_profile_white_list_matches_consumers() {
        let consumers = [
            vec!["bookrack", "ingest", "/tmp/x.epub"],
            vec!["bookrack", "dryrun", "/tmp/x.epub"],
            vec!["bookrack", "metadata", "reaudit", "1"],
            vec!["bookrack", "papers", "metadata", "reaudit", "1"],
        ];
        for argv in consumers {
            let cli = Cli::try_parse_from(argv.clone()).expect("argv parses");
            assert!(
                accepts_audit_profile(&cli.command),
                "expected {argv:?} to consume --audit-profile",
            );
        }
    }

    #[test]
    fn accepts_audit_profile_rejects_unrelated_commands() {
        // Non-audit subcommands must be rejected up front when the
        // global flag is set, so the value cannot silently drop.
        let outsiders = [
            vec!["bookrack", "verify"],
            vec![
                "bookrack", "metadata", "set", "1", "--field", "title", "--value", "x",
            ],
            vec!["bookrack", "metadata", "approve", "1"],
            vec!["bookrack", "queue", "list"],
            vec!["bookrack", "vectors", "rebuild"],
            vec!["bookrack", "papers", "list"],
            vec!["bookrack", "logs", "--tail", "5"],
            // The four subcommands that dispatch before the shared
            // resolver; the gate has to sit ahead of them too.
            vec!["bookrack", "doctor"],
            vec![
                "bookrack",
                "init",
                "--non-interactive",
                "--data-dir",
                "/tmp/x",
            ],
            vec!["bookrack", "run"],
            vec!["bookrack", "rpc", "list"],
        ];
        for argv in outsiders {
            let cli = Cli::try_parse_from(argv.clone()).expect("argv parses");
            assert!(
                !accepts_audit_profile(&cli.command),
                "did not expect {argv:?} to consume --audit-profile",
            );
        }
    }

    #[test]
    fn metadata_write_subcommands_parse_through_cli() {
        for argv in [
            vec![
                "bookrack",
                "metadata",
                "set",
                "1",
                "--field",
                "title",
                "--value",
                "A New Title",
            ],
            vec![
                "bookrack",
                "metadata",
                "set",
                "1",
                "--field",
                "pub_place",
                "--value",
                "New York",
            ],
            vec![
                "bookrack",
                "metadata",
                "set",
                "1",
                "--field",
                "original_year",
                "--value",
                "1949",
            ],
            vec!["bookrack", "metadata", "clear", "1", "--field", "title"],
            vec!["bookrack", "metadata", "ack", "1", "--reason", "test"],
            vec!["bookrack", "metadata", "approve", "1"],
            vec![
                "bookrack", "metadata", "approve", "1", "--reason", "verified",
            ],
            vec![
                "bookrack",
                "metadata",
                "reject",
                "1",
                "--reason",
                "wrong file",
            ],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    #[test]
    fn ingest_refuses_the_retired_hold_flag() {
        assert!(
            Cli::try_parse_from(["bookrack", "ingest", "/x/book.epub", "--hold-for-metadata"])
                .is_err(),
            "--hold-for-metadata must be refused by the grammar"
        );
    }

    #[test]
    fn ingest_accepts_priority_flag() {
        Cli::try_parse_from(["bookrack", "ingest", "/x/book.epub", "--priority", "high"])
            .expect("the flag parses");
    }

    /// The OCR intake entry points are not part of the grammar: the
    /// `intake` group, and the `doctor` repair for its derivation edge.
    #[test]
    fn the_ocr_intake_entry_points_do_not_parse() {
        for argv in [
            &[
                "bookrack",
                "intake",
                "ocr",
                "/x/out.md",
                "--from-pdf",
                "/x/scan.pdf",
            ][..],
            &["bookrack", "intake", "list-ocr-pending"],
            &["bookrack", "doctor", "--backfill-ocr-derivation"],
        ] {
            assert!(
                Cli::try_parse_from(argv.iter().copied()).is_err(),
                "{argv:?} must be refused by the grammar",
            );
        }
    }

    /// `metadata advance` is not part of the grammar.
    #[test]
    fn metadata_advance_does_not_parse() {
        assert!(
            Cli::try_parse_from(["bookrack", "metadata", "advance", "1"]).is_err(),
            "metadata advance must be refused by the grammar",
        );
    }

    #[test]
    fn dryrun_subcommand_parses() {
        for argv in [
            vec!["bookrack", "dryrun", "/x"],
            vec!["bookrack", "dryrun", "/x", "--stdout"],
            vec!["bookrack", "dryrun", "/x", "--no-chunk"],
            vec!["bookrack", "dryrun", "/x", "--out", "/tmp/r.jsonl"],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    // The behavioural coverage of `run_metadata_*` lives in
    // `crates/ops/tests/metadata_writes.rs`, where the logic itself sits.
    // The CLI handlers here are thin shells that hand the request off to
    // `bookrack_ops::writes::metadata::*`.

    #[test]
    fn natural_name_hints_cover_the_common_typos_from_the_test_report() {
        for (typed, expected) in [
            ("list", "`bookrack list`"),
            ("ls", "`bookrack list`"),
            ("find", "`bookrack find`"),
            ("show", "`bookrack show book:<id>`"),
            // The reads with no verb of their own, so the lines that
            // still point at the proxy.
            ("stats", "`bookrack rpc call library.stats`"),
            ("categories", "`bookrack rpc call library.categories`"),
            ("tags", "`bookrack rpc call library.categories`"),
            ("search", "`bookrack search`"),
            ("query", "`bookrack search`"),
            // The namespace the book side deliberately does not have.
            (
                "books",
                "`bookrack list --scope book` or `bookrack search --scope book`",
            ),
            // A namespaced `ingest`: both submission verbs are top-level.
            ("ingest", "`bookrack glean` or `bookrack ingest`"),
        ] {
            assert_eq!(natural_name_hint(typed).as_deref(), Some(expected));
        }

        // Tokens not in the table fall through to clap's similarity tip;
        // returning None is how we signal that.
        assert_eq!(natural_name_hint("nope"), None);
        assert_eq!(natural_name_hint(""), None);
    }

    #[test]
    fn rpc_call_takes_the_method_and_an_optional_params_token() {
        let Command::Rpc { action } =
            Cli::try_parse_from(["bookrack", "rpc", "call", "library.info", "{}"])
                .expect("method plus params parses")
                .command
        else {
            panic!("`rpc call` must parse into Command::Rpc");
        };
        assert_eq!(
            action,
            RpcAction::Call {
                method: "library.info".to_string(),
                params: Some("{}".to_string()),
            }
        );

        let Command::Rpc { action } =
            Cli::try_parse_from(["bookrack", "rpc", "call", "daemon.version"])
                .expect("a bare method parses")
                .command
        else {
            panic!("`rpc call` must parse into Command::Rpc");
        };
        assert_eq!(
            action,
            RpcAction::Call {
                method: "daemon.version".to_string(),
                params: None,
            }
        );
    }

    /// `rpc list` and `rpc call` are named subcommands rather than a
    /// var-arg method token, so clap's own similarity tip covers a
    /// mistyped action and the binary carries no did-you-mean table for
    /// this surface.
    #[test]
    fn a_mistyped_rpc_action_is_answered_by_claps_similarity_tip() {
        let rendered = match Cli::try_parse_from(["bookrack", "rpc", "lsit"]) {
            Ok(_) => panic!("`lsit` is not an action"),
            Err(err) => err.to_string(),
        };
        assert!(rendered.contains("list"), "{rendered}");
    }

    /// The `papers` namespace has no `ingest` leaf: clap refuses
    /// `papers ingest` as an unknown subcommand rather than routing it
    /// anywhere.
    #[test]
    fn papers_ingest_does_not_parse() {
        let argv = ["bookrack", "papers", "ingest", "/x/paper.pdf"];
        let Err(err) = Cli::try_parse_from(argv) else {
            panic!("`papers ingest` must not parse: {argv:?}");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
    }

    /// Each `glean` flag lands in its own field of the argument bundle,
    /// and an unpassed flag stays off.
    #[test]
    fn glean_carries_path_and_flags() {
        let glean = |argv: &[&str]| {
            let full: Vec<&str> = ["bookrack", "glean"].iter().chain(argv).copied().collect();
            match Cli::try_parse_from(&full).expect("glean parses").command {
                Command::Glean(args) => args,
                _ => panic!("`glean` must parse into Command::Glean: {full:?}"),
            }
        };

        let args = glean(&["/x/paper.pdf", "--force", "--priority", "high"]);
        assert_eq!(args.path, std::path::Path::new("/x/paper.pdf"));
        assert!(args.force);
        assert_eq!(args.priority.as_deref(), Some("high"));
        assert!(!args.recursive);
        assert!(!args.no_wait);

        let args = glean(&["/x/papers/", "--recursive", "--no-wait"]);
        assert_eq!(args.path, std::path::Path::new("/x/papers/"));
        assert!(args.recursive && args.no_wait);
        assert!(!args.force);
        assert_eq!(args.priority, None);
    }

    #[test]
    fn remove_subcommand_parses() {
        for argv in [
            vec!["bookrack", "remove", "42"],
            vec!["bookrack", "remove", "42", "--dry-run"],
            vec!["bookrack", "remove", "42", "--yes"],
            vec!["bookrack", "remove", "--sha", "deadbeef"],
            vec!["bookrack", "remove", "--sha", "deadbeef", "--dry-run"],
            vec!["bookrack", "papers", "remove", "42"],
            vec!["bookrack", "papers", "remove", "--sha", "deadbeef", "--yes"],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    #[test]
    fn remove_requires_a_locator() {
        for argv in [
            vec!["bookrack", "remove"],
            vec!["bookrack", "remove", "--dry-run"],
            vec!["bookrack", "papers", "remove"],
            vec!["bookrack", "papers", "remove", "--dry-run"],
        ] {
            let Err(err) = Cli::try_parse_from(argv.iter().copied()) else {
                panic!("an empty selector must error: {argv:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "argv: {argv:?}"
            );
        }
    }

    #[test]
    fn vectors_drop_accepts_yes_flag() {
        for argv in [
            vec!["bookrack", "vectors", "drop"],
            vec!["bookrack", "vectors", "drop", "--yes"],
            vec!["bookrack", "papers", "vectors", "drop"],
            vec!["bookrack", "papers", "vectors", "drop", "--yes"],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    #[test]
    fn verify_short_circuits_on_an_uninitialised_data_dir() {
        // A freshly mkdir'd data directory has no catalog.db on disk
        // yet. Verify must NOT try to open one (that would create an
        // empty file and then fail schema verification), and must NOT
        // open corpus.db either (that would write tables into a store
        // verify is supposed to only read).
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::new(tmp.path().to_path_buf());
        let report = bookrack_ops::reads::verify::build_verify_report(&cfg);
        assert!(report.not_initialised);
        assert!(!report.books.catalog_schema_ok);
        assert!(report.books.catalog_schema_error.is_none());
        assert!(!report.books.corpus_schema_ok);
        assert!(report.books.corpus_schema_error.is_none());
        assert!(report.books.vectors_built_at_chunk_count.is_none());
        // The data dir is unchanged — no stores were created as a
        // side effect of the verify call.
        assert!(!cfg.catalog_db().exists());
        assert!(!cfg.corpus_db().exists());
    }

    #[test]
    fn remove_rejects_both_intake_id_and_sha_together() {
        // The `--sha` and positional id select the same target two
        // different ways; supplying both is a user error.
        for argv in [
            vec!["bookrack", "remove", "42", "--sha", "abc"],
            vec!["bookrack", "papers", "remove", "42", "--sha", "abc"],
        ] {
            let Err(err) = Cli::try_parse_from(argv.iter().copied()) else {
                panic!("the two selectors must not be combined: {argv:?}");
            };
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::ArgumentConflict,
                "argv: {argv:?}"
            );
        }
    }

    /// The token an unknown subcommand carries is what the hint table
    /// is keyed on, so it has to survive extraction verbatim.
    ///
    /// `ls` is the sample because it is a name an operator types and
    /// this surface does not carry — the hint table answers it, and
    /// unlike `list` it is not a spelling a verb could take over.
    #[test]
    fn invalid_subcommand_token_extracts_the_offending_string() {
        let Err(err) = Cli::try_parse_from(["bookrack", "ls"]) else {
            panic!("`ls` is not a valid subcommand and must error");
        };
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidSubcommand);
        assert_eq!(invalid_subcommand_token(&err).as_deref(), Some("ls"));
    }

    #[test]
    fn diagnose_subcommand_parses() {
        for argv in [
            vec!["bookrack", "diagnose"],
            vec!["bookrack", "diagnose", "--days", "14"],
            vec!["bookrack", "diagnose", "--no-scrub"],
            vec!["bookrack", "diagnose", "--out", "/tmp/d.tar.gz"],
            vec![
                "bookrack",
                "diagnose",
                "--out",
                "/tmp/d.tar.gz",
                "--days",
                "3",
                "--no-scrub",
            ],
        ] {
            Cli::try_parse_from(argv.iter().copied())
                .unwrap_or_else(|_| panic!("argv must parse: {argv:?}"));
        }
    }

    #[test]
    fn diagnose_default_days_is_seven() {
        let cli = Cli::try_parse_from(["bookrack", "diagnose"]).expect("parse");
        let Command::Diagnose { days, no_scrub, .. } = cli.command else {
            panic!("expected the Diagnose variant");
        };
        assert_eq!(days, 7);
        assert!(!no_scrub);
    }

    #[test]
    fn diagnose_emits_a_bundle_at_the_explicit_out_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let data_dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(data_dir.join("logs")).unwrap();
        let cfg = Config::new(data_dir);
        let out = tmp.path().join("custom.tar.gz");
        bookrack_runtime::cmd::diagnose::run(&cfg, Some(out.clone()), 7, false).expect("collect");
        assert!(out.exists());
    }

    /// The hand-written "Accepted keys" enumeration in the `libraries
    /// config` help must stay in lockstep with [`ROOT_CONFIG_KEYS`]:
    /// every key the runtime accepts appears in the help text.
    #[test]
    fn libraries_config_help_lists_every_root_config_key() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        let libraries = cmd
            .find_subcommand("libraries")
            .expect("libraries subcommand exists");
        let config = libraries
            .find_subcommand("config")
            .expect("libraries config subcommand exists");
        let help = config
            .get_arguments()
            .find(|arg| arg.get_id() == "sets")
            .expect("libraries config has the sets argument")
            .get_help()
            .expect("the sets argument documents its keys")
            .to_string();
        for key in bookrack_config::ROOT_CONFIG_KEYS {
            assert!(
                help.contains(key),
                "libraries config help does not list accepted key {key:?}: {help}",
            );
        }
    }

    /// Top-level command names the surface's own classification accounts
    /// for: process lifecycle, configuration, a pipeline verb, a namespace,
    /// or an observation command.
    const TOP_LEVEL_BY_DESIGN: &[&str] = &[
        "audit-profile",
        "config",
        "corpus",
        "diagnose",
        "distill",
        "doctor",
        "dryrun",
        "find",
        "glean",
        "ingest",
        "init",
        "libraries",
        "list",
        "logs",
        "metadata",
        "papers",
        "queue",
        "quit",
        "remove",
        "rpc",
        "run",
        "search",
        "runs",
        "setup",
        "show",
        "stamps",
        "status",
        "vectors",
        "verify",
    ];

    /// Top-level command names that entered the surface without a place in
    /// that classification. Filing a name here records that the surface
    /// grew ahead of its own shape; it is not an approval, and the bucket
    /// is meant to shrink.
    const TOP_LEVEL_BY_ACCRETION: &[&str] = &["index-profile", "retrieval"];

    /// Every command that owns subcommands, keyed by the full invocation
    /// path, with the number of subcommands it owns directly. A new leaf
    /// is a new help page, and a help page is a surface commitment, so the
    /// tree's shape is pinned here rather than left to grow silently.
    const SUBCOMMAND_COUNTS: &[(&str, usize)] = &[
        ("bookrack", 31),
        ("bookrack audit-profile", 3),
        ("bookrack config", 3),
        ("bookrack corpus", 1),
        ("bookrack distill", 4),
        ("bookrack index-profile", 6),
        ("bookrack libraries", 13),
        ("bookrack metadata", 9),
        ("bookrack papers", 12),
        ("bookrack papers corpus", 1),
        ("bookrack papers metadata", 10),
        ("bookrack papers stamps", 1),
        ("bookrack papers vectors", 4),
        ("bookrack queue", 7),
        ("bookrack retrieval", 2),
        ("bookrack rpc", 2),
        ("bookrack runs", 2),
        ("bookrack setup", 2),
        ("bookrack stamps", 1),
        ("bookrack vectors", 4),
    ];

    /// Collects `(invocation path, direct subcommand count)` for every
    /// command in the tree that owns subcommands. clap's generated `help`
    /// pseudo-subcommand is skipped: it is inserted by `Command::build`,
    /// so whether it is present depends on how the tree was obtained
    /// rather than on the command surface. Hidden commands are kept —
    /// hiding a command must not be a way past the gate.
    fn subcommand_counts(cmd: &clap::Command, path: &str, out: &mut Vec<(String, usize)>) {
        let children: Vec<&clap::Command> = cmd
            .get_subcommands()
            .filter(|sub| sub.get_name() != "help")
            .collect();
        if children.is_empty() {
            return;
        }
        out.push((path.to_string(), children.len()));
        for child in children {
            subcommand_counts(child, &format!("{path} {}", child.get_name()), out);
        }
    }

    /// The top-level command names are a compatibility surface: adding one
    /// widens what an operator is offered, and every name has to be
    /// answerable for.
    #[test]
    fn the_top_level_command_set_is_exactly_the_two_recorded_buckets() {
        use clap::CommandFactory;

        let by_design: BTreeSet<&str> = TOP_LEVEL_BY_DESIGN.iter().copied().collect();
        let by_accretion: BTreeSet<&str> = TOP_LEVEL_BY_ACCRETION.iter().copied().collect();
        assert_eq!(
            by_design.len(),
            TOP_LEVEL_BY_DESIGN.len(),
            "TOP_LEVEL_BY_DESIGN holds a duplicate name"
        );
        assert_eq!(
            by_accretion.len(),
            TOP_LEVEL_BY_ACCRETION.len(),
            "TOP_LEVEL_BY_ACCRETION holds a duplicate name"
        );
        let both: Vec<&&str> = by_design.intersection(&by_accretion).collect();
        assert!(
            both.is_empty(),
            "a command is filed in both buckets: {both:?}"
        );

        let expected: BTreeSet<&str> = by_design.union(&by_accretion).copied().collect();
        let cli = Cli::command();
        let actual: BTreeSet<&str> = cli
            .get_subcommands()
            .map(|sub| sub.get_name())
            .filter(|name| *name != "help")
            .collect();
        let added: Vec<&&str> = actual.difference(&expected).collect();
        let removed: Vec<&&str> = expected.difference(&actual).collect();
        assert!(
            added.is_empty() && removed.is_empty(),
            "the top-level command set changed — this is a minor version bump, \
             and a top-level name is a surface decision rather than an \
             implementation detail. File each new name into TOP_LEVEL_BY_DESIGN \
             when the surface's existing classification has a place for it, or \
             into TOP_LEVEL_BY_ACCRETION when it does not, and record the change \
             in CHANGELOG.md. Added: {added:?}; no longer present: {removed:?}"
        );
    }

    /// Commands kept on the surface through their deprecation period: the
    /// invocation path, the command that replaces it, and arguments both
    /// accept. Each is removed in the minor release after the one that
    /// deprecates it.
    const DEPRECATED: &[(&str, &str, &[&str])] = &[];

    /// Flags kept through their deprecation period: an invocation that
    /// carries the flag, and the command that replaces it.
    const DEPRECATED_FLAGS: &[(&[&str], &str)] = &[
        (&["doctor", "--install-pdfium"], "setup pdfium"),
        (&["doctor", "--install-reranker"], "setup reranker"),
    ];

    /// Flags kept through their deprecation period that no longer do
    /// anything: an invocation that carries the flag, and the command
    /// that does what the flag was for.
    const INERT_FLAGS: &[(&[&str], &str)] = &[(&["init", "--force"], "libraries register")];

    /// Collects `(invocation path, summary)` for every command in the
    /// tree, clap's generated `help` pseudo-subcommand excepted.
    fn summaries(cmd: &clap::Command, path: &str, out: &mut BTreeMap<String, String>) {
        for sub in cmd.get_subcommands().filter(|sub| sub.get_name() != "help") {
            let sub_path = if path.is_empty() {
                sub.get_name().to_string()
            } else {
                format!("{path} {}", sub.get_name())
            };
            let about = sub.get_about().map(ToString::to_string).unwrap_or_default();
            out.insert(sub_path.clone(), about);
            summaries(sub, &sub_path, out);
        }
    }

    /// A deprecated command is recorded in two places that have to agree:
    /// `DEPRECATED` here, and a summary starting `Deprecated:` that points
    /// at its replacement, which is what `--help` shows wherever the
    /// command is listed.
    #[test]
    fn the_deprecated_commands_are_exactly_those_whose_summary_says_so() {
        use clap::CommandFactory;

        let mut by_path = BTreeMap::new();
        summaries(&Cli::command(), "", &mut by_path);
        let recorded: BTreeSet<&str> = DEPRECATED.iter().map(|(path, _, _)| *path).collect();
        assert_eq!(
            recorded.len(),
            DEPRECATED.len(),
            "DEPRECATED holds a duplicate path"
        );
        let marked: BTreeSet<&str> = by_path
            .iter()
            .filter(|(_, about)| about.to_ascii_lowercase().starts_with("deprecated"))
            .map(|(path, _)| path.as_str())
            .collect();
        assert_eq!(
            marked, recorded,
            "the commands whose summary says they are deprecated differ from \
             DEPRECATED; a deprecated command carries both"
        );
        for (path, replacement, _) in DEPRECATED {
            let about = &by_path[*path];
            let wanted = format!("Deprecated: use `bookrack {replacement}`");
            assert!(
                about.starts_with(&wanted),
                "the summary of `{path}` is {about:?}; it starts with {wanted:?}"
            );
            assert!(
                by_path.contains_key(*replacement) && !marked.contains(replacement),
                "`{path}` points at `{replacement}`, which is not a live command"
            );
        }
    }

    /// The deprecated form warns and names its replacement; the
    /// replacement, given the same arguments, does not warn.
    #[test]
    fn a_deprecated_command_names_its_replacement_and_the_replacement_is_silent() {
        for (path, replacement, args) in DEPRECATED {
            let argv = |command: &str| -> Vec<String> {
                std::iter::once("bookrack")
                    .chain(command.split(' '))
                    .chain(args.iter().copied())
                    .map(String::from)
                    .collect()
            };
            let old = Cli::try_parse_from(argv(path)).expect("the deprecated form parses");
            let notices = deprecation_notice(&old.command);
            let [notice] = notices.as_slice() else {
                panic!("`{path}` prints {} deprecation warnings", notices.len());
            };
            assert!(
                notice.starts_with("warning: ")
                    && notice.contains(&format!("`bookrack {path}`"))
                    && notice
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .contains(&format!("`bookrack {replacement}`")),
                "the warning names the command and its replacement: {notice:?}"
            );
            let new = Cli::try_parse_from(argv(replacement)).expect("the replacement parses");
            assert!(
                deprecation_notice(&new.command).is_empty(),
                "`{replacement}` is not deprecated"
            );
        }
    }

    /// A deprecated flag warns and names its replacement, and the
    /// replacement parses and does not warn.
    #[test]
    fn a_deprecated_flag_names_its_replacement_and_the_replacement_is_silent() {
        for (argv, replacement) in DEPRECATED_FLAGS {
            let old = Cli::try_parse_from(std::iter::once("bookrack").chain(argv.iter().copied()))
                .expect("the deprecated form parses");
            let notices = deprecation_notice(&old.command);
            let [notice] = notices.as_slice() else {
                panic!("{argv:?} prints {} deprecation warnings", notices.len());
            };
            let flat = notice.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                flat.starts_with("warning: ")
                    && flat.contains(&format!("`bookrack {}`", argv.join(" ")))
                    && flat.contains(&format!("`bookrack {replacement}`")),
                "the warning names the flag and its replacement: {notice:?}"
            );
            let new =
                Cli::try_parse_from(std::iter::once("bookrack").chain(replacement.split(' ')))
                    .expect("the replacement parses");
            assert!(
                deprecation_notice(&new.command).is_empty(),
                "`{replacement}` is not deprecated"
            );
        }
    }

    /// An inert flag warns that it does nothing and names the command
    /// that does what it was for; the same invocation without it does
    /// not warn.
    #[test]
    fn an_inert_flag_says_it_has_no_effect_and_where_to_go_instead() {
        for (argv, instead) in INERT_FLAGS {
            let old = Cli::try_parse_from(std::iter::once("bookrack").chain(argv.iter().copied()))
                .expect("the deprecated form parses");
            let notices = deprecation_notice(&old.command);
            let [notice] = notices.as_slice() else {
                panic!("{argv:?} prints {} deprecation warnings", notices.len());
            };
            let flat = notice.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                flat.starts_with(&format!(
                    "warning: `bookrack {}` is deprecated and has no effect",
                    argv.join(" ")
                )) && flat.contains(&format!("`bookrack {instead} ")),
                "the warning names the flag and the command to use: {notice:?}"
            );
            let (_, without) = argv.split_last().expect("a command and its flag");
            let plain =
                Cli::try_parse_from(std::iter::once("bookrack").chain(without.iter().copied()))
                    .expect("the command parses without the flag");
            assert!(deprecation_notice(&plain.command).is_empty(), "{without:?}");
        }
    }

    /// Two deprecated flags on one invocation each get their own line.
    #[test]
    fn each_deprecated_flag_on_one_invocation_is_warned_about() {
        let cli = Cli::try_parse_from([
            "bookrack",
            "doctor",
            "--install-pdfium",
            "--install-reranker",
        ])
        .expect("both flags parse");
        let notices = deprecation_notice(&cli.command);
        assert_eq!(notices.len(), 2, "{notices:?}");
        assert!(notices[0].contains("--install-pdfium"), "{notices:?}");
        assert!(notices[1].contains("--install-reranker"), "{notices:?}");

        let plain = Cli::try_parse_from(["bookrack", "doctor"]).expect("doctor parses");
        assert!(deprecation_notice(&plain.command).is_empty());
    }

    /// How an explicit library selection reaches a command: as a switch
    /// into a data root the command resolves itself, or as an assertion
    /// about the library a running daemon serves.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Reach {
        Local,
        Routed,
    }

    /// One representative invocation per side of
    /// [`selection_routing::resolves_root_locally`], keyed by the argv a
    /// caller would type. Namespaces that span both sides carry a row
    /// each: `libraries` splits by verb, `index-profile apply` and
    /// `ingest --rule` by `--dry-run`.
    ///
    /// The table mirrors the classification rather than deriving from
    /// it, which is what lets the two be compared; the comparison runs
    /// each row through the real parser and the real classifier.
    const ROUTING_CASES: &[(&[&str], Reach)] = &[
        (&["audit-profile", "list"], Reach::Local),
        (&["config", "effective"], Reach::Local),
        (&["config", "knobs"], Reach::Local),
        (&["config", "fixed"], Reach::Local),
        (&["corpus", "rebuild"], Reach::Routed),
        (&["diagnose"], Reach::Routed),
        (&["distill", "list"], Reach::Local),
        (&["doctor"], Reach::Routed),
        (&["dryrun", "/tmp/book.epub"], Reach::Routed),
        (&["find"], Reach::Routed),
        (&["glean", "/tmp/paper.pdf"], Reach::Routed),
        (&["index-profile", "list"], Reach::Local),
        (
            &["index-profile", "apply", "demo", "--dry-run"],
            Reach::Local,
        ),
        (&["index-profile", "apply", "demo"], Reach::Routed),
        (&["ingest", "/tmp/book.epub"], Reach::Routed),
        (&["ingest", "--rule", "/tmp/rule.toml"], Reach::Routed),
        (
            &["ingest", "--rule", "/tmp/rule.toml", "--dry-run"],
            Reach::Local,
        ),
        (&["init"], Reach::Local),
        (&["setup"], Reach::Local),
        (&["setup", "pdfium"], Reach::Local),
        (&["libraries", "detect", "/tmp/library"], Reach::Local),
        (&["libraries", "reissue", "demo"], Reach::Local),
        (&["libraries", "list"], Reach::Routed),
        (&["libraries", "mount", "demo"], Reach::Routed),
        (&["libraries", "unmount", "demo"], Reach::Routed),
        (&["list"], Reach::Routed),
        (&["logs"], Reach::Routed),
        (&["metadata", "reaudit", "1"], Reach::Routed),
        (&["papers", "list"], Reach::Routed),
        (&["queue", "list"], Reach::Routed),
        (&["quit"], Reach::Routed),
        (&["remove", "1"], Reach::Routed),
        (&["retrieval", "list"], Reach::Local),
        (&["rpc", "list"], Reach::Routed),
        (&["search", "a sample phrase"], Reach::Routed),
        (&["run"], Reach::Local),
        (&["runs", "list"], Reach::Local),
        (&["show", "book:12"], Reach::Routed),
        (&["stamps", "reconcile"], Reach::Routed),
        (&["status"], Reach::Routed),
        (&["vectors", "reset"], Reach::Routed),
        (&["verify"], Reach::Routed),
    ];

    /// The routing classification and the top-level whitelist are two
    /// tables at two granularities — the whitelist names commands, the
    /// classification splits some of them by verb — so neither can be
    /// generated from the other. What has to hold is that they cover the
    /// same set of commands: a name the classification never mentions is
    /// a command whose selection semantics nobody decided, and a name
    /// only the classification knows is a stale row.
    #[test]
    fn the_routing_table_and_the_top_level_whitelist_name_the_same_commands() {
        let routed: BTreeSet<&str> = ROUTING_CASES.iter().map(|(argv, _)| argv[0]).collect();
        let whitelisted: BTreeSet<&str> = TOP_LEVEL_BY_DESIGN
            .iter()
            .chain(TOP_LEVEL_BY_ACCRETION)
            .copied()
            .collect();

        let unclassified: Vec<&&str> = whitelisted.difference(&routed).collect();
        let stale: Vec<&&str> = routed.difference(&whitelisted).collect();
        assert!(
            unclassified.is_empty() && stale.is_empty(),
            "the routing classification and the top-level command surface \
             disagree. Every top-level command has to be filed on one side \
             of `selection_routing::resolves_root_locally` and carry a row \
             here. Not classified: {unclassified:?}; classified but no \
             longer a command: {stale:?}"
        );
    }

    /// The table above is only worth having if it is checked against the
    /// classifier it mirrors, through the parser an operator's argv goes
    /// through.
    #[test]
    fn every_recorded_invocation_reaches_the_side_the_table_records() {
        for (argv, expected) in ROUTING_CASES {
            let full: Vec<&str> = std::iter::once("bookrack")
                .chain(argv.iter().copied())
                .collect();
            let cli = Cli::try_parse_from(&full)
                .unwrap_or_else(|err| panic!("{argv:?} does not parse: {err}"));
            let reach = if selection_routing::resolves_root_locally(&cli.command) {
                Reach::Local
            } else {
                Reach::Routed
            };
            assert_eq!(
                reach, *expected,
                "{argv:?} is classified {reach:?} but the table records {expected:?}"
            );
        }
    }

    /// A new subcommand is a new help page, and every help page carries the
    /// same obligations as the ones already there.
    #[test]
    fn every_namespace_owns_the_recorded_number_of_subcommands() {
        use clap::CommandFactory;

        let recorded: BTreeMap<&str, usize> = SUBCOMMAND_COUNTS.iter().copied().collect();
        assert_eq!(
            recorded.len(),
            SUBCOMMAND_COUNTS.len(),
            "SUBCOMMAND_COUNTS holds a duplicate path"
        );

        let cli = Cli::command();
        let mut walked = Vec::new();
        subcommand_counts(&cli, cli.get_name(), &mut walked);
        let live: BTreeMap<&str, usize> = walked.iter().map(|(p, n)| (p.as_str(), *n)).collect();

        let diff: Vec<(&str, Option<usize>, Option<usize>)> = recorded
            .keys()
            .chain(live.keys())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|path| (*path, recorded.get(path).copied(), live.get(path).copied()))
            .filter(|(_, want, got)| want != got)
            .collect();
        assert!(
            diff.is_empty(),
            "the subcommand tree changed shape, reported as \
             (path, recorded, live): {diff:?}. Update SUBCOMMAND_COUNTS to \
             match, and record the new or removed commands in CHANGELOG.md"
        );
    }

    /// The gate's rules live in `bookrack_cli_grammar::help_gate` so
    /// that this crate, the grammar crate, and the runtime crate can
    /// each run them under the daily narrowed gate. This entry point
    /// is the only one that sees the whole tree: the summary and
    /// example rules run here over every command the binary offers,
    /// including the ones defined in this crate that no mirror mounts.
    #[test]
    fn the_command_surface_obeys_the_help_gate() {
        use clap::CommandFactory;

        let cli = Cli::command();
        let violations = help_gate::audit_tree(&cli, help_gate::Scope::WholeBinary);
        assert!(
            violations.is_empty(),
            "the help gate rejected the command surface:{}",
            help_gate::report(&violations)
        );
        let defects = help_gate::policy_defects();
        assert!(
            defects.is_empty(),
            "the help gate's own constants are malformed: {defects:?}"
        );
        let unclaimed = help_gate::unclaimed_debt(&cli);
        assert!(
            unclaimed.is_empty(),
            "these paths are filed as owing examples but no command answers to \
             them — a rename left the list behind: {unclaimed:?}"
        );
        let recorded: Vec<String> = help_gate::GLOBAL_ARG_IDS
            .iter()
            .map(|id| (*id).to_string())
            .collect();
        assert_eq!(
            help_gate::declared_global_ids(&cli),
            recorded,
            "the binary's global flags and GLOBAL_ARG_IDS have diverged. The two \
             mirrored gate points cannot read `is_global_set()`, so they measure \
             the shadowing rule against that constant; a global it does not name \
             is unenforced everywhere but here"
        );
    }

    /// An example is a string until something parses it. Without this
    /// the gate accepts `$ bookrack books search "sample"` — a command
    /// that does not exist — and the drift it exists to prevent simply
    /// moves into the examples. Only this crate can run the check: the
    /// parser is the binary's own `Cli`, which the grammar crate
    /// cannot reach. Parsing is all it proves: the example is a legal
    /// invocation today, not one that succeeds against a library.
    #[test]
    fn every_example_is_a_command_the_binary_still_accepts() {
        use clap::CommandFactory;

        let cli = Cli::command();
        let mut rejected: Vec<String> = Vec::new();
        for (path, invocation) in help_gate::examples_in_tree(&cli) {
            if help_gate::is_parse_exempt(&path) {
                continue;
            }
            let Ok(tokens) = help_gate::split_example(&invocation) else {
                rejected.push(format!("{invocation} (unbalanced quotes)"));
                continue;
            };
            let argv = std::iter::once("bookrack".to_string()).chain(tokens);
            if let Err(err) = Cli::try_parse_from(argv) {
                rejected.push(format!("{invocation} ({})", err.kind()));
            }
        }
        assert!(
            rejected.is_empty(),
            "these examples no longer parse. An example that names a command or \
             a flag the surface has dropped documents something that does not \
             exist: {rejected:?}"
        );
    }

    /// The control-plane methods each daemon-routed command with
    /// examples sends, keyed by the command path
    /// `help_gate::examples_in_tree` yields. Every such path has a row,
    /// so a new command fails the gate below until it is filed here;
    /// whether a method acts on one library is read from the method
    /// table, and whether an invocation reaches the daemon at all from
    /// `selection_routing`, not written here. `index-profile apply`
    /// sends its actions under the library its plan resolved, and `rpc
    /// call` the method its example names.
    const SENT_BY_COMMAND: &[(&str, &[&str])] = &[
        ("corpus rebuild", &["corpus.rebuild"]),
        ("diagnose", &["diagnose.run"]),
        ("doctor", &["doctor.gather"]),
        ("dryrun", &["dryrun"]),
        ("find", &["library.find_books", "library.find_papers"]),
        ("glean", &["glean.submit"]),
        ("index-profile apply", &[]),
        ("ingest", &["ingest.submit"]),
        ("libraries fork", &["library.fork"]),
        ("libraries info", &["library.info"]),
        ("libraries list", &[]),
        ("libraries mount", &["library.mount"]),
        ("libraries unmount", &["library.unmount"]),
        ("list", &["library.list_books", "library.list_papers"]),
        ("logs", &["logs.tail"]),
        ("metadata ack", &["metadata.ack"]),
        ("metadata approve", &["metadata.approve"]),
        ("metadata clear", &["metadata.clear"]),
        ("metadata contributor-add", &["metadata.contributor_add"]),
        (
            "metadata contributor-remove",
            &["metadata.contributor_remove"],
        ),
        ("metadata reaudit", &["metadata.reaudit"]),
        ("metadata reject", &["metadata.reject"]),
        ("metadata set", &["metadata.set"]),
        ("metadata void", &["metadata.void"]),
        ("papers corpus rebuild", &["papers.corpus_rebuild"]),
        ("papers dryrun", &["papers.dryrun"]),
        ("papers export-csl", &["papers.export_csl"]),
        ("papers find", &["library.find_papers"]),
        ("papers list", &["library.list_papers"]),
        ("papers metadata ack", &["papers.metadata.ack"]),
        ("papers metadata approve", &["papers.metadata.approve"]),
        ("papers metadata clear", &["papers.metadata.clear"]),
        (
            "papers metadata contributor-add",
            &["papers.metadata.contributor_add"],
        ),
        (
            "papers metadata contributor-remove",
            &["papers.metadata.contributor_remove"],
        ),
        ("papers metadata reaudit", &["papers.metadata.reaudit"]),
        ("papers metadata reject", &["papers.metadata.reject"]),
        ("papers metadata reopen", &["papers.metadata.reopen"]),
        ("papers metadata set", &["papers.metadata.set"]),
        ("papers metadata void", &["papers.metadata.void"]),
        ("papers remove", &["papers.remove"]),
        ("papers show", &["library.show_paper"]),
        ("papers source", &["papers.fetch_source"]),
        ("papers stamps reconcile", &["papers.stamps_reconcile"]),
        ("papers toc", &["library.show_paper_toc"]),
        ("papers vectors drop", &["papers.vectors_drop"]),
        ("papers vectors rebuild", &["papers.vectors_rebuild"]),
        ("papers vectors reembed", &["papers.vectors_reembed"]),
        ("papers vectors reset", &["papers.vectors_reset"]),
        ("queue cancel", &["ingest.cancel"]),
        ("queue clear", &["queue.clear"]),
        ("queue list", &["queue.list"]),
        ("queue pause", &["queue.pause"]),
        ("queue resume", &["queue.resume"]),
        ("queue retry", &["queue.retry"]),
        ("queue wait", &["queue.list"]),
        ("quit", &["daemon.shutdown"]),
        ("remove", &["remove"]),
        ("rpc call", &[]),
        ("rpc list", &["daemon.methods", "daemon.mcp_tools"]),
        ("search", &["library.search"]),
        ("show", &["library.show_book", "library.show_paper"]),
        ("stamps reconcile", &["stamps.reconcile"]),
        ("status", &["status", "daemon.version"]),
        ("vectors drop", &["vectors.drop"]),
        ("vectors rebuild", &["vectors.rebuild"]),
        ("vectors reembed", &["vectors.reembed"]),
        ("vectors reset", &["vectors.reset"]),
        ("verify", &["verify.run"]),
    ];

    /// Whether each command that resolves in this process, and has
    /// examples, acts on one library — keyed as [`SENT_BY_COMMAND`] is,
    /// and as exhaustive: a new local command fails the gate below until
    /// it is filed here. These take their library from `--library` and
    /// are refused without it, as the daemon-routed ones are.
    const LOCAL_BY_COMMAND: &[(&str, bool)] = &[
        ("audit-profile diff", false),
        ("audit-profile list", false),
        ("audit-profile show", false),
        ("config effective", false),
        ("config fixed", false),
        ("config knobs", false),
        ("distill build", true),
        ("distill lint", false),
        ("distill list", true),
        ("distill verify", true),
        ("index-profile apply", true),
        ("index-profile current", true),
        ("index-profile diff", false),
        ("index-profile list", false),
        ("index-profile show", false),
        ("index-profile validate", false),
        ("ingest", false),
        ("init", false),
        ("libraries add", false),
        ("libraries config", false),
        ("libraries detect", false),
        ("libraries register", false),
        ("libraries reissue", false),
        ("libraries remove", false),
        ("libraries scan", false),
        ("retrieval list", true),
        ("retrieval show", true),
        ("run", false),
        ("runs list", true),
        ("runs show", true),
        ("setup pdfium", false),
        ("setup reranker", false),
    ];

    /// The library key `method` must carry, read off the method table:
    /// `Some` for a method that acts on one library.
    fn required_library_key(method: &str) -> Option<&'static str> {
        let sig = bookrack_runtime::control::methods::method_signatures()
            .iter()
            .find(|sig| sig.name == method)
            .unwrap_or_else(|| panic!("`{method}` is not a method the daemon serves"));
        (sig.selection == "routed")
            .then_some(sig.library_key)
            .flatten()
    }

    /// An example of a command that acts on one library names it: the
    /// daemon refuses a library-level call that names none, so an
    /// example without the flag documents a command that cannot run.
    /// `rpc call` is held to the method it shows: a library method's
    /// example carries `--library` or the key in its JSON.
    #[test]
    fn every_example_of_a_library_level_command_names_its_library() {
        use clap::CommandFactory;

        let table: BTreeMap<&str, &[&str]> = SENT_BY_COMMAND.iter().copied().collect();
        let local: BTreeMap<&str, bool> = LOCAL_BY_COMMAND.iter().copied().collect();
        let mut unfiled: BTreeSet<String> = BTreeSet::new();
        let mut unnamed: Vec<String> = Vec::new();
        for (path, invocation) in help_gate::examples_in_tree(&Cli::command()) {
            let tokens = help_gate::split_example(&invocation).expect("balanced quotes");
            let argv = std::iter::once("bookrack".to_string()).chain(tokens.iter().cloned());
            let parsed = Cli::try_parse_from(argv).expect("every example parses");
            let names_library = tokens.iter().any(|t| t == "--library");
            if selection_routing::resolves_root_locally(&parsed.command) {
                match local.get(path.as_str()) {
                    None => {
                        unfiled.insert(path);
                    }
                    Some(true) if !names_library => unnamed.push(invocation.clone()),
                    Some(_) => {}
                }
                continue;
            }
            // The doctor repairs act on one library in this process,
            // whatever the report around them does.
            if path == "doctor"
                && tokens
                    .iter()
                    .any(|t| t == "--close-abandoned-runs" || t == "--rename-envelopes")
                && !names_library
            {
                unnamed.push(invocation.clone());
            }
            let Some(sent) = table.get(path.as_str()) else {
                unfiled.insert(path);
                continue;
            };
            let flags: Vec<&str> = sent
                .iter()
                .filter_map(|method| required_library_key(method))
                .map(|key| if key == "name" { "--name" } else { "--library" })
                .collect();
            let named = |flag: &str| tokens.iter().any(|t| t == "--library" || t == flag);
            if flags.iter().any(|flag| !named(flag)) {
                unnamed.push(invocation.clone());
            }
            if path == "rpc call"
                && let [_, _, method, rest @ ..] = tokens.as_slice()
                && let Some(key) = required_library_key(method)
                && !named("--library")
                && !rest
                    .iter()
                    .any(|params| params.contains(&format!("\"{key}\"")))
            {
                unnamed.push(invocation.clone());
            }
        }
        assert!(
            unfiled.is_empty(),
            "commands with examples that SENT_BY_COMMAND or LOCAL_BY_COMMAND does not \
             file: {unfiled:?}"
        );
        assert!(
            unnamed.is_empty(),
            "examples of a library-level command that name no library: {unnamed:#?}"
        );
    }

    /// The first-run sequence is offered on the wizard's closing screen
    /// and in the root help trailer, so a step naming a verb the binary
    /// lacks is the first thing a new operator fails at. The same parse
    /// the examples get: legal today, not proven to succeed.
    #[test]
    fn every_first_step_is_a_command_the_binary_accepts() {
        let mut rejected: Vec<String> = Vec::new();
        for step in bookrack_cli_grammar::FIRST_STEPS {
            let invocation = step.invocation();
            let Ok(tokens) = help_gate::split_example(&invocation) else {
                rejected.push(format!("{invocation} (unbalanced quotes)"));
                continue;
            };
            let argv = std::iter::once("bookrack".to_string()).chain(tokens);
            if let Err(err) = Cli::try_parse_from(argv) {
                rejected.push(format!("{invocation} ({})", err.kind()));
            }
        }
        assert!(
            rejected.is_empty(),
            "these first steps do not parse: {rejected:?}"
        );
    }

    /// The README's install walkthrough cannot render the list, so it
    /// carries a copy: every first step, as `./bookrack <invocation>`,
    /// in the order the list gives.
    #[test]
    fn the_readme_walkthrough_carries_every_first_step_in_order() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
        let readme = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let mut rest = readme.as_str();
        for step in bookrack_cli_grammar::FIRST_STEPS {
            let line = format!("./bookrack {}", step.invocation());
            let at = rest.find(&line).unwrap_or_else(|| {
                panic!(
                    "README.md has no `{line}` after the steps before it; \
                     the walkthrough has drifted from FIRST_STEPS"
                )
            });
            rest = &rest[at + line.len()..];
        }
    }

    /// The root trailer is where an operator with nothing set up reads
    /// what to do first. It names `bookrack init` and then the same
    /// first-run sequence the wizard closes on, from the same list.
    #[test]
    fn the_root_trailer_opens_with_init_and_the_first_steps() {
        use clap::CommandFactory;

        let trailer = Cli::command()
            .get_after_help()
            .expect("the root keeps its trailer")
            .to_string();
        assert!(
            trailer.contains("`bookrack init`"),
            "the trailer does not name the first step: {trailer}"
        );
        for line in bookrack_cli_grammar::first_step_lines() {
            assert!(
                trailer.contains(&line),
                "the trailer lacks the first-run line {line:?}: {trailer}"
            );
        }
        let init = trailer.find("`bookrack init`").expect("checked above");
        let reads = trailer
            .find("Library reads")
            .expect("the trailer explains where reads are served");
        assert!(
            init < reads,
            "the first run is read before the explanation of reads: {trailer}"
        );
    }
}
