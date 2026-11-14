//! The server's stdout and stderr (spec `docs/specs/mcp.md` §2.1, §5.3):
//! bounded queues that never make the caller wait, each drained by its own
//! writer (a thread for the process's stdout, a task otherwise). Serving (deadlines, cancellation, EOF, framing failure)
//! therefore never waits for a client that does not read its output.
//!
//! Policies: stdout holds at most [`LINES_MAX`] lines and [`BYTES_MAX`]
//! bytes, the line being written included: each line's reservation lasts
//! until it is written or dropped. A line past either bound means the
//! client has stopped reading while it keeps writing ([`Fault::Unread`]);
//! a write that fails means stdout is gone ([`Fault::Failed`]). Either
//! ends the server (exit 1). stderr holds at most [`DIAGNOSTICS_MAX`]
//! lines; past that a line is dropped and counted, and the count is
//! written before the next line that fits; a stderr that fails is ignored.
//!
//! A call's line is dropped unwritten if the call is cancelled before
//! the OS accepts any of its bytes, also while the writer waits for stdout
//! to take the first. The process's own stdout ([`Stdout::Os`]) is written
//! from a thread of its own with no buffer in between: for a call's line
//! the writer waits until stdout reports room (`poll`), checks the call,
//! and only then makes the `write` that hands the OS its first byte. Once
//! the OS accepted part of a line, the line is finished whatever happens
//! to the call: a partial line would break the framing of every later one.

use std::{
    fs::File,
    io::{self, Write as _},
    os::fd::OwnedFd,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use rustix::event::{PollFd, PollFlags};
use serde_json::Value;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
};

#[cfg(test)]
use super::daemon::cancellation;

/// Lines stdout may hold before the server ends.
pub(super) const LINES_MAX: usize = 1024;

/// Bytes stdout may hold before the server ends: nine maximal answers
/// (each a 1 MiB C1 reply, carried twice and escaped) fit.
pub(super) const BYTES_MAX: usize = 16 * 1024 * 1024;

/// stderr lines held; later ones are dropped and counted.
pub(super) const DIAGNOSTICS_MAX: usize = 64;

/// Where stdout's lines go.
pub(super) enum Stdout {
    /// The process's stdout: its descriptor, written directly, so that
    /// what a `write` accepted is what the OS accepted.
    Os(OwnedFd),
    /// A test's in-memory stdout, written by a task with the same
    /// policies; what it accepted stands for what the OS accepted.
    #[cfg(test)]
    Writer(Box<dyn AsyncWrite + Unpin + Send>),
}

/// Why stdout ends the server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Fault {
    /// A line past stdout's bounds: the client does not read.
    Unread,
    /// A write to stdout failed.
    Failed,
}

/// One stdout line, and the call it answers or reports on.
struct Line {
    bytes: Vec<u8>,
    cancelled: Option<watch::Receiver<bool>>,
}

struct Shared {
    /// Never full: [`Shared::lines_held`] bounds it first.
    lines: mpsc::Sender<Line>,
    /// Lines and bytes reserved: queued, or being written.
    lines_held: AtomicUsize,
    bytes_held: AtomicUsize,
    fault: watch::Sender<Option<Fault>>,
    /// Holds [`DIAGNOSTICS_MAX`] lines.
    diagnostics: mpsc::Sender<Vec<u8>>,
    dropped: AtomicU64,
    /// How often the [`Stdout::Os`] writer waited for room: a test's
    /// milestone.
    waits: AtomicUsize,
}

impl Shared {
    fn release(&self, length: usize) {
        self.lines_held.fetch_sub(1, Ordering::AcqRel);
        self.bytes_held.fetch_sub(length, Ordering::AcqRel);
    }

    fn fail(&self, fault: Fault) {
        self.fault.send_if_modified(|current| {
            let first = current.is_none();
            if first {
                *current = Some(fault);
            }
            first
        });
    }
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
            lines_held: AtomicUsize::new(0),
            bytes_held: AtomicUsize::new(0),
            fault: watch::Sender::new(None),
            diagnostics,
            dropped: AtomicU64::new(0),
            waits: AtomicUsize::new(0),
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

    /// Queues a line of a call; dropped unwritten if the call is cancelled
    /// before stdout accepts any of it.
    pub(super) fn send_for(&self, line: &Value, cancelled: &watch::Receiver<bool>) {
        self.queue(line, Some(cancelled.clone()));
    }

    fn queue(&self, line: &Value, cancelled: Option<watch::Receiver<bool>>) {
        let shared = &self.0;
        if shared.fault.borrow().is_some() {
            return;
        }
        let Ok(mut bytes) = serde_json::to_vec(line) else {
            return;
        };
        bytes.push(b'\n');
        let length = bytes.len();
        let lines = shared.lines_held.fetch_add(1, Ordering::AcqRel) + 1;
        let held = shared.bytes_held.fetch_add(length, Ordering::AcqRel) + length;
        if lines > LINES_MAX || held > BYTES_MAX {
            shared.release(length);
            shared.fail(Fault::Unread);
            return;
        }
        if shared.lines.try_send(Line { bytes, cancelled }).is_err() {
            // Closed: the writer ended, and reported why.
            shared.release(length);
        }
    }

    /// Queues one stderr line; dropped and counted when stderr is behind.
    pub(super) fn diagnostic(&self, text: &str) {
        let mut line = format!("via mcp: {text}").into_bytes();
        line.push(b'\n');
        if self.0.diagnostics.try_send(line).is_err() {
            self.0.dropped.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Resolves once stdout ends the server (see the module's policies).
    pub(super) async fn faulted(&self) -> Fault {
        let mut fault = self.0.fault.subscribe();
        // The sender lives in `self`, so the wait cannot fail.
        match fault.wait_for(Option::is_some).await {
            Ok(fault) => (*fault).unwrap_or(Fault::Failed),
            Err(_) => Fault::Failed,
        }
    }

    /// The fault so far, and the lines and bytes reserved.
    #[cfg(test)]
    pub(super) fn state(&self) -> (Option<Fault>, usize, usize) {
        (
            *self.0.fault.borrow(),
            self.0.lines_held.load(Ordering::Acquire),
            self.0.bytes_held.load(Ordering::Acquire),
        )
    }

    /// How often the [`Stdout::Os`] writer waited for stdout to have room.
    #[cfg(test)]
    pub(super) fn waits(&self) -> usize {
        self.0.waits.load(Ordering::Acquire)
    }
}

impl Writers {
    /// Starts both writers on `tasks`; each ends when its output fails, or
    /// once its queue is written after every [`Out`] is gone. The
    /// [`Stdout::Os`] writer is a thread, which `tasks` holds a task of: a
    /// write the OS holds cannot be cancelled, and process exit ends it.
    pub(super) fn spawn<E>(self, out: &Out, stdout: Stdout, stderr: E, tasks: &mut JoinSet<()>)
    where
        E: AsyncWrite + Unpin + Send + 'static,
    {
        match stdout {
            Stdout::Os(stdout) => {
                let (done, ended) = oneshot::channel::<()>();
                let shared = Arc::downgrade(&out.0);
                let lines = self.lines;
                let spawned = std::thread::Builder::new()
                    .name("via-mcp-stdout".to_owned())
                    .spawn(move || {
                        write_lines_os(&File::from(stdout), lines, &shared);
                        drop(done);
                    });
                if spawned.is_err() {
                    out.0.fail(Fault::Failed);
                }
                tasks.spawn(async move { drop(ended.await) });
            }
            #[cfg(test)]
            Stdout::Writer(stdout) => {
                tasks.spawn(write_lines(stdout, self.lines, Arc::clone(&out.0)));
            }
        }
        tasks.spawn(write_diagnostics(
            stderr,
            self.diagnostics,
            Arc::clone(&out.0),
        ));
    }
}

#[cfg(test)]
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
        let written = write_line(&mut stdout, &line).await;
        if let Some(shared) = sender.upgrade() {
            shared.release(line.bytes.len());
            if written.is_err() {
                shared.fail(Fault::Failed);
            }
        }
        if written.is_err() {
            return;
        }
    }
}

/// Writes `line` unless its call is cancelled before stdout accepts any
/// of it; once part of it is accepted, the rest follows.
#[cfg(test)]
async fn write_line<W: AsyncWrite + Unpin>(stdout: &mut W, line: &Line) -> std::io::Result<()> {
    let bytes = &line.bytes;
    let first = match &line.cancelled {
        Some(cancelled) => {
            let mut cancelled = cancelled.clone();
            if *cancelled.borrow() {
                return Ok(());
            }
            tokio::select! {
                biased;
                () = cancellation(&mut cancelled) => return Ok(()),
                first = stdout.write(bytes) => first?,
            }
        }
        None => stdout.write(bytes).await?,
    };
    if first == 0 {
        return Err(std::io::ErrorKind::WriteZero.into());
    }
    stdout.write_all(&bytes[first..]).await?;
    stdout.flush().await
}

/// [`write_lines`] on the process's stdout, from a thread.
fn write_lines_os(stdout: &File, mut lines: mpsc::Receiver<Line>, sender: &Weak<Shared>) {
    while let Some(line) = lines.blocking_recv() {
        let written = write_line_os(stdout, &line, sender);
        if let Some(shared) = sender.upgrade() {
            shared.release(line.bytes.len());
            if written.is_err() {
                shared.fail(Fault::Failed);
            }
        }
        if written.is_err() {
            return;
        }
    }
}

/// Whether `line`'s call was cancelled.
fn dropped(line: &Line) -> bool {
    line.cancelled
        .as_ref()
        .is_some_and(|cancelled| *cancelled.borrow())
}

/// Writes `line` to the descriptor itself. A call's line first waits for
/// stdout to report room, then is dropped if its call was cancelled; the
/// next `write` is what hands the OS its first byte. Once the OS accepted
/// part of it, the rest follows. A nonblocking stdout that is full waits
/// for room the same way.
fn write_line_os(stdout: &File, line: &Line, shared: &Weak<Shared>) -> io::Result<()> {
    let bytes = &line.bytes;
    let mut written = 0;
    let mut wait = line.cancelled.is_some();
    while written < bytes.len() {
        if written == 0 && dropped(line) {
            return Ok(());
        }
        if wait {
            if let Some(shared) = shared.upgrade() {
                shared.waits.fetch_add(1, Ordering::AcqRel);
            }
            room(stdout)?;
            wait = false;
            continue;
        }
        let mut stdout = stdout;
        match stdout.write(&bytes[written..]) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => wait = true,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Blocks until stdout can take a byte, or has failed or hung up: the
/// `write` that follows then reports it.
fn room(stdout: &File) -> io::Result<()> {
    let mut fds = [PollFd::new(stdout, PollFlags::OUT)];
    loop {
        match rustix::event::poll(&mut fds, None) {
            Ok(_) => return Ok(()),
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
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
