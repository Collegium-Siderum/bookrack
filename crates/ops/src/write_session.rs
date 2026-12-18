// SPDX-License-Identifier: Apache-2.0

//! Write sessions: the one entry every write takes, whatever the front
//! end.
//!
//! A session is the lock a write holds, the [`WriteIntent`] that names
//! what it may touch and on whose behalf, and the [`ChangeSink`] that
//! hears about it. Opening one is the only way to hold the lock, and
//! dropping it is the only way to release it, so a write cannot leave
//! the lock held or its subscribers unaware.
//!
//! Two kinds of session exist:
//!
//! * an **exclusive** session — a library session from
//!   [`crate::registry::LibraryRegistry::begin_write`] or a host session
//!   from [`crate::registry::LibraryRegistry::begin_host_write`] — takes
//!   the registry's shared write mutex without waiting, so a second
//!   exclusive writer is refused with [`WriteBusy`] instead of queueing
//!   behind the first. The sink hears it start and end. A paper
//!   re-audit's session, from
//!   [`crate::registry::LibraryRegistry::begin_paper_reaudit`], also
//!   takes the library's paper intake lock without waiting, before the
//!   sink hears anything: while a paper job holds that lock the answer
//!   is [`PaperIntakeBusy`].
//! * an **intake** session ([`Region::Intake`]) is opened by a library
//!   handle's pipeline methods around one ingest or glean. It waits for
//!   that handle's per-kind lock rather than the shared one, and tells
//!   no sink anything: the queue worker that drives it owns the job's
//!   announcements.
//!
//! An exclusive session runs its write through [`WriteSession::run_blocking`]
//! (or [`HostWrite::run_blocking`]): the write, the vector-store refresh
//! it asks for, its announcements, and the release all happen on one
//! blocking task, so a caller that stops waiting cannot separate a
//! committed write from its `library.changed` or from the release. An
//! intake session runs in place through [`WriteSession::run_inline`],
//! inside the blocking task its caller already runs on.

use std::sync::Arc;

use bookrack_core::{ItemKind, Problem};
use bookrack_embed::Embedder;
use bookrack_query::QueryError;
use tokio::sync::OwnedMutexGuard;

use crate::registry::LibraryHandle;
use crate::{Caller, Ops};

/// What a write may touch.
///
/// The region a write declares is what the lock it holds covers. Every
/// region but [`Region::Intake`] maps to the registry's one shared
/// write mutex today; the finer regions name what a finer lock map
/// would key on, without changing who waits for whom yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Region {
    /// The whole library: a reset, an index rebuild, a re-embed or
    /// corpus rebuild with no single target, or a change to the set of
    /// served libraries.
    Library,
    /// Bringing new items of `kind` in. The intake id exists only once
    /// the session registers it, so the region is the kind.
    Intake {
        /// The side the items arrive on.
        kind: ItemKind,
    },
    /// One item's derived data: removing it, re-embedding or
    /// rebuilding it alone.
    Item {
        /// The side the item lives on.
        kind: ItemKind,
        /// The item's intake id.
        intake_id: i64,
    },
    /// One item's curated record: its bibliographic fields and review
    /// state.
    Curation {
        /// The side the item lives on.
        kind: ItemKind,
        /// The item's intake id.
        intake_id: i64,
    },
    /// The entries of one reference book.
    Reference {
        /// The reference book's slug.
        book_slug: String,
    },
}

/// What a session is for: the library it writes, the region it may
/// touch, who asked, and why.
#[derive(Debug, Clone)]
pub struct WriteIntent {
    /// The registry name of the library the write acts on. For a host
    /// write, the library whose entry in the served set changes.
    pub library: String,
    /// What the write may touch. A host write declares
    /// [`Region::Library`].
    pub region: Region,
    /// Who the write is attributed to.
    pub caller: Caller,
    /// A free-form note on why the write runs, for the host's own
    /// records; `None` when the opener gave none.
    pub reason: Option<String>,
}

/// What a finished write changed, as its body reports it.
///
/// The session acts on it after the body returns: it refreshes the
/// named vector store, then announces each named library through the
/// sink. A write that changed nothing — a dry run — returns
/// [`ChangeSet::unchanged`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChangeSet {
    /// Libraries whose subscribers should refresh what they believe
    /// about them, in announcement order.
    pub announced_libraries: Vec<String>,
    /// The side whose warm vector store rebinds from disk before the
    /// session ends. A side without a vector store, or a session with
    /// no library handle, rebinds nothing.
    pub refresh_vectors: Option<ItemKind>,
}

impl ChangeSet {
    /// A write that changed nothing anyone needs to hear about.
    pub fn unchanged() -> ChangeSet {
        ChangeSet::default()
    }

    /// A write that changed `library`.
    pub fn announced(library: impl Into<String>) -> ChangeSet {
        ChangeSet {
            announced_libraries: vec![library.into()],
            refresh_vectors: None,
        }
    }

    /// This change set, also rebinding the warm vector store of `kind`
    /// before the session ends.
    pub fn with_refresh(mut self, kind: ItemKind) -> ChangeSet {
        self.refresh_vectors = Some(kind);
        self
    }
}

/// An exclusive session was asked for while another one holds the
/// write mutex.
#[derive(Debug, thiserror::Error)]
#[error("another write command is already in progress")]
pub struct WriteBusy;

impl bookrack_core::Explain for WriteBusy {
    fn explain(&self) -> Problem {
        Problem::new(self.to_string())
            .detail("Another write or curation session is running on the daemon.")
            .hint("Retry once the running write finishes.")
            .retryable(true)
    }
}

/// A paper re-audit was asked for while a paper job on the same
/// library holds that library's paper intake lock.
#[derive(Debug, thiserror::Error)]
#[error("could not re-audit paper metadata: a paper job is running on the library")]
pub struct PaperIntakeBusy;

impl bookrack_core::Explain for PaperIntakeBusy {
    fn explain(&self) -> Problem {
        Problem::new(self.to_string())
            .detail(
                "A paper job on this library holds the paper side's pipeline lock until it \
                 finishes.",
            )
            .hint("Retry once the running paper job finishes (`bookrack queue wait`).")
            .retryable(true)
    }
}

/// Why running a session's write failed.
#[derive(Debug, thiserror::Error)]
pub enum SessionRunError<E> {
    /// The write committed and was announced, but its vector store did
    /// not rebind from disk.
    #[error("refresh vector store after write")]
    RefreshStore(#[source] QueryError),
    /// The blocking task running the write did not finish: the write
    /// panicked. The session ended and released its lock all the same.
    #[error("write session task failed to join")]
    Join(#[source] tokio::task::JoinError),
    /// The write itself failed; nothing was announced.
    #[error(transparent)]
    Op(E),
}

/// What the host hears about sessions.
///
/// Implemented by the host — the daemon pauses its MCP surface around
/// an exclusive write and forwards announcements to its event stream —
/// so this crate never depends on the daemon's events.
pub trait ChangeSink: Send + Sync {
    /// An exclusive session took the write mutex.
    fn exclusive_write_started(&self, intent: &WriteIntent);
    /// A finished write changed `library`.
    fn library_changed(&self, library: &str);
    /// An exclusive session ended; its lock is released right after
    /// this returns.
    fn exclusive_write_ended(&self, intent: &WriteIntent);
}

/// A sink that hears nothing: for hosts with no subscribers, and for
/// intake sessions, whose announcements the queue worker owns.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoopChangeSink;

impl ChangeSink for NoopChangeSink {
    fn exclusive_write_started(&self, _intent: &WriteIntent) {}
    fn library_changed(&self, _library: &str) {}
    fn exclusive_write_ended(&self, _intent: &WriteIntent) {}
}

/// The part every session holds: its intent, its sink, and its locks.
/// Dropping it ends the session — the sink hears an exclusive session
/// end first, then the intake lock an exclusive session may also hold
/// is released, and the session's own lock last.
struct SessionCore {
    intent: WriteIntent,
    sink: Arc<dyn ChangeSink>,
    exclusive: bool,
    // Fields drop in declaration order: the intake lock goes before
    // the write mutex, the reverse of the order they were taken in.
    intake_guard: Option<OwnedMutexGuard<()>>,
    guard: OwnedMutexGuard<()>,
}

impl SessionCore {
    /// An exclusive session over `guard`, already taken, also holding
    /// `intake_guard` when given; tells the sink it started.
    fn exclusive(
        intent: WriteIntent,
        sink: Arc<dyn ChangeSink>,
        intake_guard: Option<OwnedMutexGuard<()>>,
        guard: OwnedMutexGuard<()>,
    ) -> SessionCore {
        sink.exclusive_write_started(&intent);
        SessionCore {
            intent,
            sink,
            exclusive: true,
            intake_guard,
            guard,
        }
    }

    /// Whether this session holds `lock`, as its own lock or as the
    /// intake lock it took beside it.
    fn holds(&self, lock: &Arc<tokio::sync::Mutex<()>>) -> bool {
        Arc::ptr_eq(OwnedMutexGuard::mutex(&self.guard), lock)
            || self
                .intake_guard
                .as_ref()
                .is_some_and(|g| Arc::ptr_eq(OwnedMutexGuard::mutex(g), lock))
    }
}

impl Drop for SessionCore {
    fn drop(&mut self) {
        if self.exclusive {
            self.sink.exclusive_write_ended(&self.intent);
        }
        // The locks are released after this body returns, so the next
        // session starts only once this one's end was heard.
    }
}

/// A session over one library.
pub struct WriteSession<E: Embedder> {
    handle: Arc<LibraryHandle<E>>,
    core: SessionCore,
}

impl<E: Embedder> WriteSession<E> {
    /// An exclusive session on `handle` over the registry's write
    /// mutex, already taken.
    pub(crate) fn exclusive(
        handle: Arc<LibraryHandle<E>>,
        intent: WriteIntent,
        sink: Arc<dyn ChangeSink>,
        guard: OwnedMutexGuard<()>,
    ) -> WriteSession<E> {
        WriteSession {
            handle,
            core: SessionCore::exclusive(intent, sink, None, guard),
        }
    }

    /// An exclusive session on `handle` over the registry's write
    /// mutex, also holding one of the handle's intake locks, both
    /// already taken. The intake lock is released before the write
    /// mutex when the session ends.
    pub(crate) fn exclusive_with_intake(
        handle: Arc<LibraryHandle<E>>,
        intent: WriteIntent,
        sink: Arc<dyn ChangeSink>,
        intake_guard: OwnedMutexGuard<()>,
        guard: OwnedMutexGuard<()>,
    ) -> WriteSession<E> {
        WriteSession {
            handle,
            core: SessionCore::exclusive(intent, sink, Some(intake_guard), guard),
        }
    }

    /// An intake session on `handle` over its per-kind lock, already
    /// taken. It tells no sink anything.
    pub(crate) fn intake(
        handle: Arc<LibraryHandle<E>>,
        kind: ItemKind,
        caller: Caller,
        guard: OwnedMutexGuard<()>,
    ) -> WriteSession<E> {
        let intent = WriteIntent {
            library: handle.name().to_string(),
            region: Region::Intake { kind },
            caller,
            reason: None,
        };
        WriteSession {
            handle,
            core: SessionCore {
                intent,
                sink: Arc::new(NoopChangeSink),
                exclusive: false,
                intake_guard: None,
                guard,
            },
        }
    }

    /// Whether this session holds its handle's intake lock for `kind`:
    /// an intake session of that side, or an exclusive session opened
    /// with that lock beside the write mutex.
    pub(crate) fn holds_intake_lock(&self, kind: ItemKind) -> bool {
        self.core.holds(self.handle.intake_lock(kind))
    }

    /// The handle of the library this session writes.
    pub fn handle(&self) -> &Arc<LibraryHandle<E>> {
        &self.handle
    }

    /// The warm ops of the library this session writes.
    pub fn ops(&self) -> &Ops<E> {
        self.handle.ops()
    }

    /// Who the write is attributed to.
    pub fn caller(&self) -> &Caller {
        &self.core.intent.caller
    }

    /// What the session is for.
    pub fn intent(&self) -> &WriteIntent {
        &self.core.intent
    }
}

impl<E: Embedder + Send + Sync + 'static> WriteSession<E> {
    /// Run an exclusive session's write on a blocking task, then
    /// refresh, announce, and end the session on that same task.
    ///
    /// `op` gets the session and returns its value with the
    /// [`ChangeSet`] it made. The session then rebinds the vector store
    /// the change set names, announces each named library — even when
    /// the rebind failed, since the write itself is already on disk —
    /// and ends. A caller that stops waiting does not stop any of that.
    /// A failed `op` announces nothing; a panicking one is
    /// [`SessionRunError::Join`]. Either way the session ends and its
    /// lock is released.
    pub async fn run_blocking<T, Err, F>(self, op: F) -> Result<T, SessionRunError<Err>>
    where
        T: Send + 'static,
        Err: Send + 'static,
        F: AsyncFnOnce(&mut WriteSession<E>) -> Result<(T, ChangeSet), Err> + Send + 'static,
    {
        run_on_blocking_task(self, op).await
    }

    /// Run a session's write in place on the current task, then
    /// refresh, announce, and end the session, as
    /// [`Self::run_blocking`] does.
    ///
    /// For an intake session, whose caller already runs on a blocking
    /// task and lends `op` borrowed inputs.
    pub async fn run_inline<T, Err, F>(mut self, op: F) -> Result<T, SessionRunError<Err>>
    where
        F: AsyncFnOnce(&mut WriteSession<E>) -> Result<(T, ChangeSet), Err>,
    {
        let outcome = settle(&mut self, op).await;
        drop(self);
        outcome
    }
}

/// A host session: a write to the set of served libraries rather than
/// to one library's stores — a mount, an unmount, a fork. It holds the
/// same write mutex as a library session and has no library handle,
/// since the library it acts on may not be served yet.
pub struct HostWrite {
    core: SessionCore,
}

impl HostWrite {
    /// An exclusive host session over the registry's write mutex,
    /// already taken.
    pub(crate) fn exclusive(
        intent: WriteIntent,
        sink: Arc<dyn ChangeSink>,
        guard: OwnedMutexGuard<()>,
    ) -> HostWrite {
        HostWrite {
            core: SessionCore::exclusive(intent, sink, None, guard),
        }
    }

    /// Who the write is attributed to.
    pub fn caller(&self) -> &Caller {
        &self.core.intent.caller
    }

    /// What the session is for.
    pub fn intent(&self) -> &WriteIntent {
        &self.core.intent
    }

    /// Run the host write on a blocking task, then announce and end the
    /// session on that same task, as [`WriteSession::run_blocking`]
    /// does. A host session has no vector store, so a change set's
    /// refresh is ignored.
    pub async fn run_blocking<T, Err, F>(self, op: F) -> Result<T, SessionRunError<Err>>
    where
        T: Send + 'static,
        Err: Send + 'static,
        F: AsyncFnOnce(&mut HostWrite) -> Result<(T, ChangeSet), Err> + Send + 'static,
    {
        run_on_blocking_task(self, op).await
    }
}

/// What [`settle`] needs from a session: its core, and the vector-store
/// rebind its change set may ask for.
trait Session: Send + 'static {
    fn core(&self) -> &SessionCore;
    async fn refresh(&self, kind: Option<ItemKind>) -> Result<(), QueryError>;
}

impl<E: Embedder + Send + Sync + 'static> Session for WriteSession<E> {
    fn core(&self) -> &SessionCore {
        &self.core
    }

    async fn refresh(&self, kind: Option<ItemKind>) -> Result<(), QueryError> {
        let library = match kind {
            Some(ItemKind::Book) => self.handle.ops().library(),
            Some(ItemKind::Paper) => self.handle.ops().papers_library(),
            Some(ItemKind::Reference) | None => None,
        };
        match library {
            Some(library) => library.refresh_store().await,
            None => Ok(()),
        }
    }
}

impl Session for HostWrite {
    fn core(&self) -> &SessionCore {
        &self.core
    }

    async fn refresh(&self, _kind: Option<ItemKind>) -> Result<(), QueryError> {
        Ok(())
    }
}

/// Drive `session` through `op` and [`settle`] on a blocking task, and
/// end it there.
async fn run_on_blocking_task<S, T, Err, F>(
    mut session: S,
    op: F,
) -> Result<T, SessionRunError<Err>>
where
    S: Session,
    T: Send + 'static,
    Err: Send + 'static,
    F: AsyncFnOnce(&mut S) -> Result<(T, ChangeSet), Err> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Handle::current();
        let outcome = runtime.block_on(settle(&mut session, op));
        drop(session);
        outcome
    })
    .await;
    joined.unwrap_or_else(|e| Err(SessionRunError::Join(e)))
}

/// Run `op`, then act on the change set it returned: rebind, announce
/// every named library, and only then report a failed rebind.
async fn settle<S, T, Err, F>(session: &mut S, op: F) -> Result<T, SessionRunError<Err>>
where
    S: Session,
    F: AsyncFnOnce(&mut S) -> Result<(T, ChangeSet), Err>,
{
    let (value, changes) = op(session).await.map_err(SessionRunError::Op)?;
    let refreshed = session.refresh(changes.refresh_vectors).await;
    for library in &changes.announced_libraries {
        session.core().sink.library_changed(library);
    }
    refreshed.map_err(SessionRunError::RefreshStore)?;
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Duration;

    use bookrack_config::Config;
    use bookrack_core::Explain;
    use bookrack_embed::EmbedError;
    use tokio::sync::Mutex as AsyncMutex;

    use super::*;
    use crate::registry::LibraryRegistry;

    struct FakeEmbedder;

    impl Embedder for FakeEmbedder {
        async fn embed_batch(&self, _texts: &[String]) -> Result<Vec<Vec<f32>>, EmbedError> {
            Ok(Vec::new())
        }
    }

    /// A sink that writes down what it hears, in order.
    #[derive(Default)]
    struct RecordingSink(Mutex<Vec<String>>);

    impl RecordingSink {
        fn heard(&self) -> Vec<String> {
            self.0.lock().expect("sink lock").clone()
        }
    }

    impl ChangeSink for RecordingSink {
        fn exclusive_write_started(&self, intent: &WriteIntent) {
            self.0
                .lock()
                .expect("sink lock")
                .push(format!("started {}", intent.library));
        }
        fn library_changed(&self, library: &str) {
            self.0
                .lock()
                .expect("sink lock")
                .push(format!("changed {library}"));
        }
        fn exclusive_write_ended(&self, intent: &WriteIntent) {
            self.0
                .lock()
                .expect("sink lock")
                .push(format!("ended {}", intent.library));
        }
    }

    fn handle(name: &str) -> Arc<LibraryHandle<FakeEmbedder>> {
        let cfg = Arc::new(Config::new(PathBuf::from(format!("/dev/null/{name}"))));
        let ops = Ops::catalog_only(
            cfg.corpus_db(),
            cfg.catalog_db(),
            &cfg.lancedb_dir(),
            cfg.books_dir(),
            cfg.backup_dir(),
        );
        LibraryHandle::new(name, cfg, ops)
    }

    struct Fixture {
        registry: Arc<LibraryRegistry<FakeEmbedder>>,
        sink: Arc<RecordingSink>,
        alpha: Arc<LibraryHandle<FakeEmbedder>>,
    }

    fn fixture() -> Fixture {
        let sink = Arc::new(RecordingSink::default());
        let alpha = handle("alpha");
        let registry = LibraryRegistry::from_handles_with_sink(
            [Arc::clone(&alpha), handle("beta")],
            Arc::clone(&sink) as Arc<dyn ChangeSink>,
        );
        Fixture {
            registry,
            sink,
            alpha,
        }
    }

    fn begin(fx: &Fixture) -> Result<WriteSession<FakeEmbedder>, WriteBusy> {
        fx.registry
            .begin_write(&fx.alpha, Region::Library, Caller::cli())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_second_exclusive_session_is_refused_as_busy_and_retryable() {
        let fx = fixture();
        let held = begin(&fx).expect("the first session opens");

        let Err(busy) = begin(&fx) else {
            panic!("a second library session must be refused while the first is held");
        };
        let problem = busy.explain();
        assert_eq!(
            problem.summary, "another write command is already in progress",
            "the busy summary is the one the control plane already answers with"
        );
        assert!(problem.data.retryable, "busy is retryable: {problem:?}");
        assert!(
            fx.registry
                .begin_host_write(Caller::cli(), "beta", None)
                .is_err(),
            "a host write shares the library sessions' mutex"
        );

        drop(held);
        assert!(
            begin(&fx).is_ok(),
            "the mutex is free once the session ends"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_session_announces_between_its_start_and_its_end() {
        let fx = fixture();
        let session = begin(&fx).expect("session");
        let value = session
            .run_blocking(async |_s| {
                Ok::<_, std::convert::Infallible>((7, ChangeSet::announced("alpha")))
            })
            .await
            .expect("the write succeeds");
        assert_eq!(value, 7);
        assert_eq!(
            fx.sink.heard(),
            ["started alpha", "changed alpha", "ended alpha"],
        );
        assert!(begin(&fx).is_ok(), "the session released its lock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unchanged_session_announces_nothing() {
        let fx = fixture();
        begin(&fx)
            .expect("session")
            .run_blocking(async |_s| {
                Ok::<_, std::convert::Infallible>(((), ChangeSet::unchanged()))
            })
            .await
            .expect("the dry run succeeds");
        assert_eq!(fx.sink.heard(), ["started alpha", "ended alpha"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_write_ends_the_session_without_announcing() {
        let fx = fixture();
        let err = begin(&fx)
            .expect("session")
            .run_blocking(async |_s| Err::<((), ChangeSet), _>("refused"))
            .await
            .expect_err("the write fails");
        assert!(matches!(err, SessionRunError::Op("refused")), "{err:?}");
        assert_eq!(fx.sink.heard(), ["started alpha", "ended alpha"]);
        assert!(begin(&fx).is_ok(), "the session released its lock");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_write_ends_the_session_and_releases_the_lock() {
        let fx = fixture();
        let err = begin(&fx)
            .expect("session")
            .run_blocking(
                async |_s| -> Result<((), ChangeSet), std::convert::Infallible> {
                    panic!("the write body panicked")
                },
            )
            .await
            .expect_err("a panicking write is an error");
        assert!(matches!(err, SessionRunError::Join(_)), "{err:?}");
        assert_eq!(fx.sink.heard(), ["started alpha", "ended alpha"]);
        assert!(begin(&fx).is_ok(), "the session released its lock");
    }

    /// The caller giving up mid-write is the case `run_blocking` exists
    /// for: the write goes on, and its announcement and the release
    /// still follow it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_caller_that_stops_waiting_does_not_split_the_write_from_its_announcement() {
        let fx = fixture();
        let session = begin(&fx).expect("session");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let caller = tokio::spawn(session.run_blocking(async move |_s| {
            entered_tx.send(()).expect("signal entry");
            go_rx.recv().expect("wait for the go");
            Ok::<_, std::convert::Infallible>(((), ChangeSet::announced("alpha")))
        }));
        tokio::task::spawn_blocking(move || entered_rx.recv().expect("the write started"))
            .await
            .expect("entry wait");
        caller.abort();
        assert!(
            caller
                .await
                .expect_err("the caller was aborted")
                .is_cancelled(),
            "the waiting caller is gone"
        );
        go_tx.send(()).expect("release the write");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while fx.sink.heard().len() < 3 {
            assert!(
                std::time::Instant::now() < deadline,
                "the session never ended: {:?}",
                fx.sink.heard()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(
            fx.sink.heard(),
            ["started alpha", "changed alpha", "ended alpha"],
        );
        assert!(begin(&fx).is_ok(), "the session released its lock");
    }

    /// A session whose rebind fails, so the order of announcing and
    /// reporting the failure can be observed through [`settle`].
    struct FailingRefresh(SessionCore);

    impl Session for FailingRefresh {
        fn core(&self) -> &SessionCore {
            &self.0
        }

        async fn refresh(&self, kind: Option<ItemKind>) -> Result<(), QueryError> {
            match kind {
                Some(_) => Err(QueryError::EmptyProbe),
                None => Ok(()),
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_rebind_is_reported_after_the_write_is_announced() {
        let sink = Arc::new(RecordingSink::default());
        let guard = Arc::new(AsyncMutex::new(()))
            .try_lock_owned()
            .expect("fresh mutex");
        let intent = WriteIntent {
            library: "alpha".into(),
            region: Region::Library,
            caller: Caller::cli(),
            reason: None,
        };
        let session = FailingRefresh(SessionCore::exclusive(
            intent,
            Arc::clone(&sink) as Arc<dyn ChangeSink>,
            None,
            guard,
        ));
        let err = run_on_blocking_task(session, async |_s| {
            Ok::<_, std::convert::Infallible>((
                (),
                ChangeSet::announced("alpha").with_refresh(ItemKind::Book),
            ))
        })
        .await
        .expect_err("the rebind fails");
        assert!(
            matches!(err, SessionRunError::RefreshStore(QueryError::EmptyProbe)),
            "{err:?}"
        );
        assert_eq!(
            sink.heard(),
            ["started alpha", "changed alpha", "ended alpha"],
            "a write already on disk is announced even when its rebind fails"
        );
    }

    /// An intake session waits on its handle's own lock, not the
    /// shared write mutex, and tells the registry's sink nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_intake_session_holds_its_handle_lock_and_tells_no_sink() {
        let fx = fixture();
        let session = fx.alpha.intake_session(ItemKind::Book).await;
        assert!(
            fx.alpha.intake_session_is_held(ItemKind::Book),
            "the book intake lock is held by the session"
        );
        assert!(
            !fx.alpha.intake_session_is_held(ItemKind::Paper),
            "the paper intake lock is a different lock"
        );
        let exclusive = begin(&fx).expect("an intake session leaves the write mutex free");
        drop(exclusive);

        let value = session
            .run_inline(async |s| {
                assert_eq!(
                    s.intent().region,
                    Region::Intake {
                        kind: ItemKind::Book
                    }
                );
                Ok::<_, std::convert::Infallible>((
                    "done",
                    ChangeSet::unchanged().with_refresh(ItemKind::Book),
                ))
            })
            .await
            .expect("the intake succeeds");
        assert_eq!(value, "done");
        assert!(
            !fx.alpha.intake_session_is_held(ItemKind::Book),
            "the intake lock is released once the session ends"
        );
        assert_eq!(
            fx.sink.heard(),
            ["started alpha", "ended alpha"],
            "only the exclusive session was heard"
        );
    }

    fn begin_paper_reaudit(fx: &Fixture) -> Result<WriteSession<FakeEmbedder>, crate::OpsError> {
        fx.registry.begin_paper_reaudit(&fx.alpha, 7, Caller::cli())
    }

    /// While a paper job holds the paper intake lock, a paper re-audit
    /// is refused busy before its session starts: the sink hears
    /// nothing and the write mutex it took is free again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paper_reaudit_is_refused_busy_while_a_paper_job_holds_the_intake_lock() {
        let fx = fixture();
        let job = fx.alpha.intake_session(ItemKind::Paper).await;

        let Err(refused) = begin_paper_reaudit(&fx) else {
            panic!("a paper re-audit must be refused while a paper job holds the intake lock");
        };
        assert!(
            matches!(refused, crate::OpsError::PaperIntakeBusy(_)),
            "{refused:?}"
        );
        let problem = refused.explain();
        assert_eq!(
            problem.summary,
            "could not re-audit paper metadata: a paper job is running on the library"
        );
        assert!(problem.data.retryable, "{problem:?}");
        assert!(
            fx.sink.heard().is_empty(),
            "a refused re-audit tells the sink nothing: {:?}",
            fx.sink.heard()
        );
        assert!(
            begin(&fx).is_ok(),
            "the refused re-audit released the write mutex it took"
        );
        drop(job);
    }

    /// While another exclusive session holds the write mutex, a paper
    /// re-audit is refused busy without touching the intake lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paper_reaudit_is_refused_busy_while_another_write_holds_the_mutex() {
        let fx = fixture();
        let held = begin(&fx).expect("the first session opens");

        let Err(refused) = begin_paper_reaudit(&fx) else {
            panic!("a paper re-audit must be refused while another write holds the mutex");
        };
        assert!(
            matches!(refused, crate::OpsError::WriteBusy(_)),
            "{refused:?}"
        );
        assert!(
            !fx.alpha.intake_session_is_held(ItemKind::Paper),
            "the refused re-audit left the paper intake lock alone"
        );
        drop(held);
        assert_eq!(fx.sink.heard(), ["started alpha", "ended alpha"]);
    }

    /// A paper re-audit's session holds the write mutex and the paper
    /// intake lock, and releases both when it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paper_reaudit_session_holds_the_mutex_and_the_paper_intake_lock() {
        let fx = fixture();
        let session = begin_paper_reaudit(&fx).expect("the re-audit session opens");
        assert_eq!(
            session.intent().region,
            Region::Curation {
                kind: ItemKind::Paper,
                intake_id: 7
            }
        );
        assert!(session.holds_intake_lock(ItemKind::Paper));
        assert!(
            !session.holds_intake_lock(ItemKind::Book),
            "the book intake lock is a different lock"
        );
        assert!(fx.alpha.intake_session_is_held(ItemKind::Paper));
        assert!(begin(&fx).is_err(), "the session holds the write mutex");

        drop(session);
        assert!(!fx.alpha.intake_session_is_held(ItemKind::Paper));
        assert!(begin(&fx).is_ok(), "the session released the write mutex");
        assert_eq!(
            fx.sink.heard(),
            [
                "started alpha",
                "ended alpha",
                "started alpha",
                "ended alpha"
            ],
        );
    }

    /// A paper re-audit run in a session that does not hold the paper
    /// intake lock takes it without waiting, so a paper job holding it
    /// refuses the re-audit busy instead of holding up the session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paper_reaudit_in_a_plain_session_does_not_wait_for_a_paper_job() {
        let fx = fixture();
        let job = fx.alpha.intake_session(ItemKind::Paper).await;
        let mut session = begin(&fx).expect("session");
        assert!(!session.holds_intake_lock(ItemKind::Paper));

        let refused = LibraryHandle::reaudit_paper(
            &mut session,
            7,
            &bookrack_metadata::paper::PaperAuditProfile::default(),
            &bookrack_metadata::paper::PaperAuditData::default(),
        )
        .expect_err("the paper job holds the intake lock");
        assert!(
            matches!(refused, crate::OpsError::PaperIntakeBusy(_)),
            "{refused:?}"
        );
        drop(session);
        drop(job);
    }

    /// An intake session holds its own side's intake lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_intake_session_holds_its_own_sides_intake_lock() {
        let fx = fixture();
        let session = fx.alpha.intake_session(ItemKind::Paper).await;
        assert!(session.holds_intake_lock(ItemKind::Paper));
        assert!(!session.holds_intake_lock(ItemKind::Book));
    }

    /// How long a task that should be waiting is watched before the
    /// test concludes it is.
    const WAITING_FOR: Duration = Duration::from_millis(150);

    /// An exclusive session a queued job waits for: it waits out a held
    /// write rather than being refused, takes the side's intake lock only
    /// once it has the mutex, and then holds both until it ends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_waited_exclusive_session_queues_behind_a_held_write_and_holds_both_locks() {
        let fx = fixture();
        let held = begin(&fx).expect("the first session opens");
        let region = Region::Item {
            kind: ItemKind::Paper,
            intake_id: 7,
        };
        let waiting = {
            let (registry, alpha, region) = (
                Arc::clone(&fx.registry),
                Arc::clone(&fx.alpha),
                region.clone(),
            );
            tokio::spawn(async move {
                registry
                    .wait_exclusive_write(&alpha, ItemKind::Paper, region, Caller::cli())
                    .await
            })
        };
        tokio::time::sleep(WAITING_FOR).await;
        assert!(
            !waiting.is_finished(),
            "the session waits for the held write instead of opening beside it"
        );
        assert!(
            !fx.alpha.intake_session_is_held(ItemKind::Paper),
            "the intake lock is taken only once the mutex is"
        );
        drop(held);

        let session = waiting.await.expect("the waiting session opens");
        assert_eq!(session.intent().region, region);
        assert!(session.holds_intake_lock(ItemKind::Paper));
        assert!(
            !session.holds_intake_lock(ItemKind::Book),
            "the book intake lock is a different lock"
        );
        assert!(begin(&fx).is_err(), "the session holds the write mutex");
        drop(session);
        assert_eq!(
            fx.sink.heard(),
            [
                "started alpha",
                "ended alpha",
                "started alpha",
                "ended alpha"
            ],
        );
        assert!(!fx.alpha.intake_session_is_held(ItemKind::Paper));
        assert!(begin(&fx).is_ok(), "the session released the write mutex");
    }

    /// A maintenance host that refuses every embedder request: a job
    /// that asks for one fails, and one that does not never notices.
    struct NoEmbedders;

    impl crate::pipeline::maintenance::MaintenanceEmbedders for NoEmbedders {
        type Client = FakeEmbedder;

        fn config(&self) -> eyre::Result<bookrack_config::EmbedConfig> {
            Err(eyre::eyre!("no embedding configuration here"))
        }

        fn client(&self, _config: &bookrack_config::EmbedConfig) -> eyre::Result<FakeEmbedder> {
            Err(eyre::eyre!("no embedder here"))
        }

        async fn resolve_checked(
            &self,
        ) -> eyre::Result<(bookrack_config::EmbedConfig, FakeEmbedder)> {
            Err(eyre::eyre!("no embedder here"))
        }
    }

    /// Run the maintenance job `op` on alpha's paper side on a blocking
    /// task of its own, as the queue worker runs one.
    fn spawn_job(
        fx: &Fixture,
        op: bookrack_core::queue::JobOp,
    ) -> tokio::task::JoinHandle<eyre::Result<crate::pipeline::maintenance::MaintenanceReport>>
    {
        let (registry, alpha) = (Arc::clone(&fx.registry), Arc::clone(&fx.alpha));
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(registry.run_maintenance(
                &alpha,
                ItemKind::Paper,
                &op,
                &NoEmbedders,
            ))
        })
    }

    /// A removal job runs in an exclusive session: it waits for a held
    /// write, and the sink hears its session start and end around the
    /// removal, whether or not the removal goes through. A job of any
    /// other kind runs beside the held write and tells the sink nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_a_removal_job_waits_for_the_write_mutex_and_pauses_the_sink() {
        let fx = fixture();
        let held = begin(&fx).expect("the first session opens");

        let drop_job = spawn_job(&fx, bookrack_core::queue::JobOp::VectorsDrop);
        let _ = tokio::time::timeout(Duration::from_secs(10), drop_job)
            .await
            .expect("a job other than a removal does not wait for the held write")
            .expect("the job joins");
        assert_eq!(fx.sink.heard(), ["started alpha"]);

        let removal = spawn_job(
            &fx,
            bookrack_core::queue::JobOp::Remove(bookrack_core::queue::RemoveJob {
                intake_id: 7,
                expected_fingerprint: "unseen".to_string(),
            }),
        );
        tokio::time::sleep(WAITING_FOR).await;
        assert!(
            !removal.is_finished(),
            "a removal job waits for the held write"
        );
        drop(held);
        let outcome = removal.await.expect("the removal joins");
        assert!(
            outcome.is_err(),
            "a library with no catalog has nothing to remove: {outcome:?}"
        );
        assert_eq!(
            fx.sink.heard(),
            [
                "started alpha",
                "ended alpha",
                "started alpha",
                "ended alpha"
            ],
        );
        assert!(
            !fx.alpha.intake_session_is_held(ItemKind::Paper),
            "the removal's session released the intake lock"
        );
    }
}
