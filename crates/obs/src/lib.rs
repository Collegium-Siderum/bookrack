// SPDX-License-Identifier: Apache-2.0

//! Process-level tracing subscriber for the executable entry points.
//!
//! Library crates emit spans and events through the `tracing` facade and
//! never install a subscriber. The two executables — `cli` and `mcp` —
//! call [`init`] once at startup to route those events: human-readable
//! lines to stderr, structured JSON lines to a rolling file under the
//! caller-chosen logs directory. Keeping the subscriber here means the
//! heavyweight `tracing-subscriber` and `tracing-appender` dependencies
//! stay at the entry points and out of every library crate.

use std::backtrace::Backtrace;
use std::io;
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bookrack_config::{DEFAULT_LOG, DEFAULT_LOG_CONSOLE, LogConfig};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};

pub mod stream;

pub use stream::{BroadcastLayer, LogEvent, LogStreamHandle};
pub use tracing_appender::non_blocking::WorkerGuard;

/// Install the global subscriber and return its flush guard plus the
/// in-process log stream handle.
///
/// The subscriber carries three filtered layers driven by independent
/// `EnvFilter` directives so the attached terminal, the persisted
/// operational log, and live subscribers can run at different
/// verbosities:
///
/// * The **stderr console layer** writes human-readable lines and is
///   filtered by [`LogConfig::console_level`]. Default `error` keeps
///   an attached terminal clear of daemon-internal telemetry; set
///   `BOOKRACK_LOG_CONSOLE` to override.
/// * The **file layer** writes JSON lines to a daily-rolling
///   `bookrack.log` under `logs_dir` (created if missing) and is
///   filtered by [`LogConfig::directive`].
/// * The **broadcast layer** mirrors events into the returned
///   [`LogStreamHandle`] for in-process consumers (ring-buffered tail
///   reads, live broadcast subscribers), filtered by the same
///   directive as the file layer so on-disk and in-memory audit views
///   stay aligned.
///
/// Stdout is left alone for command results, so the two output streams
/// never interleave. An unparseable directive on any layer is replaced
/// with the corresponding default rather than panicking, so a typo in an
/// environment variable cannot brick startup.
///
/// When the logs directory cannot be created or is not writable, the file
/// layer is omitted and a notice is printed to stderr; stderr logging
/// and the broadcast layer continue. The returned guard is then `None`.
///
/// Also installs a panic hook that writes a crash report under the same
/// logs directory (see [`install_crash_hook`]).
///
/// The returned [`WorkerGuard`] owns the non-blocking writer's background
/// thread. The caller must hold it for the program's lifetime — typically
/// `let (_guard, log_stream) = bookrack_obs::init(&logs_dir, &log);` in
/// `main` — so buffered lines flush on exit.
pub fn init(logs_dir: &Path, log: &LogConfig) -> (Option<WorkerGuard>, LogStreamHandle) {
    let logs_dir = logs_dir.to_path_buf();

    let file_filter =
        EnvFilter::try_new(&log.directive).unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG));
    let console_filter = EnvFilter::try_new(&log.console_level)
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_CONSOLE));
    let broadcast_filter =
        EnvFilter::try_new(&log.directive).unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG));

    let (file_layer, guard) = build_file_layer(&logs_dir, file_filter);

    let console = fmt::layer()
        .with_writer(io::stderr)
        .with_filter(console_filter);

    let log_stream = LogStreamHandle::default();
    let broadcast = BroadcastLayer::new(log_stream.clone()).with_filter(broadcast_filter);

    // `try_init` instead of `init`: a process that already installed a
    // global subscriber — an embedding host with its own tracing
    // setup, or a test booting two runtimes back to back — keeps the
    // first subscriber instead of panicking. The layers built above
    // are then dropped, and the returned stream handle serves no
    // events; every entry point that owns its process gets the full
    // three-layer stack as before.
    if tracing_subscriber::registry()
        .with(console)
        .with(file_layer)
        .with(broadcast)
        .try_init()
        .is_err()
    {
        eprintln!("bookrack: tracing subscriber already installed; keeping the existing one");
    }

    install_crash_hook(logs_dir);

    (guard, log_stream)
}

/// Assemble the JSON file layer that writes to a daily-rolling
/// `bookrack.log` under `logs_dir`, creating the directory if it is
/// missing.
///
/// Layer and guard travel together: when `logs_dir` cannot be created or
/// does not accept file creation, both are `None` and a notice goes to
/// stderr, so a caller holding a `Some` guard always has a live file
/// layer behind it and a `None` guard always means file logging is off.
fn build_file_layer<S>(
    logs_dir: &Path,
    filter: EnvFilter,
) -> (Option<impl Layer<S>>, Option<WorkerGuard>)
where
    S: tracing::Subscriber + for<'a> LookupSpan<'a>,
{
    // The directory may not exist yet; the appender does not create
    // it, so do it here.
    let writable = std::fs::create_dir_all(logs_dir).is_ok() && probe_writable(logs_dir);
    if !writable {
        eprintln!(
            "bookrack: file logging disabled; {} is not writable",
            logs_dir.display()
        );
        return (None, None);
    }

    let file_appender = tracing_appender::rolling::daily(logs_dir, "bookrack.log");
    let (file_writer, worker_guard) = tracing_appender::non_blocking(file_appender);
    let file = fmt::layer()
        .json()
        .with_writer(file_writer)
        .with_filter(filter);
    (Some(file), Some(worker_guard))
}

/// Probe whether `dir` accepts file creation by writing and removing a
/// short-named sentinel file. Returns `true` on success; a read-only
/// volume, a directory the process may not write to, and one that is
/// gone all answer `false`.
pub fn probe_writable(dir: &Path) -> bool {
    let probe = dir.join(".bookrack-writable-probe");
    let opened = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&probe);
    match opened {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Install a panic hook that writes a crash report to `logs_dir` before
/// chaining to the previously installed hook (so the default panic message
/// still reaches stderr).
///
/// The report carries what `std` can supply without extra dependencies:
/// the panic message and location, a backtrace, the build version, and the
/// host OS. Richer context the crash-tracking design calls for — a system
/// resource snapshot, GPU memory, the resolved config, and the failing
/// book's span fields — needs further crates and a span-capturing layer,
/// and is left for a follow-up.
fn install_crash_hook(logs_dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = panic_message(info);
        if is_broken_pipe_panic(&message) {
            std::process::exit(0);
        }
        let backtrace = Backtrace::force_capture().to_string();
        let location = info.location().map(|loc| loc.to_string());
        match write_crash_report(&logs_dir, &message, location.as_deref(), &backtrace) {
            Ok(path) => eprintln!("bookrack: crash report written to {}", path.display()),
            Err(e) => eprintln!("bookrack: could not write crash report: {e}"),
        }
        previous(info);
    }));
}

/// Recognise the panic raised by `std::io::stdio::_print` / `_eprint` when
/// the receiving end of stdout or stderr is gone — the typical
/// `bookrack ... | head` shape. The classifier accepts either casing of
/// `broken pipe` so it matches both the `io::Error` `Display` impl and the
/// raw OS message variants.
fn is_broken_pipe_panic(message: &str) -> bool {
    let needle = "broken pipe";
    let lower = message.to_ascii_lowercase();
    lower.contains(needle)
}

/// Extract a human-readable message from a panic payload, which is a
/// `&str` or `String` in the common cases.
fn panic_message(info: &PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "<non-string panic payload>".to_string()
    }
}

/// Write a crash report file under `logs_dir`, named by the wall-clock
/// time so concurrent panics do not clobber each other, and return its
/// path.
fn write_crash_report(
    logs_dir: &Path,
    message: &str,
    location: Option<&str>,
    backtrace: &str,
) -> io::Result<PathBuf> {
    std::fs::create_dir_all(logs_dir)?;
    let unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let path = logs_dir.join(format!("crash-{unix_ms}.txt"));
    std::fs::write(
        &path,
        render_crash_report(unix_ms, message, location, backtrace),
    )?;
    Ok(path)
}

/// Render the crash report body.
fn render_crash_report(
    unix_ms: u128,
    message: &str,
    location: Option<&str>,
    backtrace: &str,
) -> String {
    format!(
        "bookrack crash report\n\
         =====================\n\
         time (unix ms): {unix_ms}\n\
         version:        {}\n\
         os/arch:        {}/{}\n\
         location:       {}\n\
         panic:          {message}\n\
         \n\
         backtrace:\n{backtrace}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        location.unwrap_or("<unknown>"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing::subscriber::with_default;
    use tracing_subscriber::Registry;

    /// A unique, not-yet-created directory path under the system temp
    /// directory.
    fn scratch_dir(tag: &str, line: u32) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bookrack-obs-{tag}-{}-{line}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// Concatenate every rolling log file the appender wrote into `dir`.
    fn read_log_files(dir: &Path) -> String {
        let mut body = String::new();
        for entry in std::fs::read_dir(dir).expect("read logs dir") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("bookrack.log") {
                body.push_str(&std::fs::read_to_string(entry.path()).expect("read log file"));
            }
        }
        body
    }

    #[test]
    fn file_layer_writes_json_lines_into_a_created_logs_dir() {
        let dir = scratch_dir("filelayer-ok", line!());
        let (layer, guard) = build_file_layer::<Registry>(&dir, EnvFilter::new("info"));
        let layer = layer.expect("file layer present for a writable dir");
        let guard = guard.expect("guard present whenever the file layer is");

        with_default(Registry::default().with(layer), || {
            tracing::info!(target: "obs_test", count = 7_i64, "to the file");
        });
        // Dropping the guard flushes the non-blocking writer's queue.
        drop(guard);

        let body = read_log_files(&dir);
        let line = body
            .lines()
            .find(|l| l.contains("to the file"))
            .expect("event reached the log file");
        let parsed: serde_json::Value = serde_json::from_str(line).expect("log line is JSON");
        assert_eq!(parsed["level"], "INFO");
        assert_eq!(parsed["target"], "obs_test");
        assert_eq!(parsed["fields"]["message"], "to the file");
        assert_eq!(parsed["fields"]["count"], 7);
        // The writability probe leaves nothing behind.
        assert!(!dir.join(".bookrack-writable-probe").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn file_layer_honours_the_supplied_filter() {
        let dir = scratch_dir("filelayer-filter", line!());
        let (layer, guard) = build_file_layer::<Registry>(&dir, EnvFilter::new("warn"));
        let layer = layer.expect("file layer present for a writable dir");

        with_default(Registry::default().with(layer), || {
            tracing::info!(target: "obs_test", "below the directive");
            tracing::error!(target: "obs_test", "above the directive");
        });
        drop(guard);

        let body = read_log_files(&dir);
        assert!(body.contains("above the directive"));
        assert!(!body.contains("below the directive"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn file_layer_and_guard_are_both_absent_when_the_logs_dir_is_not_writable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch_dir("filelayer-readonly", line!());
        std::fs::create_dir_all(&dir).expect("create dir");
        let mut perms = std::fs::metadata(&dir).expect("read perms").permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&dir, perms).expect("chmod 555");

        let (layer, guard) = build_file_layer::<Registry>(&dir, EnvFilter::new("info"));
        let layer_absent = layer.is_none();
        let guard_absent = guard.is_none();

        // Logging through the remaining stack must stay quiet on disk.
        with_default(Registry::default().with(layer), || {
            tracing::error!(target: "obs_test", "dropped on the floor");
        });
        drop(guard);
        let body = read_log_files(&dir);

        let mut restore = std::fs::metadata(&dir).expect("read perms").permissions();
        restore.set_mode(0o755);
        std::fs::set_permissions(&dir, restore).expect("chmod 755");
        std::fs::remove_dir_all(&dir).expect("cleanup");

        assert!(layer_absent, "file layer must be omitted");
        assert!(guard_absent, "guard must be None when the layer is omitted");
        assert!(body.is_empty(), "no log file may be written");
    }

    #[test]
    fn render_includes_the_key_fields() {
        let report = render_crash_report(
            1_700_000_000_000,
            "something went wrong",
            Some("src/lib.rs:42:9"),
            "  0: some::frame",
        );
        assert!(report.contains("time (unix ms): 1700000000000"));
        assert!(report.contains(env!("CARGO_PKG_VERSION")));
        assert!(report.contains(std::env::consts::OS));
        assert!(report.contains("location:       src/lib.rs:42:9"));
        assert!(report.contains("panic:          something went wrong"));
        assert!(report.contains("backtrace:\n  0: some::frame"));
    }

    #[test]
    fn probe_writable_returns_true_for_a_writable_dir() {
        let dir = std::env::temp_dir().join(format!(
            "bookrack-obs-writable-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        assert!(probe_writable(&dir));
        assert!(!dir.join(".bookrack-writable-probe").exists());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn probe_writable_returns_false_for_a_read_only_dir() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "bookrack-obs-readonly-{}-{}",
            std::process::id(),
            line!()
        ));
        std::fs::create_dir_all(&dir).expect("create dir");
        let mut perms = std::fs::metadata(&dir).expect("read perms").permissions();
        perms.set_mode(0o555);
        std::fs::set_permissions(&dir, perms).expect("chmod 555");
        let result = probe_writable(&dir);
        let mut restore = std::fs::metadata(&dir).expect("read perms").permissions();
        restore.set_mode(0o755);
        std::fs::set_permissions(&dir, restore).expect("chmod 755");
        std::fs::remove_dir_all(&dir).expect("cleanup");
        assert!(!result);
    }

    #[test]
    fn broken_pipe_classifier_matches_std_panic_text() {
        // Panic messages produced by the standard library on a closed
        // stdout / stderr come in two shapes depending on the formatter:
        // the io::Error `Display` lowercases the kind, while some
        // platform-emitted variants keep the OS message's casing. The
        // classifier accepts both so the silent-exit path covers each.
        assert!(is_broken_pipe_panic(
            "failed printing to stdout: broken pipe (os error 32)"
        ));
        assert!(is_broken_pipe_panic(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(!is_broken_pipe_panic("unrelated assertion failure"));
        assert!(!is_broken_pipe_panic(""));
    }

    #[test]
    fn write_creates_a_crash_file_in_a_missing_dir() {
        let dir = std::env::temp_dir().join(format!("bookrack-obs-crash-{}", std::process::id()));
        // The logs directory does not exist yet; write must create it.
        let _ = std::fs::remove_dir_all(&dir);
        let path =
            write_crash_report(&dir, "boom", Some("a.rs:1:1"), "<bt>").expect("write report");
        assert!(path.exists());
        assert!(
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        );
        let body = std::fs::read_to_string(&path).expect("read back");
        assert!(body.contains("panic:          boom"));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
