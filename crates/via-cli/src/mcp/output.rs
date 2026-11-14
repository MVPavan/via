//! The server's stdout and stderr (spec `docs/specs/mcp.md` §2.1, §5.3):
//! bounded queues that never make the caller wait, each drained by its own
//! writer task. Serving (deadlines, cancellation, EOF, framing failure)
//! therefore never waits for a client that does not read its output.
//!
//! Policies: stdout holds at most [`LINES_MAX`] lines and [`BYTES_MAX`]
//! bytes; a line past either bound means the client has stopped reading
//! while it keeps writing, and the server ends (exit 1). stderr holds at
//! most [`DIAGNOSTICS_MAX`] lines; past that a line is dropped and counted,
//! and the count is written before the next line that fits.

use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};

use serde_json::Value;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{
        mpsc::{self, error::TrySendError},
        watch,
    },
    task::JoinSet,
};

/// Lines stdout may hold before the server ends.
pub(super) const LINES_MAX: usize = 1024;

/// Bytes stdout may hold before the server ends: nine maximal answers
/// (each a 1 MiB C1 reply, carried twice and escaped) fit.
pub(super) const BYTES_MAX: usize = 16 * 1024 * 1024;

/// stderr lines held; later ones are dropped and counted.
pub(super) const DIAGNOSTICS_MAX: usize = 64;

/// One stdout line, and the call it answers or reports on: a line whose
/// call was cancelled before the writer takes it is never written.
struct Line {
    bytes: Vec<u8>,
    cancelled: Option<watch::Receiver<bool>>,
}

struct Shared {
    /// Holds [`LINES_MAX`] lines.
    lines: mpsc::Sender<Line>,
    queued_bytes: AtomicUsize,
    overflow: watch::Sender<bool>,
    /// Holds [`DIAGNOSTICS_MAX`] lines.
    diagnostics: mpsc::Sender<Vec<u8>>,
    dropped: AtomicU64,
}

/// Queues lines for stdout and stderr; cloned into each call.
#[derive(Clone)]
pub(super) struct Out(Arc<Shared>);

/// The writer ends of [`Out`], for [`Out::new`]'s caller to start.
pub(super) struct Writers {
    lines: mpsc::Receiver<Line>,
    diagnostics: mpsc::Receiver<Vec<u8>>,
}

impl Out {
    pub(super) fn new() -> (Self, Writers) {
        let (lines, lines_rx) = mpsc::channel(LINES_MAX);
        let (diagnostics, diagnostics_rx) = mpsc::channel(DIAGNOSTICS_MAX);
        let out = Self(Arc::new(Shared {
            lines,
            queued_bytes: AtomicUsize::new(0),
            overflow: watch::Sender::new(false),
            diagnostics,
            dropped: AtomicU64::new(0),
        }));
        let writers = Writers {
            lines: lines_rx,
            diagnostics: diagnostics_rx,
        };
        (out, writers)
    }

    /// Queues a line not tied to a call.
    pub(super) fn send(&self, line: &Value) {
        self.queue(line, None);
    }

    /// Queues a line of a call; it is dropped unwritten if the call is
    /// cancelled before the writer takes it.
    pub(super) fn send_for(&self, line: &Value, cancelled: &watch::Receiver<bool>) {
        self.queue(line, Some(cancelled.clone()));
    }

    fn queue(&self, line: &Value, cancelled: Option<watch::Receiver<bool>>) {
        let shared = &self.0;
        if *shared.overflow.borrow() {
            return;
        }
        let Ok(mut bytes) = serde_json::to_vec(line) else {
            return;
        };
        bytes.push(b'\n');
        let length = bytes.len();
        if shared.queued_bytes.fetch_add(length, Ordering::AcqRel) + length > BYTES_MAX {
            shared.queued_bytes.fetch_sub(length, Ordering::AcqRel);
            shared.overflow.send_replace(true);
            return;
        }
        // Closed: the writer ended because stdout failed, and the client
        // can receive nothing more.
        if let Err(TrySendError::Full(_)) = shared.lines.try_send(Line { bytes, cancelled }) {
            shared.queued_bytes.fetch_sub(length, Ordering::AcqRel);
            shared.overflow.send_replace(true);
        }
    }

    /// Queues one stderr line; dropped and counted when stderr is behind.
    pub(super) fn diagnostic(&self, text: &str) {
        let mut line = format!("via mcp: {text}").into_bytes();
        line.push(b'\n');
        if let Err(TrySendError::Full(_)) = self.0.diagnostics.try_send(line) {
            self.0.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Resolves once stdout overflowed (see the module's policies).
    pub(super) async fn overflowed(&self) {
        let mut overflow = self.0.overflow.subscribe();
        // The sender lives in `self`, so the wait cannot fail.
        let _ = overflow.wait_for(|overflowed| *overflowed).await;
    }
}

impl Writers {
    /// Starts both writers on `tasks`; each ends when its output fails, or
    /// once its queue is written after every [`Out`] is gone.
    pub(super) fn spawn<W, E>(self, out: &Out, stdout: W, stderr: E, tasks: &mut JoinSet<()>)
    where
        W: AsyncWrite + Unpin + Send + 'static,
        E: AsyncWrite + Unpin + Send + 'static,
    {
        tasks.spawn(write_lines(stdout, self.lines, Arc::clone(&out.0)));
        tasks.spawn(write_diagnostics(
            stderr,
            self.diagnostics,
            Arc::clone(&out.0),
        ));
    }
}

async fn write_lines<W: AsyncWrite + Unpin>(
    mut stdout: W,
    mut lines: mpsc::Receiver<Line>,
    shared: Arc<Shared>,
) {
    // Weak: the channel's sender lives in `Shared`, so the queue ends, once
    // written, when the last `Out` is gone.
    let sender = Arc::downgrade(&shared);
    drop(shared);
    while let Some(line) = lines.recv().await {
        if let Some(shared) = sender.upgrade() {
            shared
                .queued_bytes
                .fetch_sub(line.bytes.len(), Ordering::AcqRel);
        }
        // §5.3: nothing is written for a call cancelled before this point.
        if line
            .cancelled
            .as_ref()
            .is_some_and(|cancelled| *cancelled.borrow())
        {
            continue;
        }
        if stdout.write_all(&line.bytes).await.is_err() || stdout.flush().await.is_err() {
            return;
        }
    }
}

async fn write_diagnostics<E: AsyncWrite + Unpin>(
    mut stderr: E,
    mut lines: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
) {
    let sender = Arc::downgrade(&shared);
    drop(shared);
    while let Some(line) = lines.recv().await {
        let dropped = sender
            .upgrade()
            .map_or(0, |shared| shared.dropped.swap(0, Ordering::AcqRel));
        if dropped > 0 {
            let note = format!("via mcp: {dropped} diagnostic lines dropped\n");
            if stderr.write_all(note.as_bytes()).await.is_err() {
                return;
            }
        }
        if stderr.write_all(&line).await.is_err() || stderr.flush().await.is_err() {
            return;
        }
    }
}
