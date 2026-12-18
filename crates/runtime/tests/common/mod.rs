// SPDX-License-Identifier: Apache-2.0

//! Bring-up plumbing shared by the daemon integration suite.
//!
//! Host isolation is not this module's job: every test in the suite
//! opens with `bookrack_test_support::process_env`, which owns the
//! environment the daemon reads. What lives here is the deadline the
//! suite runs under, the option builder, the join helper that keeps a
//! failed driver from wedging the foreground loop, and the control
//! socket client.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use bookrack_config::REGISTRY_ENV;
use bookrack_runtime::{DaemonRuntime, RuntimeOpts};
use eyre::{Result, eyre};

/// Upper bound on one test's daemon lifetime. A driver that dies
/// before `daemon.shutdown` reaches the daemon would otherwise leave
/// `run_until_shutdown` blocked on the broadcast forever; the
/// deadline turns that hang into a failure.
pub const TEST_DEADLINE: Duration = Duration::from_secs(60);

/// The name [`build_opts`] registers a test's data root under, and so
/// the name the daemon serves it by.
pub const LIBRARY: &str = "main";

/// Register `data_dir` as [`LIBRARY`] in the registry the process
/// environment names, beside any entry already there.
pub fn register_library(data_dir: &Path) {
    let registry = std::env::var_os(REGISTRY_ENV)
        .map(PathBuf::from)
        .expect("the process environment names a registry");
    bookrack_test_support::register_root(&registry, LIBRARY, data_dir);
}

/// Headless bring-up options for a daemon that serves `data_dir` by
/// name: the root is registered by [`register_library`], and the
/// daemon selects [`LIBRARY`] as `--library` would.
pub fn build_opts(
    data_dir: PathBuf,
    runtime_dir: PathBuf,
    spawn_queue_worker: bool,
) -> RuntimeOpts {
    register_library(&data_dir);
    let mut opts = RuntimeOpts::headless(Some(LIBRARY.to_string()));
    opts.spawn_queue_worker = spawn_queue_worker;
    opts.runtime_dir = Some(runtime_dir);
    opts
}

/// Drive `run_until_shutdown` and the test's driver task to completion
/// under [`TEST_DEADLINE`]. If the driver fails before its
/// `daemon.shutdown` reaches the daemon, the broadcast is fired here
/// so the foreground loop still drains and the driver's own error is
/// what surfaces.
pub async fn join_with_deadline(
    runtime: DaemonRuntime,
    repl_handle: tokio::task::JoinHandle<Result<()>>,
    driver: tokio::task::JoinHandle<Result<()>>,
) -> Result<()> {
    let shutdown_tx = runtime.shutdown_tx.clone();
    tokio::time::timeout(TEST_DEADLINE, async move {
        let run = tokio::spawn(runtime.run_until_shutdown(None, repl_handle));
        let driver_result = match driver.await {
            Ok(result) => result,
            Err(join_err) => Err(eyre!("driver task failed: {join_err}")),
        };
        // Idempotent when the driver already sent `daemon.shutdown`;
        // unwedges the foreground loop when it died before doing so.
        let _ = shutdown_tx.send(());
        let run_result = run
            .await
            .map_err(|join_err| eyre!("runtime task failed: {join_err}"))?;
        driver_result.and(run_result)
    })
    .await
    .map_err(|_| eyre!("test deadline elapsed before daemon shutdown"))?
}

// Each test binary consumes its own subset of these helpers; the
// unused remainder must not fail that binary's `-D warnings` build.
#[allow(unused_imports)]
#[cfg(unix)]
pub use socket::{Reader, Writer, await_channel, connect, recv, send, settle};

#[cfg(unix)]
mod socket {
    use std::path::Path;
    use std::time::Duration;

    use eyre::{Result, eyre};
    use serde_json::Value;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
    use tokio::net::UnixStream;

    pub type Reader = Lines<BufReader<ReadHalf<UnixStream>>>;
    pub type Writer = WriteHalf<UnixStream>;

    /// Connect to the control socket, retrying inside a fixed window
    /// so the driver never races the accept loop's bring-up.
    pub async fn connect(sock: &Path) -> Result<(Reader, Writer)> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match UnixStream::connect(sock).await {
                Ok(stream) => break stream,
                Err(_) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(err) => return Err(eyre!("control socket never accepted: {err}")),
            }
        };
        let (read_half, write_half) = tokio::io::split(stream);
        Ok((BufReader::new(read_half).lines(), write_half))
    }

    pub async fn send(writer: &mut Writer, line: &str) -> Result<()> {
        writer.write_all(line.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        Ok(())
    }

    pub async fn recv(reader: &mut Reader) -> Result<Value> {
        let line = reader
            .next_line()
            .await?
            .ok_or_else(|| eyre!("connection closed before response"))?;
        Ok(serde_json::from_str(&line)?)
    }

    /// How long [`settle`] waits for a queued maintenance job to end.
    const SETTLE_DEADLINE: Duration = Duration::from_secs(40);

    /// The request ids [`settle`] polls `queue.list` under, clear of
    /// the small sequential ids the tests number their own calls with.
    const SETTLE_IDS: u64 = 1_000_000;

    /// The frame `response` stands for once the maintenance job it
    /// queued has ended, read back from the job's row as a client
    /// waiting on the job reads it.
    ///
    /// A reply naming one queued job (`job_ids`) whose row is a
    /// maintenance job is waited on by polling `queue.list` on this
    /// connection. A job that ends `done` becomes a frame carrying its
    /// `result`; one that ends `failed` becomes an `error` frame carrying
    /// its `error_code`, the `problem`'s summary as the message and its
    /// three parts as `data` — or, for a failure the daemon did not
    /// classify, the internal-error code and the flattened `error`.
    /// Every other frame, an ingest's reply among them, is returned as
    /// it came.
    pub async fn settle(reader: &mut Reader, w: &mut Writer, response: Value) -> Result<Value> {
        let Some([job_id]) = response["result"]["job_ids"].as_array().map(Vec::as_slice) else {
            return Ok(response);
        };
        let job_id = job_id
            .as_str()
            .ok_or_else(|| eyre!("a job id that is not a string: {response}"))?
            .to_string();
        let deadline = tokio::time::Instant::now() + SETTLE_DEADLINE;
        let mut poll = SETTLE_IDS;
        let row = loop {
            poll += 1;
            let req = serde_json::json!({
                "jsonrpc": "2.0", "id": poll, "method": "queue.list", "params": null,
            });
            send(w, &req.to_string()).await?;
            let listed = loop {
                let frame = recv(reader).await?;
                if frame["id"].as_u64() == Some(poll) {
                    break frame;
                }
            };
            let row = listed["result"]["jobs"]
                .as_array()
                .and_then(|rows| rows.iter().find(|row| row["id"].as_str() == Some(&job_id)))
                .cloned()
                .ok_or_else(|| eyre!("queue.list carries no row for job {job_id}: {listed}"))?;
            if row["op"]["type"].as_str() == Some("ingest") {
                return Ok(response);
            }
            if !matches!(row["state"].as_str(), Some("pending" | "running")) {
                break row;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(eyre!("maintenance job {job_id} did not end: {row}"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let id = response["id"].clone();
        match row["state"].as_str() {
            Some("done") => Ok(serde_json::json!({
                "jsonrpc": "2.0", "id": id, "result": row["result"],
            })),
            Some("failed") => {
                let (message, data) = match row.get("problem").filter(|p| !p.is_null()) {
                    Some(problem) => {
                        let mut data = problem.clone();
                        let summary = data
                            .as_object_mut()
                            .and_then(|fields| fields.remove("summary"))
                            .unwrap_or(Value::Null);
                        (summary, data)
                    }
                    None => (
                        row["error"].clone(),
                        serde_json::json!({ "retryable": false }),
                    ),
                };
                let code = row
                    .get("error_code")
                    .cloned()
                    .unwrap_or(Value::from(-32603));
                Ok(serde_json::json!({
                    "jsonrpc": "2.0", "id": id,
                    "error": { "code": code, "message": message, "data": data },
                }))
            }
            other => Err(eyre!("maintenance job {job_id} ended {other:?}: {row}")),
        }
    }

    /// Skip frames until a notification on `channel` arrives, bounded
    /// by `timeout`.
    pub async fn await_channel(
        reader: &mut Reader,
        channel: &str,
        timeout: Duration,
    ) -> Result<Value> {
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => return Err(eyre!("timed out waiting for channel {channel}")),
                frame = reader.next_line() => {
                    let line = frame?.ok_or_else(|| eyre!("eof while awaiting {channel}"))?;
                    let v: Value = serde_json::from_str(&line)?;
                    if v.get("method").is_some()
                        && v["params"]["channel"].as_str() == Some(channel)
                    {
                        return Ok(v);
                    }
                }
            }
        }
    }
}
