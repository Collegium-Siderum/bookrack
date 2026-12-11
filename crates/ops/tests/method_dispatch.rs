// SPDX-License-Identifier: Apache-2.0

//! The method table's dispatcher, driven the way a transport drives it:
//! a spec from [`LIBRARY_METHODS`], a surface, a caller, and the call's
//! params as JSON.
//!
//! The fixture mounts one library, `alpha`, with a warm book side and a
//! warm papers backend over a constant-vector embedder, so the reads,
//! the searches, the book-side metadata writes, and the registry's
//! routing all run without an embedding service.

mod common;

use std::collections::BTreeSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bookrack_catalog::{Catalog, NewIntake, NewOverride, NewPublicationAttrs};
use bookrack_config::Config;
use bookrack_core::ItemKind;
use bookrack_corpus::{Corpus, NewNode, NodeId, NodeType};
use bookrack_embed::{Embedder, Result as EmbedResult};
use bookrack_extract::{
    Biblio, Block, BlockKind, Extraction, Provenance, TextLayerQuality, Toc, envelope_filename,
    write_envelope,
};
use bookrack_ops::error_class::ErrorKind;
use bookrack_ops::methods::dispatch::{
    DispatchContext, DispatchError, HostContext, Reply, dispatch,
};
use bookrack_ops::methods::{
    Access, LIBRARY_METHODS, MethodSpec, RegionKind, Selection, Surface, library_method,
};
use bookrack_ops::reads::info::LibraryInfoContext;
use bookrack_ops::registry::{LibraryHandle, LibraryRegistry};
use bookrack_ops::write_session::{ChangeSink, Region, WriteIntent};
use bookrack_ops::{Caller, KindStores, Ops};
use bookrack_refs::{NewBook, NewEntry, Refs};
use serde_json::{Value, json};
use tempfile::TempDir;

/// The width of the fixture's vectors.
const DIM: usize = 8;

/// The embedding model both sides of the fixture serve and stamp.
const MODEL: &str = "fake-model";

/// A constant-vector embedder, so the fixture opens warm libraries
/// without a live embedding service.
struct Fake;

impl Embedder for Fake {
    fn embed_batch(
        &self,
        texts: &[String],
    ) -> impl Future<Output = EmbedResult<Vec<Vec<f32>>>> + Send {
        let n = texts.len();
        async move { Ok(vec![vec![0.25f32; DIM]; n]) }
    }
}

/// What a sink heard: the write sessions opened, and the libraries
/// announced, each in order.
#[derive(Default)]
struct RecordedSink {
    started: Mutex<Vec<WriteIntent>>,
    announced: Mutex<Vec<String>>,
}

impl RecordedSink {
    /// The sessions opened since the last call, oldest first.
    fn take_started(&self) -> Vec<WriteIntent> {
        std::mem::take(&mut *self.started.lock().unwrap())
    }
}

impl ChangeSink for RecordedSink {
    fn exclusive_write_started(&self, intent: &WriteIntent) {
        self.started.lock().unwrap().push(intent.clone());
    }
    fn library_changed(&self, library: &str) {
        self.announced.lock().unwrap().push(library.to_owned());
    }
    fn exclusive_write_ended(&self, _intent: &WriteIntent) {}
}

/// A host whose card context names the library's own root, or fails.
struct Host {
    fail: bool,
}

impl HostContext for Host {
    fn library_info_context(&self, cfg: &Config) -> eyre::Result<LibraryInfoContext> {
        if self.fail {
            eyre::bail!("the library's index profile does not resolve");
        }
        Ok(LibraryInfoContext {
            data_dir: cfg.data_dir().display().to_string(),
            library_name: Some("alpha".to_owned()),
            ollama_url: "http://127.0.0.1:9".to_owned(),
            embed_model_configured: "test-model".to_owned(),
            mcp_addr: "disabled".to_owned(),
        })
    }
}

struct Fixture {
    _tmp: TempDir,
    root: PathBuf,
    handle: Arc<LibraryHandle<Fake>>,
    registry: Arc<LibraryRegistry<Fake>>,
    sink: Arc<RecordedSink>,
}

/// The items [`Fixture::seed_targets`] puts on file, one of each kind a
/// method of the table addresses.
struct Targets {
    /// A book with a cached extraction and a title override.
    book: i64,
    /// The book's one chapter: an organizing node.
    chapter: NodeId,
    /// The chapter's one paragraph: a leaf with a TOC position.
    paragraph: NodeId,
    /// A paper with a cached extraction and an archived source PDF.
    paper: i64,
    /// A directory outside the library holding one text source, for
    /// the dry runs to walk.
    sources: PathBuf,
}

/// `params` with the fixture's library under the key `name` reads it
/// from on `surface`, unless that key is already there.
fn named(name: &str, surface: Surface, mut params: Value) -> Value {
    let spec = library_method(name).unwrap_or_else(|| panic!("{name} is in the table"));
    let Selection::Routed {
        control_key,
        mcp_key,
    } = spec.selection
    else {
        return params;
    };
    let key = match surface {
        Surface::ControlPlane => control_key,
        Surface::Mcp => mcp_key,
    };
    if let Some(body) = params.as_object_mut() {
        body.entry(key).or_insert_with(|| json!("alpha"));
    }
    params
}

impl Fixture {
    async fn build() -> Fixture {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("books")).expect("books dir");
        std::fs::create_dir_all(root.join("papers")).expect("papers dir");
        let library = open_side(&root, "catalog.db", "corpus.db", "lancedb").await;
        let papers_library = open_side(
            &root,
            "papers_catalog.db",
            "papers_corpus.db",
            "lancedb_papers",
        )
        .await
        .with_kind(ItemKind::Paper);
        let ops = Ops::with_library(
            library,
            root.join("corpus.db"),
            root.join("catalog.db"),
            &root.join("lancedb"),
            root.join("books"),
            root.join("backup"),
        )
        .with_papers(
            papers_library,
            KindStores {
                corpus_db: root.join("papers_corpus.db"),
                catalog_db: root.join("papers_catalog.db"),
                lancedb_dir: root.join("lancedb_papers"),
                intake_dir: root.join("papers"),
            },
        );
        let handle = LibraryHandle::new("alpha", Arc::new(Config::new(root.clone())), ops);
        let sink = Arc::new(RecordedSink::default());
        let registry = LibraryRegistry::from_handles_with_sink(
            [Arc::clone(&handle)],
            Arc::clone(&sink) as Arc<dyn ChangeSink>,
        );
        Fixture {
            _tmp: tmp,
            root,
            handle,
            registry,
            sink,
        }
    }

    /// Put one item of each kind the table's methods address on file: a
    /// book with one chapter holding one paragraph, a paper whose source
    /// PDF is archived, and a reference book `book_a` holding the entry
    /// `smith`.
    fn seed_targets(&self) -> Targets {
        let book = self.seed_placeholder_book("sha-target-book");
        let mut corpus = Corpus::open_for_write(&self.root.join("corpus.db")).expect("corpus");
        let (chapter, paragraph) = seed_one_chapter(&mut corpus, book);

        let paper = self.seed_placeholder_paper("sha-target-paper");
        let mut corpus =
            Corpus::open_for_write(&self.root.join("papers_corpus.db")).expect("paper corpus");
        seed_one_chapter(&mut corpus, paper);
        let source = self.root.join("papers").join("source.pdf");
        std::fs::write(&source, b"%PDF-1.4\n").expect("source pdf");
        Catalog::open_for_write_unbacked(&self.root.join("papers_catalog.db"))
            .expect("open paper catalog")
            .set_source_pdf_path(ItemKind::Paper, paper, &source.to_string_lossy())
            .expect("source pdf path");

        let cfg = Config::new(self.root.clone());
        let refs = Refs::open_for_write(&cfg.reference_db(), &cfg.backup_dir()).expect("refs");
        refs.upsert_book(&NewBook {
            book_slug: "book_a".to_owned(),
            schema_name: "name_translation".to_owned(),
            schema_version: 1,
            parser_version: "0.1.0".to_owned(),
            title_zh: "book a".to_owned(),
            title_en: None,
            edition: None,
            publisher: None,
            year: None,
            isbn: None,
            authority_rank: 10,
            built_at: "2026-06-25T00:00:00Z".to_owned(),
            intake_id: None,
        })
        .expect("reference book");
        refs.upsert_entry(&NewEntry {
            book_slug: "book_a".to_owned(),
            entry_key: "smith".to_owned(),
            headword: "smith".to_owned(),
            aliases: vec![],
            payload: json!({ "country": "USA" }),
            fts_text: "smith".to_owned(),
            source: json!({ "book_slug": "book_a", "page": 1 }),
            quality_flags: vec![],
        })
        .expect("reference entry");

        let sources = self.root.join("sources");
        std::fs::create_dir_all(&sources).expect("sources dir");
        std::fs::write(sources.join("a.txt"), "A title\n\nA paragraph.\n").expect("source");

        Targets {
            book,
            chapter,
            paragraph,
            paper,
            sources,
        }
    }

    /// Run the method the control plane calls `name` on `surface`,
    /// naming the fixture's library under the surface's own key unless
    /// `params` already carry that key.
    async fn call(
        &self,
        name: &str,
        surface: Surface,
        caller: &Caller,
        params: Value,
    ) -> Result<Reply, DispatchError> {
        self.call_with_host(
            name,
            surface,
            caller,
            named(name, surface, params),
            &Host { fail: false },
        )
        .await
    }

    /// [`Self::call`] with `params` sent as they are.
    async fn call_raw(
        &self,
        name: &str,
        surface: Surface,
        caller: &Caller,
        params: Value,
    ) -> Result<Reply, DispatchError> {
        self.call_with_host(name, surface, caller, params, &Host { fail: false })
            .await
    }

    async fn call_with_host(
        &self,
        name: &str,
        surface: Surface,
        caller: &Caller,
        params: Value,
        host: &Host,
    ) -> Result<Reply, DispatchError> {
        let spec = library_method(name).unwrap_or_else(|| panic!("{name} is in the table"));
        let ctx = DispatchContext {
            registry: &self.registry,
            caller,
            host,
        };
        dispatch(&ctx, spec, surface, Some(params)).await
    }

    fn write_audit_rule(&self, file: &str, contents: &str) {
        let rules = self.root.join("audit-rules");
        std::fs::create_dir_all(&rules).expect("audit-rules dir");
        std::fs::write(rules.join(file), contents).expect("write overlay");
    }

    /// A book with a cached extraction and the placeholder title
    /// `Untitled` set as an override.
    fn seed_placeholder_book(&self, sha: &str) -> i64 {
        let catalog_db = self.root.join("catalog.db");
        let intake_id = seed_intake(&catalog_db, &self.root.join("books"), ItemKind::Book, sha);
        Catalog::open_for_write_unbacked(&catalog_db)
            .expect("open catalog")
            .set_override(&NewOverride::new(
                intake_id,
                ItemKind::Book,
                "title",
                Some("Untitled".to_owned()),
                "human",
            ))
            .expect("title override");
        intake_id
    }

    /// A paper with a cached extraction whose reported title is the
    /// placeholder `Untitled`.
    fn seed_placeholder_paper(&self, sha: &str) -> i64 {
        let catalog_db = self.root.join("papers_catalog.db");
        let intake_id = seed_intake(&catalog_db, &self.root.join("papers"), ItemKind::Paper, sha);
        let mut attrs = NewPublicationAttrs::new(intake_id, ItemKind::Paper);
        attrs.title = Some("Untitled".to_owned());
        attrs.csl_type = Some("article-journal".to_owned());
        Catalog::open_for_write_unbacked(&catalog_db)
            .expect("open paper catalog")
            .upsert_publication_attrs(&attrs)
            .expect("attrs");
        intake_id
    }
}

/// Open one side of the library under `root` warm: its catalog and
/// corpus created, the corpus stamped for [`MODEL`] at [`DIM`], and an
/// empty chunk table, so a search finds the store it expects and no
/// passage in it.
async fn open_side(
    root: &Path,
    catalog: &str,
    corpus: &str,
    lancedb: &str,
) -> bookrack_query::Library<Fake> {
    Catalog::open_for_write_unbacked(&root.join(catalog)).expect("seed catalog");
    let seeded = Corpus::open_for_write(&root.join(corpus)).expect("seed corpus");
    common::stamp_and_open_chunks(&seeded, &root.join(lancedb), MODEL, DIM).await;
    drop(seeded);
    bookrack_query::Library::open(
        root.join(corpus),
        root.join(catalog),
        &root.join(lancedb),
        Fake,
        MODEL.to_owned(),
        5,
    )
    .await
    .expect("open library")
}

/// Seed the structure of `intake_id` in `corpus`: a work holding one
/// chapter, which holds one paragraph at TOC position 0. Returns the
/// chapter's and the paragraph's ids.
fn seed_one_chapter(corpus: &mut Corpus, intake_id: i64) -> (NodeId, NodeId) {
    let partition = corpus.allocate_partition(intake_id).expect("partition");
    let root = partition.book_root_id;
    corpus
        .insert_node(
            &NewNode::root(root, NodeType::Work)
                .title("A Sample Work")
                .toc_span(0, 0),
        )
        .expect("work");
    let ids = corpus.allocate_node_ids(partition.idx, 2).expect("ids");
    let (chapter, paragraph) = (ids[0], ids[1]);
    corpus
        .insert_node(
            &NewNode::child(chapter, root, root, 0, 1, NodeType::Chapter)
                .title("Chapter One")
                .toc_span(0, 0),
        )
        .expect("chapter");
    let text = "Some sample prose.";
    corpus
        .insert_node(
            &NewNode::child(paragraph, chapter, root, 0, 2, NodeType::Paragraph)
                .text(text)
                .text_stats(text.chars().count() as i64, 1)
                .toc_span(0, 0),
        )
        .expect("paragraph");
    (chapter, paragraph)
}

/// Register an intake of `kind` and write its cached extraction under
/// `dir`.
fn seed_intake(catalog_db: &Path, dir: &Path, kind: ItemKind, sha: &str) -> i64 {
    let mut catalog = Catalog::open_for_write_unbacked(catalog_db).expect("open catalog");
    let intake_id = catalog
        .register_intake(kind, &NewIntake::new(sha).format("txt").byte_size(1))
        .expect("register intake")
        .into_intake()
        .intake_id;
    let path = dir.join(envelope_filename(kind, intake_id));
    write_envelope(&path, &sample_extraction(), intake_id, sha).expect("write envelope");
    catalog
        .set_stored_path(kind, intake_id, &path.to_string_lossy())
        .expect("stored path");
    intake_id
}

fn sample_extraction() -> Extraction {
    Extraction {
        blocks: vec![
            Block {
                kind: BlockKind::Heading { level: 1 },
                text: "Chapter One".into(),
                source_unit: 0,
                style: None,
            },
            Block {
                kind: BlockKind::Body,
                text: "Some sample prose for the audit body sample.".into(),
                source_unit: 0,
                style: None,
            },
        ],
        toc: Toc::default(),
        biblio: Biblio::default(),
        provenance: Provenance {
            adapter: "txt".into(),
            extractor_version: 1,
            text_layer_quality: TextLayerQuality::BornDigital,
            skipped_units: vec![],
            derived_from_sha256: None,
            partial_pages: None,
            source_of_structure: None,
            fallbacks: Vec::new(),
            rule: None,
        },
    }
}

/// The judgement a failed call carries.
type Judgement = bookrack_ops::error_class::ClassifiedError;

/// The judgement `result` carries; it must be a failure the dispatcher
/// judged.
fn judged(result: Result<Reply, DispatchError>) -> Judgement {
    match result {
        Ok(reply) => panic!("the call must fail: {}", reply.text),
        Err(DispatchError::Judged(classified)) => classified,
        Err(DispatchError::Host { method, report }) => {
            panic!("{method}: the host hook failed instead: {report:#}")
        }
    }
}

/// The flags on the report's `title` row.
fn title_flags(report: &Value) -> Vec<String> {
    report["fields"]
        .as_array()
        .unwrap_or_else(|| panic!("a report with fields: {report}"))
        .iter()
        .find(|row| row["field"] == "title")
        .unwrap_or_else(|| panic!("a title row: {report}"))["flags"]
        .as_array()
        .expect("a flags array")
        .iter()
        .map(|flag| flag.as_str().expect("a flag string").to_owned())
        .collect()
}

/// Every surface a row is carried on.
fn surfaces_of(spec: &bookrack_ops::methods::MethodSpec) -> Vec<Surface> {
    match spec.mcp_name {
        Some(_) => vec![Surface::ControlPlane, Surface::Mcp],
        None => vec![Surface::ControlPlane],
    }
}

/// Every row of the table reaches a body on every surface it is
/// carried on. A call naming a library the registry does not hold is
/// refused by routing or by the params, never by a missing body, which
/// would be a fault.
#[tokio::test]
async fn every_row_reaches_a_body_on_each_of_its_surfaces() {
    let fx = Fixture::build().await;
    for spec in LIBRARY_METHODS {
        for surface in surfaces_of(spec) {
            let ctx = DispatchContext {
                registry: &fx.registry,
                caller: &Caller::control_plane(),
                host: &Host { fail: false },
            };
            let params = json!({ "library": "ghost", "name": "ghost" });
            let classified = judged(dispatch(&ctx, spec, surface, Some(params)).await);
            assert!(
                matches!(
                    classified.kind,
                    ErrorKind::InvalidLibrary | ErrorKind::InvalidParams
                ),
                "{} on {surface:?}: {:?} {}",
                spec.name,
                classified.kind,
                classified.problem.summary
            );
        }
    }
}

/// The book report grades under the library's own audit profile
/// overlay on both surfaces, as a re-audit of the book would store it.
#[tokio::test]
async fn the_book_report_grades_under_the_librarys_profile_overlay() {
    let fx = Fixture::build().await;
    let book = fx.seed_placeholder_book("sha-book-report");
    for surface in [Surface::ControlPlane, Surface::Mcp] {
        let report = fx
            .call(
                "library.show_metadata_report",
                surface,
                &Caller::mcp(),
                json!({ "intake_id": book }),
            )
            .await
            .expect("the report");
        assert!(
            title_flags(&report.value).contains(&"placeholder_value".to_owned()),
            "the shipped profile flags a placeholder title: {}",
            report.text
        );
    }

    fx.write_audit_rule(
        "audit_profile.local.toml",
        "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
    );
    for surface in [Surface::ControlPlane, Surface::Mcp] {
        let report = fx
            .call(
                "library.show_metadata_report",
                surface,
                &Caller::mcp(),
                json!({ "intake_id": book }),
            )
            .await
            .expect("the report");
        assert!(
            !title_flags(&report.value).contains(&"placeholder_value".to_owned()),
            "on {surface:?} the overlay turns the placeholder check off: {}",
            report.text
        );
    }
}

/// The paper report grades under the library's paper profile overlay,
/// and under a built-in profile when `audit_profile` names one.
#[tokio::test]
async fn the_paper_report_grades_under_the_overlay_or_the_named_profile() {
    let fx = Fixture::build().await;
    let paper = fx.seed_placeholder_paper("sha-paper-report");
    let report = |profile: Option<&str>| {
        let mut params = json!({ "intake_id": paper });
        if let Some(profile) = profile {
            params["audit_profile"] = json!(profile);
        }
        params
    };

    let shipped = fx
        .call(
            "library.show_paper_metadata_report",
            Surface::Mcp,
            &Caller::mcp(),
            report(None),
        )
        .await
        .expect("the report");
    assert!(
        title_flags(&shipped.value).contains(&"placeholder_value".to_owned()),
        "the shipped profile flags a placeholder title: {}",
        shipped.text
    );

    fx.write_audit_rule(
        "paper_audit_profile.local.toml",
        "schema_version = 1\n\n[title]\nplaceholder_check = false\n",
    );
    for surface in [Surface::ControlPlane, Surface::Mcp] {
        let overlaid = fx
            .call(
                "library.show_paper_metadata_report",
                surface,
                &Caller::mcp(),
                report(None),
            )
            .await
            .expect("the report");
        assert!(
            !title_flags(&overlaid.value).contains(&"placeholder_value".to_owned()),
            "on {surface:?} the overlay turns the placeholder check off: {}",
            overlaid.text
        );
    }

    let strict = fx
        .call(
            "library.show_paper_metadata_report",
            Surface::Mcp,
            &Caller::mcp(),
            report(Some("strict")),
        )
        .await
        .expect("the report");
    assert_eq!(strict.value["profile"], "strict", "{}", strict.text);

    let refused = judged(
        fx.call(
            "library.show_paper_metadata_report",
            Surface::Mcp,
            &Caller::mcp(),
            report(Some("bogus")),
        )
        .await,
    );
    assert_eq!(refused.kind, ErrorKind::InvalidParams);
    assert!(
        refused.problem.summary.contains("bogus"),
        "{}",
        refused.problem.summary
    );
}

/// One book write, asked for on each surface: the control plane
/// answers with the book, the field, `ok`, and the library beside the
/// audit identity; MCP answers with the audit identity alone. Each
/// write records the caller the transport passed, and announces the
/// library.
#[tokio::test]
async fn a_book_write_answers_in_each_surfaces_shape_and_records_its_caller() {
    let fx = Fixture::build().await;
    let book = fx.seed_placeholder_book("sha-book-write");

    let control = fx
        .call(
            "metadata.set",
            Surface::ControlPlane,
            &Caller::control_plane(),
            json!({ "book": book, "field": "publisher", "value": "A Press" }),
        )
        .await
        .expect("the control-plane write");
    assert_eq!(control.value["ok"], true, "{}", control.text);
    assert_eq!(control.value["library"], "alpha", "{}", control.text);
    assert_eq!(control.value["book"], book, "{}", control.text);
    assert_eq!(control.value["field"], "publisher", "{}", control.text);
    assert_eq!(
        control.value["actor_detail"], "control_plane",
        "{}",
        control.text
    );
    assert!(control.value["audit_id"].is_i64(), "{}", control.text);

    let mcp = fx
        .call(
            "metadata.set",
            Surface::Mcp,
            &Caller::mcp(),
            json!({
                "intake_id": book,
                "field": "publisher",
                "value": "Another Press",
                "reason": "the copyright page",
                "library": "alpha",
            }),
        )
        .await
        .expect("the MCP write");
    assert_eq!(mcp.value["actor_kind"], "llm", "{}", mcp.text);
    assert_eq!(mcp.value["actor_detail"], "mcp", "{}", mcp.text);
    for key in ["ok", "library", "book", "field"] {
        assert!(mcp.value.get(key).is_none(), "{key} in {}", mcp.text);
    }

    assert_eq!(
        *fx.sink.announced.lock().unwrap(),
        vec!["alpha".to_owned(), "alpha".to_owned()],
        "each write announces its library once"
    );
}

/// A re-audit answers with the judgement it stored, in each surface's
/// shape, and the control plane's named profile is checked first.
#[tokio::test]
async fn a_reaudit_answers_with_the_stored_judgement_on_each_surface() {
    let fx = Fixture::build().await;
    let book = fx.seed_placeholder_book("sha-reaudit");

    let control = fx
        .call(
            "metadata.reaudit",
            Surface::ControlPlane,
            &Caller::control_plane(),
            json!({ "book": book }),
        )
        .await
        .expect("the control-plane re-audit");
    assert_eq!(control.value["book"], book, "{}", control.text);
    assert!(control.value["verdict"].is_string(), "{}", control.text);
    assert!(control.value.get("intake_id").is_none(), "{}", control.text);

    let mcp = fx
        .call(
            "metadata.reaudit",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "intake_id": book, "library": "alpha" }),
        )
        .await
        .expect("the MCP re-audit");
    assert_eq!(mcp.value["intake_id"], book, "{}", mcp.text);
    assert_eq!(
        mcp.value["verdict"], control.value["verdict"],
        "{}",
        mcp.text
    );

    let refused = judged(
        fx.call(
            "metadata.reaudit",
            Surface::ControlPlane,
            &Caller::control_plane(),
            json!({ "book": book, "audit_profile": "bogus" }),
        )
        .await,
    );
    assert_eq!(refused.kind, ErrorKind::InvalidParams);
}

/// Params that do not fit are refused under the name the call used.
#[tokio::test]
async fn malformed_params_are_refused_under_the_surfaces_own_name() {
    let fx = Fixture::build().await;
    for (surface, name) in [
        (Surface::ControlPlane, "metadata.set"),
        (Surface::Mcp, "library.metadata.set"),
    ] {
        let refused = judged(
            fx.call(
                "metadata.set",
                surface,
                &Caller::mcp(),
                json!({ "field": "title" }),
            )
            .await,
        );
        assert_eq!(refused.kind, ErrorKind::InvalidParams);
        assert!(
            refused
                .problem
                .summary
                .starts_with(&format!("invalid {name} params:")),
            "{}",
            refused.problem.summary
        );
    }
}

/// A write while another session holds the write mutex is busy and
/// may be retried; a read is not held up.
#[tokio::test]
async fn a_write_while_another_session_is_open_is_busy() {
    let fx = Fixture::build().await;
    let book = fx.seed_placeholder_book("sha-busy");
    let held = fx
        .registry
        .begin_write(&fx.handle, Region::Library, Caller::cli())
        .expect("the mutex is free");

    let busy = judged(
        fx.call(
            "metadata.ack",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "intake_id": book, "reason": "r", "library": "alpha" }),
        )
        .await,
    );
    assert_eq!(busy.kind, ErrorKind::Busy);
    assert!(busy.problem.data.retryable, "{:?}", busy.problem);

    fx.call("library.stats", Surface::Mcp, &Caller::mcp(), json!({}))
        .await
        .expect("a read runs beside the open session");
    drop(held);
}

/// `library.info` selects its library under `name` on the control
/// plane and under `library` over MCP, and takes the process half of
/// its card from the host.
#[tokio::test]
async fn the_library_card_routes_by_each_surfaces_key_and_asks_the_host() {
    let fx = Fixture::build().await;

    let control = fx
        .call(
            "library.info",
            Surface::ControlPlane,
            &Caller::control_plane(),
            json!({ "name": "alpha" }),
        )
        .await
        .expect("the card");
    assert_eq!(
        control.value["data_dir"],
        fx.root.display().to_string(),
        "{}",
        control.text
    );
    let refused = judged(
        fx.call(
            "library.info",
            Surface::ControlPlane,
            &Caller::control_plane(),
            json!({ "name": "ghost" }),
        )
        .await,
    );
    assert_eq!(refused.kind, ErrorKind::InvalidLibrary);
    // MCP reads `library`, so a `name` is an unknown field and the call
    // names no library.
    let refused = judged(
        fx.call_raw(
            "library.info",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "name": "ghost" }),
        )
        .await,
    );
    assert_eq!(refused.kind, ErrorKind::InvalidParams);
    assert_eq!(refused.problem.summary, "this call names no library");
    let refused = judged(
        fx.call(
            "library.info",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "library": "ghost" }),
        )
        .await,
    );
    assert_eq!(refused.kind, ErrorKind::InvalidLibrary);

    match fx
        .call_with_host(
            "library.info",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "library": "alpha" }),
            &Host { fail: true },
        )
        .await
    {
        Err(DispatchError::Host { method, report }) => {
            assert_eq!(method, "library.info");
            assert!(format!("{report}").contains("index profile"), "{report:#}");
        }
        Err(DispatchError::Judged(classified)) => {
            panic!("the host's failure was judged here: {classified:?}")
        }
        Ok(reply) => panic!("the card must fail: {}", reply.text),
    }
}

/// Every method of the table refuses a call that names no library on
/// either surface, before it reads anything else off the params: a
/// call whose other params are wrong too is refused for the library.
#[tokio::test]
async fn every_method_refuses_a_call_naming_no_library() {
    let fx = Fixture::build().await;
    for spec in LIBRARY_METHODS {
        for surface in [Surface::ControlPlane, Surface::Mcp] {
            if surface == Surface::Mcp && spec.mcp_name.is_none() {
                continue;
            }
            for params in [json!({}), json!({ "library": "", "name": "" })] {
                let refused = judged(
                    fx.call_raw(spec.name, surface, &Caller::mcp(), params)
                        .await,
                );
                assert_eq!(refused.kind, ErrorKind::InvalidParams, "{}", spec.name);
                assert_eq!(
                    refused.problem.summary, "this call names no library",
                    "{} on {surface:?}",
                    spec.name
                );
                assert_eq!(
                    refused.problem.data.hint.as_deref(),
                    Some("Name the library this call acts on; mounted: alpha."),
                    "{}",
                    spec.name
                );
            }
        }
    }
}

/// An item read for an id no intake has answers `null`.
#[tokio::test]
async fn an_unknown_item_reads_as_null() {
    let fx = Fixture::build().await;
    for name in [
        "library.show_book",
        "library.show_metadata_report",
        "library.show_audit_trail",
        "library.show_paper",
        "library.show_paper_audit_trail",
        "papers.fetch_source",
    ] {
        let reply = fx
            .call(
                name,
                Surface::Mcp,
                &Caller::mcp(),
                json!({ "intake_id": 9999 }),
            )
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(reply.value, Value::Null, "{name}: {}", reply.text);
        assert_eq!(reply.text, "null", "{name}");
    }
}

/// The text of a reply keeps the result's declared field order; only
/// the JSON value is free to order keys its own way.
#[tokio::test]
async fn the_reply_text_keeps_the_declared_field_order() {
    let fx = Fixture::build().await;
    let book = fx.seed_placeholder_book("sha-order");
    let reply = fx
        .call(
            "metadata.ack",
            Surface::Mcp,
            &Caller::mcp(),
            json!({ "intake_id": book, "reason": "r", "library": "alpha" }),
        )
        .await
        .expect("the write");
    assert!(
        reply.text.starts_with(r#"{"audit_id":"#),
        "the outcome's first field leads the text: {}",
        reply.text
    );
    assert_eq!(
        serde_json::from_str::<Value>(&reply.text).expect("the text is JSON"),
        reply.value
    );
}

/// The intake ids on a listing reply's rows, in order.
fn listed_ids(reply: &Reply) -> Vec<i64> {
    reply.value["books"]
        .as_array()
        .unwrap_or_else(|| panic!("a listing with books: {}", reply.text))
        .iter()
        .map(|row| row["intake_id"].as_i64().expect("a row's intake id"))
        .collect()
}

/// A listing takes its page from the call: `limit` bounds the rows and
/// `offset` skips them, each as sent. With three books on file, the
/// first two rows and the row after them are distinct, exact pages.
#[tokio::test]
async fn a_listing_returns_the_page_the_params_name() {
    let fx = Fixture::build().await;
    let books = [
        fx.seed_placeholder_book("sha-page-1"),
        fx.seed_placeholder_book("sha-page-2"),
        fx.seed_placeholder_book("sha-page-3"),
    ];
    let page = |params: Value| async {
        let reply = fx
            .call(
                "library.list_books",
                Surface::ControlPlane,
                &Caller::control_plane(),
                params,
            )
            .await
            .expect("the listing");
        listed_ids(&reply)
    };

    let all = page(json!({})).await;
    assert_eq!(all.len(), 3, "every seeded book is listed: {all:?}");
    for book in books {
        assert!(all.contains(&book), "{book} is listed: {all:?}");
    }
    assert_eq!(page(json!({ "limit": 2 })).await, all[..2]);
    assert_eq!(page(json!({ "limit": 2, "offset": 2 })).await, all[2..]);
}

/// The metadata listings check the filter vocabularies the params
/// carry: a confidence the catalog does not grade with is the caller's
/// mistake on both sides, not an unfiltered page.
#[tokio::test]
async fn a_metadata_listing_refuses_a_filter_value_outside_the_vocabulary() {
    let fx = Fixture::build().await;
    fx.seed_placeholder_book("sha-filter");
    for method in ["library.list_metadata", "library.list_paper_metadata"] {
        let refused = judged(
            fx.call(
                method,
                Surface::Mcp,
                &Caller::mcp(),
                json!({ "confidence_in": ["certain"] }),
            )
            .await,
        );
        assert_eq!(refused.kind, ErrorKind::InvalidParams, "{method}");
        assert!(
            refused.problem.summary.contains("certain"),
            "{method}: {}",
            refused.problem.summary
        );
    }
}

/// Both dry runs extract under the library's own heading overlay: two
/// `Section N` lines are chapter markers only once the overlay adds
/// `section` as a chapter unit. The book report counts them as TOC
/// entries, the paper report as heading blocks.
#[tokio::test]
async fn both_dry_runs_extract_under_the_librarys_heading_overlay() {
    let fx = Fixture::build().await;
    let sources = fx.root.join("sectioned");
    std::fs::create_dir_all(&sources).expect("sources dir");
    std::fs::write(
        sources.join("sectioned.txt"),
        "A Synthetic Item\n\n\
         Section 1\n\nThe first section describes the method in plain terms.\n\n\
         Section 2\n\nThe second section reports what the method found.\n",
    )
    .expect("write source");
    /// The heading count `method`'s one report over `sources` gives.
    async fn headings(fx: &Fixture, method: &str, sources: &Path, round: &str) -> Value {
        let out = fx
            .root
            .join("reports")
            .join(format!("{method}-{round}.jsonl"));
        let params = json!({ "path": sources, "out": out });
        fx.call(
            method,
            Surface::ControlPlane,
            &Caller::control_plane(),
            params,
        )
        .await
        .unwrap_or_else(|e| panic!("{method}: {e:?}"));
        let jsonl = std::fs::read_to_string(&out).expect("read report");
        let report: Value =
            serde_json::from_str(jsonl.lines().next().expect("one report")).expect("a report line");
        match method {
            "dryrun" => report["toc_stats"]["total_toc_entries"].clone(),
            _ => report["heading_blocks"].clone(),
        }
    }

    for method in ["dryrun", "papers.dryrun"] {
        let count = headings(&fx, method, &sources, "shipped").await;
        assert_eq!(count, json!(0), "{method} under the shipped patterns");
    }
    fx.write_audit_rule(
        "headings.toml",
        "schema_version = 1\n\n[latin]\nchapter_units = [\"section\"]\n",
    );
    for method in ["dryrun", "papers.dryrun"] {
        let count = headings(&fx, method, &sources, "overlaid").await;
        assert_eq!(count, json!(2), "{method} under the library's overlay");
    }
}

/// A dry run that fails for a reason no error type explains — here, a
/// report directory whose path runs through a regular file — is a fault
/// whose summary is the failure's cause chain, opening with the step
/// that failed; a refusal a type explains keeps its own kind.
#[tokio::test]
async fn a_dry_run_failure_no_type_explains_is_a_fault_carrying_its_chain() {
    let fx = Fixture::build().await;
    let targets = fx.seed_targets();
    let blocker = fx.root.join("blocker");
    std::fs::write(&blocker, b"").expect("blocker file");
    for method in ["dryrun", "papers.dryrun"] {
        let fault = judged(
            fx.call(
                method,
                Surface::ControlPlane,
                &Caller::control_plane(),
                json!({
                    "path": targets.sources,
                    "out": blocker.join(format!("{method}.jsonl")),
                }),
            )
            .await,
        );
        assert_eq!(fault.kind, ErrorKind::Internal, "{method}");
        assert!(
            fault.problem.summary.starts_with("create ")
                && fault
                    .problem
                    .summary
                    .contains(&format!("{}: ", blocker.display())),
            "{method}: {}",
            fault.problem.summary
        );

        let empty = fx.root.join("empty");
        std::fs::create_dir_all(&empty).expect("empty dir");
        let refused = judged(
            fx.call(
                method,
                Surface::ControlPlane,
                &Caller::control_plane(),
                json!({ "path": empty }),
            )
            .await,
        );
        assert_eq!(refused.kind, ErrorKind::InvalidParams, "{method}");
    }
}

/// Every method of the table, in the order
/// [`every_library_method_honours_its_declared_access_and_region`] calls
/// them: a write that needs an earlier one's row runs after it.
const EVERY_METHOD: [&str; 53] = [
    "library.info",
    "library.stats",
    "library.categories",
    "library.list_books",
    "library.find_books",
    "library.show_book",
    "library.show_toc",
    "library.read_context",
    "library.read_span",
    "library.show_metadata_audit",
    "library.show_metadata_report",
    "library.list_metadata",
    "library.list_pending_reviews",
    "library.show_audit_trail",
    "library.show_pipeline_trail",
    "library.list_papers",
    "library.find_papers",
    "library.show_paper",
    "library.show_paper_toc",
    "library.show_paper_metadata_report",
    "library.show_paper_audit_trail",
    "library.list_paper_metadata",
    "library.list_paper_pending_reviews",
    "papers.export_csl",
    "papers.fetch_source",
    "library.search",
    "library.search_in_book",
    "library.search_in_paper",
    "library.vectors_status",
    "dryrun",
    "papers.dryrun",
    "reference.lookup",
    "reference.overlay_set",
    "metadata.set",
    "metadata.clear",
    "metadata.void",
    "metadata.reaudit",
    "metadata.contributor_add",
    "metadata.contributor_remove",
    "metadata.ack",
    "metadata.approve",
    "metadata.reopen",
    "metadata.reject",
    "papers.metadata.reaudit",
    "papers.metadata.set",
    "papers.metadata.clear",
    "papers.metadata.void",
    "papers.metadata.ack",
    "papers.metadata.approve",
    "papers.metadata.reject",
    "papers.metadata.reopen",
    "papers.metadata.contributor_add",
    "papers.metadata.contributor_remove",
];

/// Control-plane params that make the method `name` succeed against
/// `targets`. `contributor` is the row the last `contributor_add` of
/// either kind created, once one has run.
fn valid_params(name: &str, targets: &Targets, contributor: Option<i64>) -> Value {
    let book = targets.book;
    let paper = targets.paper;
    match name {
        "library.show_book"
        | "library.show_toc"
        | "library.show_metadata_audit"
        | "library.show_metadata_report"
        | "library.show_audit_trail"
        | "library.show_pipeline_trail" => json!({ "intake_id": book }),
        "library.show_paper"
        | "library.show_paper_toc"
        | "library.show_paper_metadata_report"
        | "library.show_paper_audit_trail"
        | "papers.export_csl"
        | "papers.fetch_source" => json!({ "intake_id": paper }),
        "library.read_context" => {
            json!({ "kind": "book", "node_id": targets.paragraph.get() })
        }
        "library.read_span" => json!({ "kind": "book", "node_id": targets.chapter.get() }),
        "library.search" => json!({ "query": "sample" }),
        "library.search_in_book" => json!({ "intake_id": book, "query": "sample" }),
        "library.search_in_paper" => json!({ "intake_id": paper, "query": "sample" }),
        "dryrun" | "papers.dryrun" => json!({
            "path": targets.sources,
            "out": targets.sources.with_file_name("reports").join(format!("{name}.jsonl")),
        }),
        "reference.lookup" => json!({ "book": "book_a", "entry_key": "smith" }),
        "reference.overlay_set" => json!({
            "book_slug": "book_a",
            "entry_key": "smith",
            "overlay": { "country": "UK" },
            "reason": "test",
        }),
        "metadata.set" => json!({ "book": book, "field": "publisher", "value": "Press" }),
        "metadata.clear" => json!({ "book": book, "field": "publisher" }),
        "metadata.void" => json!({ "book": book, "field": "subtitle" }),
        "metadata.reaudit" | "metadata.approve" | "metadata.reopen" => json!({ "book": book }),
        "metadata.contributor_add" => json!({ "book": book, "role": "author", "name": "Ada" }),
        "metadata.contributor_remove" => json!({
            "book": book,
            "contributor_id": contributor.expect("metadata.contributor_add ran first"),
        }),
        "metadata.ack" => json!({ "book": book, "reason": "checked" }),
        "metadata.reject" => json!({ "book": book, "reason": "rejected" }),
        "papers.metadata.reaudit" | "papers.metadata.approve" | "papers.metadata.reopen" => {
            json!({ "intake_id": paper })
        }
        "papers.metadata.set" => {
            json!({ "intake_id": paper, "field": "publisher", "value": "Press" })
        }
        "papers.metadata.clear" => json!({ "intake_id": paper, "field": "publisher" }),
        "papers.metadata.void" => json!({ "intake_id": paper, "field": "subtitle" }),
        "papers.metadata.ack" => json!({ "intake_id": paper, "reason": "checked" }),
        "papers.metadata.reject" => json!({ "intake_id": paper, "reason": "rejected" }),
        "papers.metadata.contributor_add" => {
            json!({ "intake_id": paper, "role": "author", "name": "Ada" })
        }
        "papers.metadata.contributor_remove" => json!({
            "intake_id": paper,
            "contributor_id": contributor.expect("papers.metadata.contributor_add ran first"),
        }),
        _ => json!({}),
    }
}

/// Every method of the table runs to an answer against the fixture
/// when its params are valid, no item read answers `null`, and each
/// does to the stores what its row declares: a read opens no write
/// session, and a write opens exactly one, over a region of the kind
/// its row names. An answer that is not a refusal or an early return
/// makes this a check on each method's own body.
#[tokio::test]
async fn every_library_method_honours_its_declared_access_and_region() {
    let fx = Fixture::build().await;
    let targets = fx.seed_targets();
    let listed: BTreeSet<_> = LIBRARY_METHODS.iter().map(|spec| spec.name).collect();
    assert_eq!(
        EVERY_METHOD.iter().copied().collect::<BTreeSet<_>>(),
        listed,
        "the walk below names every row of the table"
    );

    let mut contributor = None;
    for name in EVERY_METHOD {
        let params = valid_params(name, &targets, contributor);
        let reply = fx
            .call(
                name,
                Surface::ControlPlane,
                &Caller::control_plane(),
                params,
            )
            .await
            .unwrap_or_else(|e| panic!("{name} must answer: {e:?}"));
        assert_ne!(reply.value, Value::Null, "{name} found what it addresses");
        let started = fx.sink.take_started();
        match library_method(name).expect("a table row").access {
            Access::Read => assert!(
                started.is_empty(),
                "{name} is declared a read and opened {started:?}"
            ),
            Access::Write { region } => {
                assert_eq!(started.len(), 1, "{name} opened {started:?}");
                assert!(
                    region.matches_region(&started[0].region),
                    "{name} is declared a write over {region:?} and opened {:?}",
                    started[0].region
                );
            }
        }
        if name.ends_with("contributor_add") {
            contributor = reply.value["contributor_id"].as_i64();
        }
    }
}

/// A write branch opens its session only over the region its row
/// declares. Run under a row declaring a read, or a write over the
/// other region, each write branch fails as a fault and opens no
/// session.
#[tokio::test]
async fn a_write_branch_refuses_a_mismatched_declared_access() {
    let fx = Fixture::build().await;
    let targets = fx.seed_targets();
    for name in [
        "reference.overlay_set",
        "metadata.set",
        "papers.metadata.set",
    ] {
        let row = library_method(name).expect("a table row");
        let Access::Write { region } = row.access else {
            panic!("{name} is declared a write");
        };
        let other = if region == RegionKind::Curation {
            RegionKind::Reference
        } else {
            RegionKind::Curation
        };
        for access in [Access::Read, Access::Write { region: other }] {
            let spec = MethodSpec { access, ..*row };
            let ctx = DispatchContext {
                registry: &fx.registry,
                caller: &Caller::control_plane(),
                host: &Host { fail: false },
            };
            let params = named(
                name,
                Surface::ControlPlane,
                valid_params(name, &targets, None),
            );
            let refused = judged(dispatch(&ctx, &spec, Surface::ControlPlane, Some(params)).await);
            assert_eq!(
                refused.kind,
                ErrorKind::Internal,
                "{name} under {access:?}: {}",
                refused.problem.summary
            );
            assert!(
                fx.sink.take_started().is_empty(),
                "{name} under {access:?} opened a session"
            );
        }
    }
}
