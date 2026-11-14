//! `via mcp`: VIA's MCP server on stdio, standalone mode (spec
//! `docs/specs/mcp.md`, part A). One process serves one MCP client and is
//! a C1 client of the user's daemon, one request at a time. It holds no
//! durable state; everything it reports is read from the daemon at call
//! time.
//!
//! This module owns the stdio session: framing, the protocol handshake,
//! admission with each call's deadline, the bounded queue, cancellation
//! and shutdown. [`exec`] runs one call; [`daemon`] is the C1 transport.

mod child;
mod daemon;
mod exec;
mod frame;
mod guard;
mod output;
mod protocol;
mod tools;

#[cfg(test)]
mod tests;

use std::{
    collections::VecDeque, io, os::fd::AsFd as _, path::PathBuf, pin::Pin, sync::Arc,
    time::Duration,
};

use clap::Args;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, BufReader},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use daemon::C1;
use exec::{Authority, Call, Context, Responder, tool_error};
use frame::Frame;
use output::{Fault, Out, Stdout};
use protocol::Message;
use tools::Target;

/// `via mcp` arguments.
#[derive(Args)]
pub(crate) struct McpArgs {
    /// The root (r_...) or tree session (s_...) this server acts for
    #[arg(long, value_name = "ID")]
    node: String,
    /// Read the node's or an ancestor's handle from a file (else `VIA_HANDLE`)
    #[arg(long, value_name = "FILE")]
    handle_file: Option<PathBuf>,
}

/// Calls waiting behind the running one (§2.2).
const QUEUE_CALLS: usize = 8;

/// Request bytes those calls may hold in total (§2.2), counted by their
/// request lines.
const QUEUE_BYTES: usize = 4 * 1024 * 1024;

/// How long the lines queued before a framing failure, its `-32600`
/// last, may take to reach stdout (§2.1). EOF writes nothing more (§5.3).
const FINAL_FLUSH: Duration = Duration::from_secs(1);

/// Frames handled in a row before the running call is polled again: ready
/// input comes first, so that a cancellation already received applies
/// before a reply that arrived with it, but a flood never starves the
/// running call. The queue's expiry runs before every frame (§2.2).
const BURST: usize = 16;

/// `via mcp --node ID [--handle-file F]`: serves until stdin ends (exit
/// 0) or a line cannot be resynchronized (exit 1).
pub(crate) async fn run(args: McpArgs) -> anyhow::Result<i32> {
    let node = tools::parse_target(&args.node)
        .filter(|node| !matches!(node, Target::Turn(..)))
        .ok_or_else(|| {
            crate::client::RequestError::invalid_params(
                "--node",
                "--node must be a root id (r_...) or a session id (s_...)",
            )
        })?;
    // Read once, then kept in memory (§6.1); never from stdin, the transport.
    let authority =
        match crate::client::read_handle(args.handle_file.as_deref(), false, None, false) {
            Ok(handle) => Authority::Handle(handle),
            Err(_) if args.handle_file.is_none() && std::env::var_os("VIA_HANDLE").is_none() => {
                Authority::Unusable("no_handle")
            }
            Err(_) => Authority::Unusable("handle_unreadable"),
        };
    let socket = daemon::Socket {
        paths: crate::client::paths()?,
        guard: guard::Guard::live(),
    };
    let context = Context::new(socket, node, authority, guard::marked());
    // The descriptor itself, not tokio's buffered stdout, which takes a
    // line before the writer could check its call (§5.3, `output`).
    let stdout = io::stdout().as_fd().try_clone_to_owned()?;
    Ok(serve(
        Arc::new(context),
        tokio::io::stdin(),
        Stdout::Os(stdout),
        tokio::io::stderr(),
        frame::Limits::get(),
    )
    .await)
}

/// How a session ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum End {
    /// stdin ended: exit 0 at once, nothing more written (§5.3).
    Eof,
    /// A line could not be resynchronized: its `-32600` gets a bounded
    /// flush, then exit 1 (§2.1).
    Framing,
    /// stdin failed, or stdout ended the server (`output`): exit 1 at once.
    Failed,
}

/// Serves one MCP session over `input`, `output` and `diagnostics`; the
/// exit code.
async fn serve<D, R, E>(
    context: Arc<Context<D>>,
    input: R,
    output: Stdout,
    diagnostics: E,
    limits: frame::Limits,
) -> i32
where
    D: C1,
    R: AsyncRead + Unpin + Send + 'static,
    E: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = JoinSet::new();
    // Full: the reader waits before reading the next line.
    let (frames_tx, frames) = mpsc::channel(1);
    reader.spawn(read_frames(input, limits, frames_tx));
    let (out, writers) = Out::new();
    let mut writing = JoinSet::new();
    writers.spawn(&out, output, diagnostics, &mut writing);
    // Shutdown (§5.3): `session` drops a running call and its daemon
    // connection, and every `Out` with them.
    let end = session(context, frames, out).await;
    // The reader may be blocked on stdin; process exit ends it.
    reader.abort_all();
    if end == End::Framing {
        // Safe to ignore: a stdout that does not drain in time loses them.
        let _ = timeout(FINAL_FLUSH, async {
            while writing.join_next().await.is_some() {}
        })
        .await;
    }
    writing.abort_all();
    match end {
        End::Eof => 0,
        End::Framing | End::Failed => 1,
    }
}

/// Serves `frames` until the session ends.
async fn session<D: C1>(
    context: Arc<Context<D>>,
    mut frames: mpsc::Receiver<io::Result<Frame>>,
    out: Out,
) -> End {
    let mut server = Server {
        context,
        out,
        initialized: false,
        queue: VecDeque::new(),
        queued_bytes: 0,
        running: None,
        finished: Vec::new(),
    };
    server.serve(&mut frames).await
}

/// Reads frames until EOF, a stalled line or a read error.
async fn read_frames<R: AsyncRead + Unpin>(
    input: R,
    limits: frame::Limits,
    frames: mpsc::Sender<io::Result<Frame>>,
) {
    let mut input = BufReader::new(input);
    loop {
        let frame = frame::read(&mut input, limits).await;
        let more = matches!(frame, Ok(Frame::Line(_) | Frame::TooLong));
        if frames.send(frame).await.is_err() || !more {
            return;
        }
    }
}

/// A call waiting for the running one.
struct Queued {
    id: Value,
    call: Call,
    bytes: usize,
}

/// The call whose requests are in flight, until its last one ended.
struct Running {
    id: Value,
    cancel: watch::Sender<bool>,
    task: Pin<Box<dyn Future<Output = ()> + Send>>,
}

struct Server<D> {
    context: Arc<Context<D>>,
    out: Out,
    initialized: bool,
    queue: VecDeque<Queued>,
    queued_bytes: usize,
    running: Option<Running>,
    /// Ended calls whose lines stdout still holds: a cancellation for one
    /// still stops them (`output`). Pruned once no line holds the flag.
    finished: Vec<(Value, watch::Sender<bool>)>,
}

/// Resolves when the running call ends; never while none runs.
async fn finished(running: &mut Option<Running>) {
    match running {
        Some(running) => (&mut running.task).await,
        None => std::future::pending().await,
    }
}

/// Sleeps until `at`; never without one.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

impl<D: C1> Server<D> {
    /// Each pass expires the queue, then takes, in this order: stdout's
    /// fault; a frame, unless [`BURST`] were taken in a row; the running
    /// call's end; the next queued deadline; and after a burst, a pass that
    /// only polled the running call.
    async fn serve(&mut self, frames: &mut mpsc::Receiver<io::Result<Frame>>) -> End {
        let mut taken = 0;
        loop {
            self.expire();
            let expiry = self.queue.iter().map(|queued| queued.call.deadline).min();
            tokio::select! {
                biased;
                fault = self.out.faulted() => {
                    self.out.diagnostic(match fault {
                        Fault::Unread => "stdout is not read; ending",
                        Fault::Failed => "stdout failed; ending",
                    });
                    return End::Failed;
                }
                frame = frames.recv(), if taken < BURST => {
                    taken += 1;
                    let Some(frame) = frame else { return End::Eof };
                    if let Some(end) = self.frame(frame) {
                        return end;
                    }
                }
                () = finished(&mut self.running) => {
                    taken = 0;
                    if let Some(running) = self.running.take() {
                        self.finished.push((running.id, running.cancel));
                    }
                    self.start_next();
                }
                () = until(expiry) => {
                    taken = 0;
                    self.expire();
                }
                () = std::future::ready(()), if taken >= BURST => taken = 0,
            }
        }
    }

    fn frame(&mut self, frame: io::Result<Frame>) -> Option<End> {
        match frame {
            Ok(Frame::Eof) => Some(End::Eof),
            Err(_) => Some(End::Failed),
            Ok(Frame::Stalled) => {
                let line = protocol::error(
                    &Value::Null,
                    protocol::INVALID_REQUEST,
                    "line not complete in time",
                );
                self.out.send(&line);
                Some(End::Framing)
            }
            Ok(Frame::TooLong) => {
                let line =
                    protocol::error(&Value::Null, protocol::INVALID_REQUEST, "line too long");
                self.out.send(&line);
                None
            }
            Ok(Frame::Line(line)) => {
                self.message(&line);
                None
            }
        }
    }

    fn message(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        match protocol::classify(line) {
            Message::Unparsable => {
                let line = protocol::error(&Value::Null, protocol::PARSE_ERROR, "parse error");
                self.out.send(&line);
            }
            Message::Invalid { id } => {
                let line = protocol::error(&id, protocol::INVALID_REQUEST, "invalid request");
                self.out.send(&line);
            }
            // Never a reply to a notification or a response (§2.1).
            Message::Response => {}
            Message::Notification { method, params } => {
                if method == "notifications/cancelled" {
                    self.cancel(params.as_ref());
                }
            }
            Message::Request { id, method, params } => {
                self.request(id, &method, params, line.len());
            }
        }
    }

    fn request(&mut self, id: Value, method: &str, params: Option<Value>, bytes: usize) {
        let reply = match method {
            "initialize" if !self.initialized => match protocol::initialize(params.as_ref()) {
                Ok(result) => {
                    self.initialized = true;
                    protocol::success(&id, &result)
                }
                Err(message) => protocol::error(&id, protocol::INVALID_PARAMS, message),
            },
            "initialize" => protocol::error(&id, protocol::INVALID_REQUEST, "already initialized"),
            // The 2026-07-28 probe: dual-era clients fall back to `initialize`.
            "server/discover" => {
                protocol::error(&id, protocol::METHOD_NOT_FOUND, "method not found")
            }
            _ if !self.initialized => {
                protocol::error(&id, protocol::INVALID_REQUEST, "initialize first")
            }
            "ping" | "tools/list" if !protocol::params_shaped(params.as_ref()) => {
                protocol::error(&id, protocol::INVALID_PARAMS, "params must be an object")
            }
            "ping" => protocol::success(&id, &json!({})),
            "tools/list" => protocol::success(&id, &tools::list()),
            "tools/call" => return self.call(id, params, bytes),
            _ => protocol::error(&id, protocol::METHOD_NOT_FOUND, "method not found"),
        };
        self.out.send(&reply);
    }

    /// Queues the one answer to `tools/call` `id` from the server itself,
    /// a refusal: a cancellation of `id` still drops it while stdout holds
    /// it (§5.3), as it would a running call's answer.
    fn answer(&mut self, id: &Value, line: &Value) {
        let (cancel, cancelled) = watch::channel(false);
        self.out.send_for(line, &cancelled);
        self.prune();
        self.finished.push((id.clone(), cancel));
    }

    fn refuse_envelope(&mut self, id: &Value, message: &str) {
        self.answer(id, &protocol::error(id, protocol::INVALID_PARAMS, message));
    }

    /// Answers a call that never started: `server_busy` or `expired`.
    fn refuse(&mut self, id: &Value, call: &Call, kind: &str, message: &str) {
        self.out
            .diagnostic(&format!("{}: -: {kind}", call.tool.name()));
        let error = tool_error(kind, message, json!({}));
        self.answer(id, &protocol::success(id, &error));
    }

    fn expired(&mut self, queued: &Queued) {
        self.refuse(
            &queued.id,
            &queued.call,
            "expired",
            "the call's deadline passed before it started; nothing was sent",
        );
    }

    /// Admits a `tools/call` (§2.2): D is fixed now; the call starts at
    /// once when none runs, else waits in the bounded queue.
    fn call(&mut self, id: Value, params: Option<Value>, bytes: usize) {
        let admitted = Instant::now();
        let Some(Value::Object(envelope)) = params else {
            return self.refuse_envelope(&id, "tools/call needs params");
        };
        let Some(Value::String(name)) = envelope.get("name") else {
            return self.refuse_envelope(&id, "tools/call needs a name");
        };
        let empty = Map::new();
        let arguments = match envelope.get("arguments") {
            None => &empty,
            Some(Value::Object(arguments)) => arguments,
            Some(_) => return self.refuse_envelope(&id, "arguments must be an object"),
        };
        let tool = match tools::parse(name, arguments) {
            None => return self.refuse_envelope(&id, "unknown tool"),
            Some(Err(invalid)) => {
                let error = tool_error(
                    "invalid_params",
                    &invalid.message,
                    json!({"field": invalid.field}),
                );
                self.answer(&id, &protocol::success(&id, &error));
                return;
            }
            Some(Ok(tool)) => tool,
        };
        let progress = envelope
            .get("_meta")
            .and_then(|meta| meta.get("progressToken"))
            .filter(|token| matches!(token, Value::String(_) | Value::Number(_)))
            .cloned();
        let deadline = admitted.checked_add(tool.bound()).unwrap_or(admitted);
        let call = Call {
            tool,
            admitted,
            deadline,
            progress,
        };
        if self.running.is_none() {
            self.start(id, call);
        } else if self.queue.len() >= QUEUE_CALLS || self.queued_bytes + bytes > QUEUE_BYTES {
            self.refuse(&id, &call, "server_busy", "the server's call queue is full");
        } else {
            self.queued_bytes += bytes;
            self.queue.push_back(Queued { id, call, bytes });
        }
    }

    fn start(&mut self, id: Value, call: Call) {
        let (cancel, cancelled) = watch::channel(false);
        let reply = Responder {
            id: id.clone(),
            out: self.out.clone(),
            cancelled,
            answered: false,
            last_progress: 0,
        };
        let task = Box::pin(exec::run(Arc::clone(&self.context), call, reply));
        self.running = Some(Running { id, cancel, task });
    }

    /// Starts the next queued call whose D has not passed.
    fn start_next(&mut self) {
        self.prune();
        while let Some(queued) = self.queue.pop_front() {
            self.queued_bytes -= queued.bytes;
            if Instant::now() >= queued.call.deadline {
                self.expired(&queued);
                continue;
            }
            self.start(queued.id, queued.call);
            return;
        }
    }

    /// Answers every queued call whose D passed `expired` (§2.2).
    fn expire(&mut self) {
        let now = Instant::now();
        if !self.queue.iter().any(|queued| now >= queued.call.deadline) {
            return;
        }
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(queued) = self.queue.pop_front() {
            if now >= queued.call.deadline {
                self.queued_bytes -= queued.bytes;
                self.expired(&queued);
            } else {
                kept.push_back(queued);
            }
        }
        self.queue = kept;
    }

    /// Forgets ended calls whose lines stdout no longer holds; what is
    /// left is bounded by stdout's own bound.
    fn prune(&mut self) {
        self.finished
            .retain(|(_, cancel)| cancel.receiver_count() > 0);
    }

    /// `notifications/cancelled` (§5.3): a queued call is dropped; the
    /// running call answers nothing more and ends its request as
    /// [`exec::run`] says. Unmatched or malformed: ignored.
    fn cancel(&mut self, params: Option<&Value>) {
        let Some(id) = protocol::cancelled_request(params) else {
            return;
        };
        if let Some(at) = self.queue.iter().position(|queued| queued.id == *id) {
            if let Some(queued) = self.queue.remove(at) {
                self.queued_bytes -= queued.bytes;
            }
            return;
        }
        if let Some(running) = &self.running
            && running.id == *id
        {
            running.cancel.send_replace(true);
            return;
        }
        // An ended call whose answer stdout has not taken yet.
        self.prune();
        if let Some((_, cancel)) = self.finished.iter().find(|(ended, _)| ended == id) {
            cancel.send_replace(true);
        }
    }
}
