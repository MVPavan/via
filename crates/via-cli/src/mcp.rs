//! `via mcp`: VIA's MCP server on stdio, standalone mode (spec
//! `docs/specs/mcp.md`, part A). One process serves one MCP client and is
//! a C1 client of the user's daemon, one request at a time. It holds no
//! durable state; everything it reports is read from the daemon at call
//! time.
//!
//! This module owns the stdio session: framing, the protocol handshake,
//! admission with each call's deadline, the bounded queue, cancellation
//! and shutdown. [`exec`] runs one call; [`daemon`] is the C1 transport.

mod daemon;
mod exec;
mod frame;
mod guard;
mod protocol;
mod tools;

#[cfg(test)]
mod tests;

use std::{collections::VecDeque, io, path::PathBuf, pin::Pin, sync::Arc, time::Duration};

use clap::Args;
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, watch},
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use daemon::C1;
use exec::{Authority, Call, Context, Out, Responder, tool_error};
use frame::Frame;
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

/// How long the last queued lines may take to reach stdout at exit.
const FINAL_FLUSH: Duration = Duration::from_secs(1);

/// Lines queued for the writer; full: the sender waits for stdout.
const OUT_LINES: usize = 64;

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
    Ok(serve(
        Arc::new(context),
        tokio::io::stdin(),
        tokio::io::stdout(),
        frame::Limits::get(),
    )
    .await)
}

/// Serves one MCP session over `input` and `output`; the exit code.
async fn serve<D, R, W>(context: Arc<Context<D>>, input: R, output: W, limits: frame::Limits) -> i32
where
    D: C1,
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut tasks = JoinSet::new();
    // Full: the reader waits before reading the next line.
    let (frames_tx, mut frames) = mpsc::channel(1);
    tasks.spawn(read_frames(input, limits, frames_tx));
    let (out_tx, out_rx) = mpsc::channel(OUT_LINES);
    let mut writer = JoinSet::new();
    writer.spawn(write_lines(output, out_rx));
    let mut server = Server {
        context,
        out: Out(out_tx),
        initialized: false,
        queue: VecDeque::new(),
        queued_bytes: 0,
        running: None,
    };
    let code = server.serve(&mut frames).await;
    // Shutdown (§5.3): a running call and its daemon connection are
    // dropped at once; lines already queued get a bounded flush.
    drop(server);
    // Safe to ignore: a stdout that does not drain in time loses them.
    let _ = timeout(FINAL_FLUSH, writer.join_next()).await;
    writer.abort_all();
    // The reader may be blocked on stdin; process exit ends it.
    tasks.abort_all();
    code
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

/// Writes each line and flushes it; ends when stdout fails or every
/// sender is gone.
async fn write_lines<W: AsyncWrite + Unpin>(mut output: W, mut lines: mpsc::Receiver<Value>) {
    while let Some(line) = lines.recv().await {
        let Ok(mut bytes) = serde_json::to_vec(&line) else {
            continue;
        };
        bytes.push(b'\n');
        if output.write_all(&bytes).await.is_err() || output.flush().await.is_err() {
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

async fn refuse_envelope(out: &Out, id: &Value, message: &str) {
    out.send(protocol::error(id, protocol::INVALID_PARAMS, message))
        .await;
}

/// Answers a call that never started: `server_busy` or `expired`.
async fn refuse(out: &Out, id: &Value, call: &Call, kind: &str, message: &str) {
    // Safe to ignore: stderr is diagnostics only.
    let _ = io::Write::write_all(
        &mut io::stderr().lock(),
        format!("via mcp: {}: -: {kind}\n", call.tool.name()).as_bytes(),
    );
    let error = tool_error(kind, message, json!({}));
    out.send(protocol::success(id, &error)).await;
}

async fn expired(out: &Out, queued: &Queued) {
    refuse(
        out,
        &queued.id,
        &queued.call,
        "expired",
        "the call's deadline passed before it started; nothing was sent",
    )
    .await;
}

impl<D: C1> Server<D> {
    async fn serve(&mut self, frames: &mut mpsc::Receiver<io::Result<Frame>>) -> i32 {
        loop {
            let expiry = self.queue.iter().map(|queued| queued.call.deadline).min();
            tokio::select! {
                biased;
                frame = frames.recv() => match frame {
                    None | Some(Ok(Frame::Eof)) => return 0,
                    Some(Err(_)) => return 1,
                    Some(Ok(Frame::Stalled)) => {
                        let line = protocol::error(&Value::Null, protocol::INVALID_REQUEST,
                            "line not complete in time");
                        self.out.send(line).await;
                        return 1;
                    }
                    Some(Ok(Frame::TooLong)) => {
                        let line = protocol::error(&Value::Null, protocol::INVALID_REQUEST,
                            "line too long");
                        self.out.send(line).await;
                    }
                    Some(Ok(Frame::Line(line))) => self.message(&line).await,
                },
                () = finished(&mut self.running) => {
                    self.running = None;
                    self.start_next().await;
                }
                () = until(expiry) => self.expire().await,
            }
        }
    }

    async fn message(&mut self, line: &[u8]) {
        if line.iter().all(u8::is_ascii_whitespace) {
            return;
        }
        match protocol::classify(line) {
            Message::Unparsable => {
                let line = protocol::error(&Value::Null, protocol::PARSE_ERROR, "parse error");
                self.out.send(line).await;
            }
            Message::Invalid { id } => {
                let line = protocol::error(&id, protocol::INVALID_REQUEST, "invalid request");
                self.out.send(line).await;
            }
            // Never a reply to a notification or a response (§2.1).
            Message::Response => {}
            Message::Notification { method, params } => {
                if method == "notifications/cancelled" {
                    self.cancel(params.as_ref());
                }
            }
            Message::Request { id, method, params } => {
                self.request(id, &method, params, line.len()).await;
            }
        }
    }

    async fn request(&mut self, id: Value, method: &str, params: Option<Value>, bytes: usize) {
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
            "ping" => protocol::success(&id, &json!({})),
            "tools/list" => protocol::success(&id, &tools::list()),
            "tools/call" => return self.call(id, params, bytes).await,
            _ => protocol::error(&id, protocol::METHOD_NOT_FOUND, "method not found"),
        };
        self.out.send(reply).await;
    }

    /// Admits a `tools/call` (§2.2): D is fixed now; the call starts at
    /// once when none runs, else waits in the bounded queue.
    async fn call(&mut self, id: Value, params: Option<Value>, bytes: usize) {
        let admitted = Instant::now();
        let Some(Value::Object(envelope)) = params else {
            return refuse_envelope(&self.out, &id, "tools/call needs params").await;
        };
        let Some(Value::String(name)) = envelope.get("name") else {
            return refuse_envelope(&self.out, &id, "tools/call needs a name").await;
        };
        let empty = Map::new();
        let arguments = match envelope.get("arguments") {
            None => &empty,
            Some(Value::Object(arguments)) => arguments,
            Some(_) => {
                return refuse_envelope(&self.out, &id, "arguments must be an object").await;
            }
        };
        let tool = match tools::parse(name, arguments) {
            None => return refuse_envelope(&self.out, &id, "unknown tool").await,
            Some(Err(invalid)) => {
                let error = tool_error(
                    "invalid_params",
                    &invalid.message,
                    json!({"field": invalid.field}),
                );
                self.out.send(protocol::success(&id, &error)).await;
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
            refuse(
                &self.out,
                &id,
                &call,
                "server_busy",
                "the server's call queue is full",
            )
            .await;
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
    async fn start_next(&mut self) {
        while let Some(queued) = self.queue.pop_front() {
            self.queued_bytes -= queued.bytes;
            if Instant::now() >= queued.call.deadline {
                expired(&self.out, &queued).await;
                continue;
            }
            self.start(queued.id, queued.call);
            return;
        }
    }

    /// Answers every queued call whose D passed `expired` (§2.2).
    async fn expire(&mut self) {
        let now = Instant::now();
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(queued) = self.queue.pop_front() {
            if now >= queued.call.deadline {
                self.queued_bytes -= queued.bytes;
                expired(&self.out, &queued).await;
            } else {
                kept.push_back(queued);
            }
        }
        self.queue = kept;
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
        }
    }
}
