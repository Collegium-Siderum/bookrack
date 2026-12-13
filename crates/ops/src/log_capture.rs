// SPDX-License-Identifier: Apache-2.0

//! Unit-test capture of the tracing events code under test emits.

use std::io::Write;
use std::sync::{Arc, Mutex};

/// A writer the formatted events of one capture land in.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

/// Run `f` on this thread under a subscriber that records every event
/// at debug and above, and return those logged under `target`, each as
/// its JSON record (`level`, `target`, and `fields` with `message`).
pub(crate) fn logged(target: &str, f: impl FnOnce()) -> Vec<serde_json::Value> {
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(captured.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let bytes = captured.0.lock().expect("lock").clone();
    String::from_utf8(bytes)
        .expect("utf-8 log")
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON event"))
        .filter(|event| event["target"] == target)
        .collect()
}
