//! In-process tests of `via mcp` (roadmap `docs/workstreams/mcp/roadmap.md`
//! §M1): a scripted MCP client over in-memory stdio, a scripted daemon
//! behind the C1 seam, and paused time, so every deadline is exact and no
//! ordering rests on a sleep. The daemon end receives each C1 request and
//! the test decides when and how it is answered; a request whose future
//! the server dropped (its connection closed) shows as a closed answer.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout},
};

use super::{
    End,
    daemon::{Attempt, C1, Failure, Gate, Opened, Reply, until_hello},
    exec::{Authority, Context},
    frame::{self, Frame},
    guard,
    output::{Fault, Out, Stdout},
    serve, session,
    tools::parse_target,
};

const ROOT: &str = "r_9c2kq7m1zt4a";
const A: &str = "s_aaaaaaaaaaaa";
const B: &str = "s_bbbbbbbbbbbb";
const HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";

/// A safety bound on every await of the test: a defect fails, never hangs.
const SAFETY: Duration = Duration::from_hours(4);

/// How the scripted daemon answers one request.
enum Answer {
    Now(Result<Reply, Failure>),
    /// The request's own future completes at this instant.
    At(Instant, Result<Reply, Failure>),
}

/// One C1 request as the daemon received it.
struct Request {
    method: &'static str,
    params: Value,
    at: Instant,
    answer: oneshot::Sender<Answer>,
}

impl Request {
    fn ok(self, result: Value) {
        let _ = self.answer.send(Answer::Now(Ok(Ok(result))));
    }

    fn ok_at(self, at: Instant, result: Value) {
        let _ = self.answer.send(Answer::At(at, Ok(Ok(result))));
    }

    fn refuse(self, kind: &str, data: Value) {
        let _ = self.answer.send(Answer::Now(Ok(Err(c1_error(kind, data)))));
    }

    fn refuse_at(self, at: Instant, kind: &str, data: Value) {
        let _ = self
            .answer
            .send(Answer::At(at, Ok(Err(c1_error(kind, data)))));
    }

    fn fail_at(self, at: Instant, failure: Failure) {
        let _ = self.answer.send(Answer::At(at, Err(failure)));
    }

    /// Whether the server dropped this request: its connection closed.
    fn closed(&self) -> bool {
        self.answer.is_closed()
    }
}

fn c1_error(kind: &str, data: Value) -> Value {
    let mut data = data;
    data["kind"] = json!(kind);
    json!({"code": -32000, "message": kind, "data": data})
}

/// The scripted daemon behind the C1 seam; counts open connections. With
/// `store_check`, each connection's first exchange is the Store check,
/// `daemon/status`, answered by the test like any other: a `store_path` of
/// [`OWN_STORE`] passes.
struct Fake {
    requests: mpsc::Sender<Request>,
    live: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    /// Every `open`.
    opens: Arc<AtomicUsize>,
    /// How many more `open`s find a version-mismatched daemon.
    mismatched: AtomicUsize,
    store_check: bool,
    /// When `gone` resolves; at once when unset.
    gone_at: std::sync::Mutex<Option<Instant>>,
}

const OWN_STORE: &str = "own";

/// One connection while it is open.
struct Live(Arc<AtomicUsize>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl C1 for Fake {
    type Connection = Live;

    fn open(&self, _by: Instant) -> impl Future<Output = Result<Opened<Live>, Failure>> + Send {
        self.opens.fetch_add(1, Ordering::SeqCst);
        let now = self.live.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        let live = Live(Arc::clone(&self.live));
        let mismatched = self
            .mismatched
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        std::future::ready(Ok(if mismatched {
            Opened::Mismatched(live, c1_error("version_mismatch", json!({})))
        } else {
            Opened::Ready(live)
        }))
    }

    fn gone(&self, _by: Instant) -> impl Future<Output = Result<(), Failure>> + Send {
        let at = *self.gone_at.lock().expect("gone_at");
        async move {
            if let Some(at) = at {
                sleep_until(at).await;
            }
            Ok(())
        }
    }

    fn exchange(
        &self,
        _connection: &mut Live,
        method: &'static str,
        params: Value,
    ) -> impl Future<Output = Result<Reply, Failure>> + Send {
        let requests = self.requests.clone();
        async move {
            let (answer, answered) = oneshot::channel();
            let request = Request {
                method,
                params,
                at: Instant::now(),
                answer,
            };
            if requests.send(request).await.is_err() {
                return std::future::pending().await;
            }
            match answered.await {
                Ok(Answer::Now(result)) => result,
                Ok(Answer::At(at, result)) => {
                    sleep_until(at).await;
                    result
                }
                Err(_) => std::future::pending().await,
            }
        }
    }

    fn checks_store(&self) -> bool {
        self.store_check
    }

    fn same_store(&self, status: &Value) -> bool {
        status["store_path"] == OWN_STORE
    }
}

/// One served MCP session: the client's ends of stdio and the daemon's.
struct Session {
    input: Option<DuplexStream>,
    output: BufReader<DuplexStream>,
    stderr: BufReader<DuplexStream>,
    daemon: mpsc::Receiver<Request>,
    server: JoinHandle<i32>,
    peak: Arc<AtomicUsize>,
    /// Every connection the server opened.
    opens: Arc<AtomicUsize>,
    started: Instant,
}

/// The scripted daemon's two ends and the context over it.
/// The scripted daemon's context, its request end, and its connection
/// counters: the peak open at once, and every `open`.
type Parts = (
    Arc<Context<Fake>>,
    mpsc::Receiver<Request>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
);

fn context(node: &str, authority: Authority, marked: bool, store_check: bool) -> Parts {
    context_with(node, authority, marked, store_check, 0)
}

/// [`context`] whose first `mismatched` opens find a version-mismatched
/// daemon on this Store.
fn context_with(
    node: &str,
    authority: Authority,
    marked: bool,
    store_check: bool,
    mismatched: usize,
) -> Parts {
    let (requests, daemon) = mpsc::channel(64);
    let peak = Arc::new(AtomicUsize::new(0));
    let opens = Arc::new(AtomicUsize::new(0));
    let fake = Fake {
        requests,
        live: Arc::new(AtomicUsize::new(0)),
        peak: Arc::clone(&peak),
        opens: Arc::clone(&opens),
        mismatched: AtomicUsize::new(mismatched),
        store_check,
        gone_at: std::sync::Mutex::new(None),
    };
    let node = parse_target(node).expect("node");
    (
        Arc::new(Context::new(fake, node, authority, marked)),
        daemon,
        peak,
        opens,
    )
}

fn start_with(node: &str, authority: Authority, marked: bool, limits: frame::Limits) -> Session {
    start_io(
        node,
        authority,
        marked,
        limits,
        64 * 1024 * 1024,
        1024 * 1024,
    )
}

/// A session whose stdout and stderr pipes hold `stdout` and `stderr`
/// bytes: one the test does not read holds the server's writes there.
fn start_io(
    node: &str,
    authority: Authority,
    marked: bool,
    limits: frame::Limits,
    stdout: usize,
    stderr: usize,
) -> Session {
    served(
        context(node, authority, marked, false),
        limits,
        stdout,
        stderr,
    )
}

/// A session whose scripted daemon's first `mismatched` opens find a
/// version-mismatched daemon on this Store.
fn start_mismatched(mismatched: usize) -> Session {
    let parts = context_with(
        ROOT,
        Authority::Handle(HANDLE.to_owned()),
        false,
        false,
        mismatched,
    );
    served(parts, limits(), 64 * 1024 * 1024, 1024 * 1024)
}

/// A session whose scripted daemon is Store-checked on each connection.
fn start_checked(node: &str) -> Session {
    let parts = context(node, Authority::Handle(HANDLE.to_owned()), false, true);
    served(parts, limits(), 64 * 1024 * 1024, 1024 * 1024)
}

fn served(
    (context, daemon, peak, opens): Parts,
    limits: frame::Limits,
    stdout: usize,
    stderr: usize,
) -> Session {
    let (input, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, output) = tokio::io::duplex(stdout);
    let (server_err, errors) = tokio::io::duplex(stderr);
    let server = tokio::spawn(serve(
        context,
        server_in,
        Stdout::Writer(Box::new(server_out)),
        server_err,
        limits,
    ));
    Session {
        input: Some(input),
        output: BufReader::new(output),
        stderr: BufReader::new(errors),
        daemon,
        server,
        peak,
        opens,
        started: Instant::now(),
    }
}

fn limits() -> frame::Limits {
    frame::Limits {
        complete_within: frame::COMPLETE_WITHIN,
        max_line: frame::MAX_LINE,
    }
}

/// A session served from frames the test queues directly, so that many
/// can be ready at once, as a fast client's are.
struct Injected {
    frames: mpsc::Sender<io::Result<Frame>>,
    output: BufReader<DuplexStream>,
    daemon: mpsc::Receiver<Request>,
    server: JoinHandle<End>,
    _writers: tokio::task::JoinSet<()>,
}

fn start_injected(node: &str) -> Injected {
    let (context, daemon, _, _) = context(node, Authority::Handle(HANDLE.to_owned()), false, false);
    let (frames, frames_rx) = mpsc::channel(100_000);
    let (out, writers) = Out::new();
    let (server_out, output) = tokio::io::duplex(64 * 1024 * 1024);
    let mut tasks = tokio::task::JoinSet::new();
    writers.spawn(
        &out,
        Stdout::Writer(Box::new(server_out)),
        tokio::io::sink(),
        &mut tasks,
    );
    let server = tokio::spawn(session(context, frames_rx, out));
    Injected {
        frames,
        output: BufReader::new(output),
        daemon,
        server,
        _writers: tasks,
    }
}

impl Injected {
    /// Queues one frame now, without yielding to the server.
    fn push(&self, message: &Value) {
        let line = serde_json::to_vec(message).expect("encode");
        self.frames
            .try_send(Ok(Frame::Line(line)))
            .expect("frame queued");
    }

    async fn line(&mut self) -> Value {
        let mut line = String::new();
        let read = timeout(SAFETY, self.output.read_line(&mut line))
            .await
            .expect("a line in time")
            .expect("read");
        assert!(read > 0, "stdout ended");
        serde_json::from_str(&line).expect("JSON line")
    }

    async fn request(&mut self) -> Request {
        timeout(SAFETY, self.daemon.recv())
            .await
            .expect("a daemon request in time")
            .expect("daemon channel open")
    }

    fn init(&self) {
        self.push(&json!({"jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}}));
        self.push(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    }

    /// Lines up to and including the one with `id`.
    async fn until(&mut self, id: u64) -> Vec<Value> {
        let mut lines = Vec::new();
        loop {
            let line = self.line().await;
            let done = line["id"] == id;
            lines.push(line);
            if done {
                return lines;
            }
        }
    }
}

fn start(node: &str) -> Session {
    start_with(node, Authority::Handle(HANDLE.to_owned()), false, limits())
}

impl Session {
    async fn write(&mut self, bytes: &[u8]) {
        let input = self.input.as_mut().expect("stdin open");
        timeout(SAFETY, input.write_all(bytes))
            .await
            .expect("write in time")
            .expect("write");
    }

    async fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_vec(message).expect("encode");
        line.push(b'\n');
        self.write(&line).await;
    }

    async fn line(&mut self) -> Value {
        let mut line = String::new();
        let read = timeout(SAFETY, self.output.read_line(&mut line))
            .await
            .expect("a line in time")
            .expect("read");
        assert!(read > 0, "stdout ended");
        serde_json::from_str(&line).expect("JSON line")
    }

    /// The next line that is not a progress notification.
    async fn reply(&mut self) -> Value {
        loop {
            let line = self.line().await;
            if line["method"] != "notifications/progress" {
                return line;
            }
        }
    }

    async fn request(&mut self) -> Request {
        timeout(SAFETY, self.daemon.recv())
            .await
            .expect("a daemon request in time")
            .expect("daemon channel open")
    }

    /// Whether a daemon request is waiting.
    fn requested(&mut self) -> bool {
        match self.daemon.try_recv() {
            Ok(request) => {
                panic!("unexpected {} {}", request.method, request.params)
            }
            Err(_) => false,
        }
    }

    async fn init(&mut self) {
        self.send(&json!({"jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}}))
            .await;
        let reply = self.line().await;
        assert_eq!(reply["id"], 0, "{reply}");
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await;
    }

    async fn call(&mut self, id: u64, name: &str, arguments: Value) {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}}))
            .await;
    }

    async fn call_with_token(&mut self, id: u64, name: &str, arguments: Value, token: &str) {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments,"_meta":{"progressToken":token}}}))
            .await;
    }

    async fn cancel(&mut self, id: u64) {
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id,"reason":"test"}}))
            .await;
    }

    /// Sends a `ping` and returns the next line: proof, by order, that
    /// nothing was written for the messages before it.
    async fn ping(&mut self, id: u64) -> Value {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
            .await;
        self.line().await
    }

    /// Answers the node's first `status` read (a root node).
    async fn node_facts(&mut self) {
        let request = self.request().await;
        assert_eq!(request.method, "status");
        assert_eq!(request.params, json!({"root": ROOT}));
        request.ok(root_status());
    }

    async fn exit(self) -> i32 {
        timeout(SAFETY, self.server)
            .await
            .expect("server ends in time")
            .expect("server task")
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }
}

fn root_status() -> Value {
    json!({"root_id":ROOT,"state":"open","label":null,
        "limits":{"max_children":32,"max_depth":2},"ceiling":null,"deadline_at":null,
        "children":{"open":2,"active":1},"mailbox":{"head":0,"acked_through":0}})
}

fn session_status(id: &str, parent: &str, depth: u64) -> Value {
    json!({"session_id":id,"root":ROOT,"parent":parent,"depth":depth,"state":"active",
        "turns":[{"n":1,"state":"running"}],"children":{"open":0,"active":0}})
}

fn structured(reply: &Value) -> &Value {
    &reply["result"]["structuredContent"]
}

fn error_kind(reply: &Value) -> &Value {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    &reply["result"]["structuredContent"]["error"]["kind"]
}

fn empty_page(items: &str, next_after: u64) -> Value {
    json!({items: [], "next_after": next_after, "more": false, "earliest_seq": 1})
}

// ---------------------------------------------------------------- framing

#[tokio::test(start_paused = true)]
async fn mcp_framing_an_overlong_line_with_newline_is_refused_and_serving_continues() {
    let mut session = start(ROOT);
    session.init().await;
    let mut long = vec![b'a'; frame::MAX_LINE + 10];
    long.push(b'\n');
    session.write(&long).await;
    let refused = session.line().await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    assert_eq!(refused["id"], Value::Null);
    let pong = session.ping(7).await;
    assert_eq!(pong["id"], 7, "{pong}");
    drop(session.input.take());
    assert_eq!(session.exit().await, 0);
}

#[tokio::test(start_paused = true)]
async fn mcp_framing_a_stalled_line_ends_the_server_ten_seconds_after_its_first_byte() {
    let mut session = start(ROOT);
    session.init().await;
    let first = Instant::now();
    session.write(br#"{"jsonrpc":"2.0","id":1,"#).await;
    let refused = session.line().await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    assert_eq!(first.elapsed(), frame::COMPLETE_WITHIN);
    assert_eq!(session.exit().await, 1);
}

#[tokio::test(start_paused = true)]
async fn mcp_framing_an_overlong_line_without_newline_ends_the_server_at_ten_seconds() {
    let mut session = start(ROOT);
    session.init().await;
    let first = Instant::now();
    session.write(&vec![b'a'; frame::MAX_LINE + 1]).await;
    let refused = session.line().await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    assert_eq!(first.elapsed(), frame::COMPLETE_WITHIN);
    assert_eq!(session.exit().await, 1);
}

/// Starts a `status` whose node read the daemon holds, and cancels it:
/// the server is draining that read.
async fn draining(session: &mut Session) -> Request {
    session.init().await;
    session.call(1, "status", json!({})).await;
    let held = session.request().await;
    session.cancel(1).await;
    let pong = session.ping(2).await;
    assert_eq!(pong["id"], 2, "{pong}");
    assert!(!held.closed(), "an unwatched read is drained, not closed");
    held
}

#[tokio::test(start_paused = true)]
async fn mcp_framing_a_stall_ends_the_server_also_during_a_drain() {
    let mut session = start(ROOT);
    let held = draining(&mut session).await;
    let first = Instant::now();
    session.write(b"{").await;
    let refused = session.line().await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    assert_eq!(first.elapsed(), frame::COMPLETE_WITHIN);
    assert_eq!(session.exit().await, 1);
    assert!(held.closed(), "shutdown closes the drained connection");
}

#[tokio::test(start_paused = true)]
async fn mcp_framing_an_overlong_line_without_newline_ends_the_server_also_during_a_drain() {
    let mut session = start(ROOT);
    let held = draining(&mut session).await;
    let first = Instant::now();
    session.write(&vec![b'a'; frame::MAX_LINE + 1]).await;
    let refused = session.line().await;
    assert_eq!(refused["error"]["code"], -32600, "{refused}");
    assert_eq!(refused["id"], Value::Null);
    assert_eq!(first.elapsed(), frame::COMPLETE_WITHIN);
    assert_eq!(session.exit().await, 1);
    assert!(held.closed(), "shutdown closes the drained connection");
}

#[tokio::test(start_paused = true)]
async fn mcp_framing_stdin_eof_exits_zero_at_once_also_during_a_drain() {
    let mut session = start(ROOT);
    let held = draining(&mut session).await;
    let at = Instant::now();
    drop(session.input.take());
    assert_eq!(session.exit().await, 0);
    assert_eq!(at.elapsed(), Duration::ZERO);
    assert!(held.closed());
}

// ------------------------------------------------- output and control

/// A tiny stdout the test stops reading after `initialize`.
fn held_stdout() -> Session {
    start_io(
        ROOT,
        Authority::Handle(HANDLE.to_owned()),
        false,
        limits(),
        1024,
        1024 * 1024,
    )
}

impl Session {
    /// 300 pings whose replies fill the held stdout many times over.
    async fn fill_stdout(&mut self) {
        for id in 1000..1300 {
            self.send(&json!({"jsonrpc":"2.0","id":id,"method":"ping"}))
                .await;
        }
    }
}

/// Rows 1 and 15 of review rv-mcp-m1: a client that stops reading stdout
/// holds back no cancellation, deadline, queue expiry or EOF.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_held_stdout_holds_back_no_cancellation_deadline_expiry_or_eof() {
    let mut session = held_stdout();
    session.init().await;
    session.fill_stdout().await;
    // Cancellation closes a watched wait.
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":60_000}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let first = session.request().await;
    assert_eq!(first.method, "wait");
    session.cancel(1).await;
    // D: the next wait's connection closes at its own D, 40 s on; a status
    // queued behind it expires at 30 s, and the wait queued after that
    // starts at 40 s.
    session
        .call(
            2,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":40_000}),
        )
        .await;
    let admitted = Instant::now();
    session.call(3, "status", json!({})).await;
    session
        .call(
            4,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":60_000}),
        )
        .await;
    let scope = session.request().await;
    assert!(first.closed(), "cancellation closed the first wait");
    scope.ok(session_status(A, ROOT, 1));
    let second = session.request().await;
    assert_eq!(second.method, "wait");
    let next = session.request().await;
    assert_eq!(admitted.elapsed(), Duration::from_secs(40));
    assert!(second.closed(), "D closed the second wait");
    assert_eq!(
        next.params,
        json!({"session":A,"limit":1}),
        "call 3 expired; call 4's scope read is next"
    );
    // EOF: exit 0 at once, with stdout still held.
    let at = Instant::now();
    drop(session.input.take());
    assert_eq!(session.exit().await, 0);
    assert_eq!(at.elapsed(), Duration::ZERO, "EOF writes nothing more");
    assert!(next.closed());
}

/// Row 1: a stalled line ends a server whose stdout is held, 10 s after
/// its first byte plus the bounded flush of its `-32600`.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_held_stdout_holds_back_no_framing_failure() {
    let mut session = held_stdout();
    session.init().await;
    session.fill_stdout().await;
    let first = Instant::now();
    session.write(br#"{"jsonrpc":"2.0","id":1,"#).await;
    assert_eq!(session.exit().await, 1);
    assert_eq!(first.elapsed(), frame::COMPLETE_WITHIN + super::FINAL_FLUSH);
}

/// Row 2: a stderr nobody reads holds back no reply and no EOF; lines past
/// its bound are dropped and counted.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_held_stderr_holds_back_nothing() {
    let mut session = start_io(
        ROOT,
        Authority::Unusable("no_handle"),
        false,
        limits(),
        64 * 1024 * 1024,
        256,
    );
    session.init().await;
    for id in 1..=200 {
        session.call(id, "status", json!({})).await;
        // Each refusal writes one diagnostic line.
        let reply = session.reply().await;
        assert_eq!(reply["id"], id);
        assert_eq!(error_kind(&reply), "not_authorized");
    }
    let at = Instant::now();
    drop(session.input.take());
    let mut stderr = std::mem::replace(&mut session.stderr, BufReader::new(tokio::io::duplex(1).0));
    assert_eq!(session.exit().await, 0);
    assert_eq!(at.elapsed(), Duration::ZERO);
    let mut written = String::new();
    let _ = timeout(
        SAFETY,
        tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut written),
    )
    .await;
    assert!(
        written.lines().count() <= super::output::DIAGNOSTICS_MAX + 2,
        "{written}"
    );
    assert!(
        written.starts_with("via mcp: status: -: not_authorized"),
        "{written}"
    );
}

/// Row 3: a flood of ready input holds back no queued call's expiry. The
/// whole flood is ready when the queued call's D passes; its `expired`
/// answer comes before the ping queued behind the flood.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_notification_flood_holds_back_no_expiry() {
    let mut session = start_injected(ROOT);
    session.init();
    session.push(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"status","arguments":{}}}));
    session.push(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"status","arguments":{}}}));
    session.push(&json!({"jsonrpc":"2.0","id":5,"method":"ping"}));
    let held = session.request().await;
    assert_eq!(session.until(5).await.len(), 2, "initialize, then the ping");
    for _ in 0..20_000 {
        session.push(&json!({"jsonrpc":"2.0","method":"notifications/unknown"}));
    }
    session.push(&json!({"jsonrpc":"2.0","id":9,"method":"ping"}));
    // Call 2's D passes with the flood all ready.
    tokio::time::advance(Duration::from_secs(31)).await;
    let lines = session.until(9).await;
    let expired = lines
        .iter()
        .position(|line| line["id"] == 2)
        .expect("call 2 answered before the ping behind the flood");
    assert_eq!(error_kind(&lines[expired]), "expired");
    drop(held);
}

/// Row 4: a call cancelled after its answer was queued, while stdout is
/// behind, is never answered. Milestones: the next queued call's first
/// read shows the cancelled call ended (its answer queued); the read of a
/// call queued after the cancellation shows the cancellation was taken.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_cancellation_racing_the_answer_s_output_wins() {
    let mut session = held_stdout();
    session.init().await;
    // Two `tools/list` replies, far larger than stdout holds.
    for id in [10, 11] {
        session
            .send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/list"}))
            .await;
    }
    session.call(99, "status", json!({})).await;
    session.node_facts().await;
    let read = session.request().await;
    session.call(100, "status", json!({})).await;
    read.ok(root_status());
    let next = session.request().await;
    assert_eq!(next.method, "status", "call 100 started: 99 ended");
    session.cancel(99).await;
    session.call(101, "status", json!({})).await;
    next.ok(root_status());
    let last = session.request().await;
    assert_eq!(
        last.method, "status",
        "call 101 started: the cancel was read"
    );
    last.ok(root_status());
    let mut ids = Vec::new();
    loop {
        let line = session.line().await;
        ids.push(line["id"].clone());
        if line["id"] == 101 {
            break;
        }
    }
    assert_eq!(
        ids,
        [json!(10), json!(11), json!(100), json!(101)],
        "no answer to 99"
    );
}

/// Row 4: a queued call that expired, then was cancelled while stdout held
/// its `expired` answer, is never answered. Milestones: the expiry's
/// diagnostic line; the read of a call queued after the cancellation.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_cancelled_expired_answer_is_never_written() {
    let mut session = held_stdout();
    session.init().await;
    session.fill_stdout().await;
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":60_000}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let wait = session.request().await;
    assert_eq!(wait.method, "wait");
    session.call(2, "status", json!({})).await;
    let mut diagnostic = String::new();
    timeout(SAFETY, session.stderr.read_line(&mut diagnostic))
        .await
        .expect("a diagnostic in time")
        .expect("stderr");
    assert_eq!(diagnostic, "via mcp: status: -: expired\n");
    session.cancel(2).await;
    session.call(3, "status", json!({})).await;
    wait.ok(json!({"state":"completed","revision":3}));
    let read = session.request().await;
    assert_eq!(read.method, "status", "call 3 started: the cancel was read");
    read.ok(root_status());
    let mut ids = Vec::new();
    loop {
        let line = session.line().await;
        if line["id"] == 3 {
            break;
        }
        ids.push(line["id"].clone());
    }
    assert!(!ids.contains(&json!(2)), "no answer to 2: {ids:?}");
    assert!(ids.contains(&json!(1)));
}

/// Row 5: a cancellation that arrives with the reply of an acknowledging
/// `mailbox`'s first read sends no acknowledgement. Milestone: the next
/// call's read is the next request the daemon gets.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_cancellation_racing_a_read_before_an_ack_sends_no_ack() {
    let mut session = start_injected(ROOT);
    session.init();
    session.push(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"mailbox","arguments":{"ack_through":3}}}));
    let facts = session.request().await;
    assert_eq!(facts.method, "status");
    // Both ready before the server runs again.
    facts.ok(root_status());
    session.push(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
        "params":{"requestId":1}}));
    session.push(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"status","arguments":{}}}));
    let next = session.request().await;
    assert_eq!(next.method, "status", "no ack before call 2's read");
    next.ok(root_status());
    let lines = session.until(2).await;
    assert!(lines.iter().all(|line| line["id"] != 1), "{lines:?}");
    drop(session.frames);
    assert_eq!(session.server.await.expect("server"), End::Eof);
}

/// Row 6: a reply first ready at D loses to D.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_reply_ready_together_with_d_loses_to_d() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let admitted = Instant::now();
    session.node_facts().await;
    let read = session.request().await;
    read.ok_at(admitted + Duration::from_secs(30), root_status());
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), Duration::from_secs(30));
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_reply");
}

// ------------------------------------------- the restart's daemon/stop

/// Call 1, `status`, on a server whose first connection finds a
/// mismatched daemon: its `daemon/stop`, held by the test.
async fn held_stop(session: &mut Session) -> Request {
    session.init().await;
    session.call(1, "status", json!({})).await;
    let stop = session.request().await;
    assert_eq!(stop.method, "daemon/stop");
    assert_eq!(stop.params, json!({"drain": false, "force": false}));
    stop
}

/// After call 1's stop, held, was cancelled or passed D: call 2 queued and
/// a ping barrier; the stop still drains with nothing else sent; once it
/// replies, call 1 makes no new connection, and call 2 runs on the
/// replacement daemon.
async fn stop_drains_then_call_2(session: &mut Session, stop: Request) {
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9, "no answer to call 1");
    assert!(!stop.closed(), "the stop drains");
    assert!(!session.requested(), "nothing more while it drains");
    stop.ok(json!({"stopping": true}));
    session.node_facts().await;
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 2);
    assert_eq!(
        session.opens.load(Ordering::SeqCst),
        3,
        "call 1's one, never reconnected; call 2's node and status reads"
    );
    assert_eq!(session.peak.load(Ordering::SeqCst), 1, "one connection");
}

/// N6 (round 3): a call cancelled while the restart's `daemon/stop` is in
/// flight: the stop, a mutation the daemon does not watch, drains on its
/// connection, and the call does not reconnect.
#[tokio::test(start_paused = true)]
async fn mcp_restart_a_cancelled_call_drains_its_daemon_stop_and_does_not_reconnect() {
    let mut session = start_mismatched(1);
    let stop = held_stop(&mut session).await;
    session.cancel(1).await;
    stop_drains_then_call_2(&mut session, stop).await;
}

/// N6 (round 3): a `daemon/stop` held past D: the call is answered at D,
/// the stop drains, and after it the call does not reconnect.
#[tokio::test(start_paused = true)]
async fn mcp_restart_a_daemon_stop_held_past_d_drains_and_does_not_reconnect() {
    let mut session = start_mismatched(1);
    let admitted = Instant::now();
    let stop = held_stop(&mut session).await;
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    stop_drains_then_call_2(&mut session, stop).await;
}

/// The CLI's restart rule, now in the driver: a mismatched daemon on this
/// Store is stopped and replaced once; a second mismatch is passed on.
#[tokio::test(start_paused = true)]
async fn mcp_restart_a_mismatched_daemon_is_stopped_and_replaced_once() {
    let mut session = start_mismatched(1);
    let stop = held_stop(&mut session).await;
    stop.ok(json!({"stopping": true}));
    session.node_facts().await;
    session.request().await.ok(root_status());
    let reply = session.reply().await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    // The mismatched one, its replacement (the node read), the status read.
    assert_eq!(session.opens.load(Ordering::SeqCst), 3);
    let mut twice = start_mismatched(2);
    let stop = held_stop(&mut twice).await;
    stop.ok(json!({"stopping": true}));
    let reply = twice.reply().await;
    assert_eq!(error_kind(&reply), "version_mismatch");
    assert!(!twice.requested(), "no second stop");
}

/// Review crit-mcp-m1 r3 (c): a stopped mismatched daemon whose `gone`
/// resolves exactly at D: the call is answered at D and opens no further
/// connection.
#[tokio::test(start_paused = true)]
async fn mcp_restart_gone_at_d_opens_no_further_connection() {
    let parts = context_with(ROOT, Authority::Handle(HANDLE.to_owned()), false, false, 1);
    let admitted = Instant::now();
    *parts.0.daemon.gone_at.lock().expect("gone_at") = Some(admitted + super::tools::PLAIN_BOUND);
    let mut session = served(parts, limits(), 64 * 1024 * 1024, 1024 * 1024);
    let stop = held_stop(&mut session).await;
    stop.ok(json!({"stopping": true}));
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
    assert_eq!(error_kind(&reply), "daemon_unreachable", "{reply}");
    assert_eq!(
        session.opens.load(Ordering::SeqCst),
        1,
        "only the mismatched daemon's connection"
    );
    assert!(!session.requested());
}

/// N5 (round 3): an acknowledging `mailbox` whose ack connection's Store
/// check is held through D is answered `daemon_unreachable`, not
/// `outcome_unknown`: the ack was never sent, and after the check drains
/// it never is.
#[tokio::test(start_paused = true)]
async fn mcp_store_check_of_an_ack_held_through_d_is_not_outcome_unknown() {
    let mut session = start_checked(ROOT);
    session.init().await;
    session.call(1, "mailbox", json!({"ack_through":3})).await;
    let admitted = Instant::now();
    store_check(&mut session).await.ok(own_store());
    session.node_facts().await;
    let held = store_check(&mut session).await;
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "daemon_unreachable", "{reply}");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_reply");
    drains_then_call_2(&mut session, held).await;
}

// ------------------------------------------------------ stdout's writer

/// A stdout that takes only the bytes the test grants, and counts each
/// write it was asked for: the test's milestones.
#[derive(Clone)]
struct Held {
    state: Arc<std::sync::Mutex<HeldState>>,
    changed: Arc<tokio::sync::watch::Sender<()>>,
}

#[derive(Default)]
struct HeldState {
    granted: usize,
    attempts: usize,
    written: Vec<u8>,
    waker: Option<std::task::Waker>,
}

impl Held {
    fn new() -> Self {
        Self {
            state: Arc::default(),
            changed: Arc::new(tokio::sync::watch::Sender::new(())),
        }
    }

    fn grant(&self, bytes: usize) {
        let mut state = self.state.lock().expect("held");
        state.granted += bytes;
        if let Some(waker) = state.waker.take() {
            waker.wake();
        }
    }

    fn written(&self) -> Vec<u8> {
        self.state.lock().expect("held").written.clone()
    }

    /// Waits until `done` holds of the state.
    async fn until(&self, done: impl Fn(&HeldState) -> bool) {
        let mut changed = self.changed.subscribe();
        timeout(
            SAFETY,
            changed.wait_for(|()| done(&self.state.lock().expect("held"))),
        )
        .await
        .expect("the writer in time")
        .expect("held");
    }
}

impl tokio::io::AsyncWrite for Held {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        let mut state = self.state.lock().expect("held");
        state.attempts += 1;
        let taken = state.granted.min(bytes.len());
        if taken == 0 {
            state.waker = Some(context.waker().clone());
        } else {
            state.granted -= taken;
            state.written.extend_from_slice(&bytes[..taken]);
        }
        drop(state);
        self.changed.send_replace(());
        if taken == 0 {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(Ok(taken))
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// An [`Out`] whose stdout is [`Held`] and whose stderr is discarded.
fn held_out() -> (Out, Held, tokio::task::JoinSet<()>) {
    let (out, writers) = Out::new();
    let held = Held::new();
    let mut tasks = tokio::task::JoinSet::new();
    writers.spawn(
        &out,
        Stdout::Writer(Box::new(held.clone())),
        tokio::io::sink(),
        &mut tasks,
    );
    (out, held, tasks)
}

fn line_of(value: &Value) -> Vec<u8> {
    let mut line = serde_json::to_vec(value).expect("encode");
    line.push(b'\n');
    line
}

/// Row 4 (round 2): a call cancelled while the writer waits for stdout to
/// take the first byte of its line gets nothing written.
#[tokio::test]
async fn mcp_output_a_call_cancelled_while_its_first_byte_waits_writes_nothing() {
    let (out, held, _tasks) = held_out();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    out.send_for(&json!({"id":99}), &cancelled);
    held.until(|state| state.attempts >= 1).await;
    cancel.send_replace(true);
    out.send(&json!({"id":100}));
    held.grant(usize::MAX / 2);
    let expected = line_of(&json!({"id":100}));
    held.until(|state| state.written.ends_with(&expected)).await;
    assert_eq!(held.written(), expected);
}

/// Row 4 (round 2): once stdout took part of a line, the line is finished
/// although its call is cancelled; the next line starts whole.
#[tokio::test]
async fn mcp_output_a_line_partly_written_is_finished_after_its_call_is_cancelled() {
    let (out, held, _tasks) = held_out();
    let (cancel, cancelled) = tokio::sync::watch::channel(false);
    let first = json!({"id":99,"result":{}});
    held.grant(5);
    out.send_for(&first, &cancelled);
    held.until(|state| state.written.len() == 5 && state.attempts >= 2)
        .await;
    cancel.send_replace(true);
    out.send(&json!({"id":100}));
    held.grant(usize::MAX / 2);
    let next = line_of(&json!({"id":100}));
    held.until(|state| state.written.ends_with(&next)).await;
    let mut expected = line_of(&first);
    expected.extend(next);
    assert_eq!(held.written(), expected);
}

// ------------------------------------------- the process's stdout, a pipe

/// A real pipe as the server's stdout ([`Stdout::Os`], written by its
/// thread): the test's read end, and the [`Out`]. The write end is first
/// filled to the brim when `full`, and left nonblocking when `nonblocking`.
/// Returns the filler's length too.
fn os_out(full: bool, nonblocking: bool) -> (Out, std::fs::File, usize, tokio::task::JoinSet<()>) {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    let (read, write) = rustix::pipe::pipe().expect("pipe");
    let flags = fcntl_getfl(&write).expect("flags");
    let mut filler = 0;
    if full {
        fcntl_setfl(&write, flags | OFlags::NONBLOCK).expect("nonblocking");
        // Whole pages, then single bytes, until the pipe takes no more.
        for chunk in [4096, 1] {
            while rustix::io::write(&write, &vec![b'x'; chunk]).is_ok_and(|count| count > 0) {
                filler += chunk;
            }
        }
    }
    let flags = if nonblocking {
        flags | OFlags::NONBLOCK
    } else {
        flags
    };
    fcntl_setfl(&write, flags).expect("flags");
    // The test's reads are bounded (`read_until`).
    let read_flags = fcntl_getfl(&read).expect("flags");
    fcntl_setfl(&read, read_flags | OFlags::NONBLOCK).expect("nonblocking");
    let (out, writers) = Out::new();
    let mut tasks = tokio::task::JoinSet::new();
    writers.spawn(&out, Stdout::Os(write), tokio::io::sink(), &mut tasks);
    (out, std::fs::File::from(read), filler, tasks)
}

/// Waits, in real time, until the stdout writer waited for room `count`
/// times: the milestone that it holds the line it waits for.
fn until_waits(out: &Out, count: usize) {
    let bound = std::time::Instant::now() + Duration::from_secs(20);
    while out.waits() < count {
        assert!(std::time::Instant::now() < bound, "the writer never waited");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Reads from the pipe until `got` holds `total` bytes, never more; a
/// pipe that stops short of it fails the test at a 20 s bound.
fn read_until(read: &mut std::fs::File, got: &mut Vec<u8>, total: usize) {
    use std::io::Read as _;
    let bound = std::time::Instant::now() + Duration::from_secs(20);
    let mut buffer = vec![0; 64 * 1024];
    while got.len() < total {
        let want = (total - got.len()).min(buffer.len());
        match read.read(&mut buffer[..want]) {
            Ok(0) => panic!("stdout ended after {} bytes", got.len()),
            Ok(count) => got.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                assert!(
                    std::time::Instant::now() < bound,
                    "{} of {total} bytes in time",
                    got.len()
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(error) => panic!("read: {error}"),
        }
    }
}

/// Review crit-mcp-m1 row 1: stdout is a full pipe. A call's line waits
/// for room before the OS took any byte of it; cancelled then, it is never
/// written, and the next line is, whole. Both with a blocking and a
/// nonblocking descriptor.
#[tokio::test]
async fn mcp_output_a_call_cancelled_before_a_full_pipe_takes_its_first_byte_writes_nothing() {
    for nonblocking in [false, true] {
        let (out, mut read, filler, _tasks) = os_out(true, nonblocking);
        assert!(filler >= 4096, "the pipe was filled");
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        out.send_for(&json!({"id":99}), &cancelled);
        until_waits(&out, 1);
        cancel.send_replace(true);
        out.send(&json!({"id":100}));
        let next = line_of(&json!({"id":100}));
        let mut got = Vec::new();
        read_until(&mut read, &mut got, filler + next.len());
        assert!(
            got[..filler].iter().all(|byte| *byte == b'x'),
            "nonblocking {nonblocking}"
        );
        assert_eq!(
            String::from_utf8_lossy(&got[filler..]),
            String::from_utf8_lossy(&next),
            "nonblocking {nonblocking}"
        );
    }
}

/// Review crit-mcp-m1 row 1: once the OS took part of a call's line (a
/// line larger than the pipe), the line is finished although the call is
/// cancelled, then the next line follows. With a nonblocking descriptor,
/// the writer is waiting for room in the middle of the line when the call
/// is cancelled.
#[tokio::test]
async fn mcp_output_a_line_a_pipe_took_part_of_is_finished_after_its_call_is_cancelled() {
    for nonblocking in [false, true] {
        let (out, mut read, _, _tasks) = os_out(false, nonblocking);
        let (cancel, cancelled) = tokio::sync::watch::channel(false);
        let first = json!({"id":99,"result":{"text":"y".repeat(256 * 1024)}});
        out.send_for(&first, &cancelled);
        // The line's first byte: its pipe page stays taken, so the writer
        // still has no room.
        let mut got = Vec::new();
        read_until(&mut read, &mut got, 1);
        if nonblocking {
            // Once for the first byte, once with part of the line written.
            until_waits(&out, 2);
        }
        cancel.send_replace(true);
        out.send(&json!({"id":100}));
        let mut expected = line_of(&first);
        expected.extend(line_of(&json!({"id":100})));
        read_until(&mut read, &mut got, expected.len());
        assert!(
            got == expected,
            "nonblocking {nonblocking}: the line was cut"
        );
    }
}

/// Row 17 (round 2): stdout holds exactly [`output::LINES_MAX`] lines, the
/// one being written included.
#[tokio::test]
async fn mcp_output_stdout_holds_exactly_its_line_bound_with_a_line_being_written() {
    let (out, held, _tasks) = held_out();
    out.send(&json!(0));
    held.until(|state| state.attempts >= 1).await;
    for line in 1..super::output::LINES_MAX {
        out.send(&json!(line));
    }
    assert_eq!(out.state(), (None, super::output::LINES_MAX, out.state().2));
    out.send(&json!("one more"));
    assert_eq!(out.state().0, Some(Fault::Unread));
}

/// Row 17 (round 2): stdout holds exactly [`output::BYTES_MAX`] bytes, the
/// line being written included.
#[tokio::test]
async fn mcp_output_stdout_holds_exactly_its_byte_bound_with_a_line_being_written() {
    let (out, held, _tasks) = held_out();
    // Each line `"x…x"\n`: a quarter of the bound.
    let quarter = json!("x".repeat(super::output::BYTES_MAX / 4 - 3));
    assert_eq!(line_of(&quarter).len(), super::output::BYTES_MAX / 4);
    out.send(&quarter);
    held.until(|state| state.attempts >= 1).await;
    for _ in 0..3 {
        out.send(&quarter);
    }
    assert_eq!(out.state(), (None, 4, super::output::BYTES_MAX));
    out.send(&json!(1));
    assert_eq!(out.state().0, Some(Fault::Unread));
}

/// N2 (round 2): a line that cannot be queued because the writer is gone
/// keeps no reservation, so it never adds up to an overflow.
#[tokio::test]
async fn mcp_output_a_failed_enqueue_reserves_nothing() {
    let (out, writers) = Out::new();
    drop(writers);
    let line = json!("x".repeat(64 * 1024));
    for _ in 0..super::output::LINES_MAX + 10 {
        out.send(&line);
    }
    assert_eq!(out.state(), (None, 0, 0));
}

/// N2 (round 2): a stdout write that fails ends the server, exit 1, with
/// stdin still open.
#[tokio::test(start_paused = true)]
async fn mcp_output_a_failed_stdout_ends_the_server_with_exit_1() {
    let mut session = start(ROOT);
    session.init().await;
    let reader = std::mem::replace(&mut session.output, BufReader::new(tokio::io::duplex(1).0));
    drop(reader);
    session
        .send(&json!({"jsonrpc":"2.0","id":1,"method":"ping"}))
        .await;
    assert!(session.input.is_some(), "stdin open");
    assert_eq!(session.exit().await, 1);
}

// -------------------------------------------------- the Store check's life

/// The next request, which must be a connection's Store check.
async fn store_check(session: &mut Session) -> Request {
    let request = session.request().await;
    assert_eq!(request.method, "daemon/status", "{}", request.params);
    assert_eq!(request.params, json!({}));
    request
}

fn own_store() -> Value {
    json!({"store_path": OWN_STORE})
}

/// A root-node `wait` on `A/1` started with Store checks: its Store-checked
/// node and scope reads answered, its own connection's check returned.
async fn wait_to_its_store_check(session: &mut Session, timeout_ms: u64) -> Request {
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":timeout_ms}),
        )
        .await;
    store_check(session).await.ok(own_store());
    session.node_facts().await;
    store_check(session).await.ok(own_store());
    let scope = session.request().await;
    assert_eq!(scope.method, "status");
    scope.ok(session_status(A, ROOT, 1));
    store_check(session).await
}

/// After the held check of call 1: call 2 queued and a ping answered (the
/// barrier), the check still drains with nothing else sent; once it
/// replies, call 2's own check is the next request, never call 1's method.
async fn drains_then_call_2(session: &mut Session, held: Request) {
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9, "no answer to call 1");
    assert!(!held.closed(), "the Store check drains");
    assert!(!session.requested(), "nothing more while it drains");
    held.ok(own_store());
    let next = store_check(session).await;
    next.ok(own_store());
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 2);
    assert_eq!(session.peak.load(Ordering::SeqCst), 1, "one connection");
}

/// N1 (round 2): a watched `wait` cancelled while its connection's Store
/// check is in flight: the check, a read the daemon does not watch, drains
/// on the one connection, and the `wait` is never sent.
#[tokio::test(start_paused = true)]
async fn mcp_store_check_of_a_cancelled_watched_call_drains_and_sends_nothing_more() {
    let mut session = start_checked(ROOT);
    session.init().await;
    let held = wait_to_its_store_check(&mut session, 60_000).await;
    session.cancel(1).await;
    drains_then_call_2(&mut session, held).await;
}

/// N1 (round 2): a `wait` whose Store check is still in flight at D is
/// answered at D; the check drains, and the `wait` is never sent.
#[tokio::test(start_paused = true)]
async fn mcp_store_check_held_past_d_drains_and_sends_nothing_more() {
    let mut session = start_checked(ROOT);
    session.init().await;
    let admitted = Instant::now();
    let held = wait_to_its_store_check(&mut session, 5_000).await;
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), Duration::from_secs(5));
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    drains_then_call_2(&mut session, held).await;
}

/// Row 6 (round 2): a Store check that replies at D: the call is answered
/// at D, and its `status` is never sent.
#[tokio::test(start_paused = true)]
async fn mcp_store_check_replying_at_d_sends_no_requested_method() {
    let mut session = start_checked(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let admitted = Instant::now();
    store_check(&mut session).await.ok(own_store());
    session.node_facts().await;
    let held = store_check(&mut session).await;
    held.ok_at(admitted + super::tools::PLAIN_BOUND, own_store());
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    session.call(2, "status", json!({})).await;
    let next = store_check(&mut session).await;
    next.ok(own_store());
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 2);
}

/// Row 5 (round 2): an acknowledging `mailbox` cancelled while its ack's
/// connection is Store-checked: the check drains, and no `mailbox/ack` is
/// sent.
#[tokio::test(start_paused = true)]
async fn mcp_store_check_of_a_cancelled_ack_sends_no_ack() {
    let mut session = start_checked(ROOT);
    session.init().await;
    session.call(1, "mailbox", json!({"ack_through":3})).await;
    store_check(&mut session).await.ok(own_store());
    session.node_facts().await;
    let held = store_check(&mut session).await;
    session.cancel(1).await;
    drains_then_call_2(&mut session, held).await;
}

// --------------------------------------------------------------- protocol

#[tokio::test(start_paused = true)]
async fn mcp_protocol_initialize_negotiates_each_supported_version() {
    for (asked, answered) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2024-11-05", "2025-11-25"),
    ] {
        let mut session = start(ROOT);
        session
            .send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize",
                "params":{"protocolVersion":asked,"capabilities":{},
                    "clientInfo":{"name":"test","version":"0"}}}))
            .await;
        let reply = session.line().await;
        let result = &reply["result"];
        assert_eq!(result["protocolVersion"], answered, "{reply}");
        assert_eq!(
            result["capabilities"],
            json!({"tools":{"listChanged":false}})
        );
        assert_eq!(result["serverInfo"]["name"], "via");
        assert!(result.get("instructions").is_none());
    }
}

/// Review crit-mcp-m1 row 5: an `initialize` without its required members
/// is `-32602` and leaves the server uninitialized; `ping` and
/// `tools/list` with params that are no object are `-32602` too.
#[tokio::test(start_paused = true)]
async fn mcp_protocol_malformed_params_are_refused_before_the_handshake_changes() {
    let mut session = start(ROOT);
    let version = "2025-11-25";
    let client = json!({"name":"test","version":"0"});
    for (id, params) in [
        (1, json!(17)),
        (2, json!({"protocolVersion":version,"clientInfo":client})),
        (
            3,
            json!({"protocolVersion":version,"capabilities":[],"clientInfo":client}),
        ),
        (4, json!({"protocolVersion":version,"capabilities":{}})),
        (
            5,
            json!({"protocolVersion":version,"capabilities":{},"clientInfo":{"name":"test"}}),
        ),
        (
            6,
            json!({"protocolVersion":version,"capabilities":{},"clientInfo":{"name":1,"version":"0"}}),
        ),
    ] {
        session
            .send(&json!({"jsonrpc":"2.0","id":id,"method":"initialize","params":params}))
            .await;
        let reply = session.line().await;
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["error"]["code"], -32602, "{params}: {reply}");
    }
    session
        .send(&json!({"jsonrpc":"2.0","id":7,"method":"tools/list"}))
        .await;
    let reply = session.line().await;
    assert_eq!(
        reply["error"]["code"], -32600,
        "still uninitialized: {reply}"
    );
    session.init().await;
    for (id, method, params) in [
        (8, "ping", json!(17)),
        (9, "tools/list", json!(false)),
        (10, "ping", json!([])),
    ] {
        session
            .send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let reply = session.line().await;
        assert_eq!(reply["id"], id, "{reply}");
        assert_eq!(reply["error"]["code"], -32602, "{method} {params}: {reply}");
    }
    for (id, method, params) in [(11, "ping", json!({})), (12, "tools/list", json!({}))] {
        session
            .send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await;
        let reply = session.line().await;
        assert!(reply.get("result").is_some(), "{method}: {reply}");
    }
}

/// Review crit-mcp-m1 row 6: a cancellation whose `reason` is no string,
/// or whose `_meta` is no object, is ignored: the held call still answers.
#[tokio::test(start_paused = true)]
async fn mcp_protocol_a_malformed_cancellation_leaves_its_call_running() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let held = session.request().await;
    assert_eq!(held.method, "status");
    for params in [
        json!({"requestId":1,"reason":{}}),
        json!({"requestId":1,"reason":7}),
        json!({"requestId":1,"_meta":5}),
        json!({"requestId":1,"reason":"ok","_meta":[]}),
    ] {
        session
            .send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":params}))
            .await;
    }
    assert_eq!(session.ping(2).await["id"], 2);
    held.ok(root_status());
    session.request().await.ok(root_status());
    let reply = session.reply().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
}

#[tokio::test(start_paused = true)]
async fn mcp_protocol_requests_before_initialize_and_unknown_methods() {
    let mut session = start(ROOT);
    session
        .send(&json!({"jsonrpc":"2.0","id":1,"method":"server/discover"}))
        .await;
    assert_eq!(session.line().await["error"]["code"], -32601);
    session
        .send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}))
        .await;
    assert_eq!(session.line().await["error"]["code"], -32600);
    session.init().await;
    session
        .send(&json!({"jsonrpc":"2.0","id":3,"method":"resources/list"}))
        .await;
    let unknown = session.line().await;
    assert_eq!(unknown["error"]["code"], -32601, "{unknown}");
    assert_eq!(unknown["id"], 3);
    session
        .send(&json!({"jsonrpc":"2.0","id":4,"method":"server/discover"}))
        .await;
    assert_eq!(session.line().await["error"]["code"], -32601);
}

#[tokio::test(start_paused = true)]
async fn mcp_protocol_notifications_get_no_reply() {
    let mut session = start(ROOT);
    session.init().await;
    for notification in [
        json!({"jsonrpc":"2.0","method":"notifications/whatever","params":{}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled"}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":{}}}),
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":99}}),
        json!({"jsonrpc":"1.0","method":"notifications/cancelled"}),
        json!({"jsonrpc":"2.0","method":7}),
        json!({"jsonrpc":"2.0","id":5,"result":{}}),
    ] {
        session.send(&notification).await;
    }
    let pong = session.ping(9).await;
    assert_eq!(pong, json!({"jsonrpc":"2.0","id":9,"result":{}}));
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_protocol_unknown_tools_and_malformed_calls_are_jsonrpc_errors() {
    let mut session = start(ROOT);
    session.init().await;
    for (id, params) in [
        (1, json!({"name":"spawn","arguments":{}})),
        (2, json!({"arguments":{}})),
        (3, json!({"name":"status","arguments":[]})),
        (4, json!("status")),
    ] {
        session
            .send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params}))
            .await;
        let reply = session.line().await;
        assert_eq!(reply["id"], id);
        assert_eq!(reply["error"]["code"], -32602, "{reply}");
    }
    session.write(b"{not json}\n").await;
    assert_eq!(session.line().await["error"]["code"], -32700);
    session.write(b"[1]\n").await;
    assert_eq!(session.line().await["error"]["code"], -32600);
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_protocol_schema_invalid_arguments_are_tool_errors_naming_the_field() {
    let mut session = start(ROOT);
    session.init().await;
    for (id, name, arguments, field) in [
        (1, "wait", json!({}), "target"),
        (2, "status", json!({"target":ROOT,"extra":1}), "extra"),
        (
            3,
            "events",
            json!({"target":A,"wait_ms":700_000}),
            "wait_ms",
        ),
        (4, "wait", json!({"target":"s_x"}), "target"),
        (5, "children", json!({"target":format!("{A}/1")}), "target"),
        (
            6,
            "result",
            json!({"turn":A,"max_text_bytes":0}),
            "max_text_bytes",
        ),
    ] {
        session.call(id, name, arguments).await;
        let reply = session.line().await;
        assert_eq!(error_kind(&reply), "invalid_params", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["field"], field);
    }
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_tools_list_names_every_tool_with_neutral_descriptions() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .send(&json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await;
    let reply = session.line().await;
    let tools = reply["result"]["tools"].as_array().expect("tools");
    let names: Vec<_> = tools.iter().map(|tool| tool["name"].clone()).collect();
    assert_eq!(
        names,
        [
            "capabilities",
            "status",
            "children",
            "wait",
            "result",
            "mailbox",
            "events",
            "delegate",
            "send",
            "cancel",
            "close"
        ]
    );
    let delegate = &tools[7]["inputSchema"];
    assert_eq!(
        delegate["required"],
        json!(["key", "prompt", "cwd", "model"])
    );
    assert!(
        delegate["properties"].get("delegation").is_none(),
        "delegation is M4's"
    );
    for tool in tools {
        assert_eq!(tool["inputSchema"]["additionalProperties"], false);
        let text = tool["description"]
            .as_str()
            .expect("description")
            .to_lowercase();
        // Owner question Q2: what a tool does and returns, never advice.
        for advice in [
            "should",
            "consider",
            "prefer",
            "recommend",
            "you ",
            "when to",
            "instead",
        ] {
            assert!(!text.contains(advice), "{}: {advice}", tool["name"]);
        }
    }
}

// -------------------------------------------------------------- admission

#[tokio::test(start_paused = true)]
async fn mcp_admission_queues_eight_calls_and_refuses_the_ninth() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let _held = session.request().await;
    for id in 2..=10 {
        session.call(id, "status", json!({})).await;
    }
    let busy = session.line().await;
    assert_eq!(busy["id"], 10, "{busy}");
    assert_eq!(error_kind(&busy), "server_busy");
    assert_eq!(session.ping(11).await["id"], 11);
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_admission_refuses_queued_arguments_past_four_mib() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let _held = session.request().await;
    // Each about 0.9 MiB: four fit in 4 MiB, the fifth does not.
    let types: Vec<String> = (0..60_000).map(|n| format!("type.{n:08}")).collect();
    for id in 2..=6 {
        session
            .call(id, "events", json!({"target":A,"types":types}))
            .await;
    }
    let busy = session.line().await;
    assert_eq!(busy["id"], 6, "{busy}");
    assert_eq!(error_kind(&busy), "server_busy");
    assert_eq!(session.ping(7).await["id"], 7);
}

#[tokio::test(start_paused = true)]
async fn mcp_admission_a_queued_call_past_its_deadline_expires_without_reaching_the_daemon() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session.call(1, "status", json!({})).await;
    let held = session.request().await;
    session.call(2, "status", json!({})).await;
    session
        .call(
            3,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":5000}),
        )
        .await;
    session
        .call(4, "wait", json!({"target":A,"timeout_ms":6000}))
        .await;
    session.call(5, "mailbox", json!({"ack_through":3})).await;
    let mut answered = std::collections::BTreeMap::new();
    while answered.len() < 5 {
        let reply = session.line().await;
        answered.insert(
            reply["id"].as_u64().expect("id"),
            (admitted.elapsed(), reply),
        );
    }
    for (id, at) in [(2, 30), (3, 5), (4, 6), (5, 30)] {
        let (elapsed, reply) = &answered[&id];
        assert_eq!(error_kind(reply), "expired", "{reply}");
        assert_eq!(*elapsed, Duration::from_secs(at), "call {id}");
    }
    // The running call answers at its own D and keeps draining.
    let (elapsed, reply) = &answered[&1];
    assert_eq!(error_kind(reply), "daemon_unreachable");
    assert_eq!(*elapsed, Duration::from_secs(30));
    assert!(!held.closed());
    assert!(!session.requested(), "no expired call reached the daemon");
}

#[tokio::test(start_paused = true)]
async fn mcp_admission_a_cancellation_is_applied_while_the_queue_is_full() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let held = session.request().await;
    for id in 2..=9 {
        session.call(id, "status", json!({})).await;
    }
    session.cancel(5).await;
    session.call(10, "status", json!({})).await;
    assert_eq!(session.ping(11).await["id"], 11, "call 10 was queued");
    held.ok(root_status());
    // Node facts known: each status of the node is one more read.
    let mut answered = Vec::new();
    let mut sink = String::new();
    while answered.len() < 9 {
        tokio::select! {
            request = session.daemon.recv() => {
                request.expect("request").ok(root_status());
            }
            line = session.output.read_line(&mut sink) => {
                line.expect("read");
                let reply: Value = serde_json::from_str(&sink).expect("JSON");
                sink.clear();
                answered.push(reply["id"].as_u64().expect("id"));
            }
        }
    }
    assert_eq!(answered, [1, 2, 3, 4, 6, 7, 8, 9, 10], "call 5 never ran");
}

// --------------------------------------------------------------- deadline

#[tokio::test(start_paused = true)]
async fn mcp_deadline_a_wait_queued_behind_another_call_answers_at_its_own_bound() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session.call(1, "status", json!({})).await;
    session
        .call(
            2,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":40_000}),
        )
        .await;
    let facts = session.request().await;
    facts.ok_at(admitted + Duration::from_secs(15), root_status());
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 1);
    // Call 2 starts at 15 s: its scope read, then its steps.
    let scope = session.request().await;
    assert_eq!(scope.at, admitted + Duration::from_secs(15));
    scope.ok(session_status(A, ROOT, 1));
    let mut sink = String::new();
    loop {
        tokio::select! {
            request = session.daemon.recv() => {
                let request = request.expect("request");
                assert_eq!(request.method, "wait");
                let bound = request.params["timeout_ms"].as_u64().expect("bound");
                request.refuse_at(Instant::now() + Duration::from_millis(bound), "wait_timeout",
                    json!({}));
            }
            line = session.output.read_line(&mut sink) => {
                line.expect("read");
                break;
            }
        }
    }
    let elapsed = admitted.elapsed();
    assert!(
        elapsed >= Duration::from_secs(39) && elapsed <= Duration::from_secs(40),
        "{elapsed:?}"
    );
    // Review crit-mcp-m1 row 8: the answer is call 2's timeout snapshot.
    let reply: Value = serde_json::from_str(&sink).expect("JSON");
    assert_eq!(reply["id"], 2, "{reply}");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        *structured(&reply),
        json!({"turn":format!("{A}/1"),"terminal":false,"timed_out":true})
    );
}

#[tokio::test(start_paused = true)]
async fn mcp_deadline_with_every_slot_held_the_call_ends_at_d_with_no_socket() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session.call(1, "status", json!({})).await;
    let request = session.request().await;
    request.fail_at(admitted + super::tools::PLAIN_BOUND, Failure::NoSocket);
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_socket");
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
}

/// Review crit-mcp-m1 row 7: a wait whose first step timed out and whose
/// second step crosses D is answered at D with the first step's result,
/// a success, and logs no error: the next stderr line is a later call's.
#[tokio::test(start_paused = true)]
async fn mcp_deadline_a_last_result_answered_at_d_logs_no_error() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":40_000}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let first = session.request().await;
    assert_eq!(first.method, "wait");
    first.refuse("wait_timeout", json!({}));
    let second = session.request().await;
    assert_eq!(second.method, "wait");
    let reply = session.reply().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(
        *structured(&reply),
        json!({"turn":format!("{A}/1"),"terminal":false,"timed_out":true})
    );
    assert_eq!(admitted.elapsed(), Duration::from_secs(40));
    drop(second);
    session.call(2, "status", json!({})).await;
    session.request().await.refuse("not_found", json!({}));
    assert_eq!(error_kind(&session.reply().await), "not_found");
    let mut line = String::new();
    timeout(SAFETY, session.stderr.read_line(&mut line))
        .await
        .expect("a diagnostic in time")
        .expect("read");
    assert_eq!(line, "via mcp: status: status: not_found\n");
}

#[tokio::test(start_paused = true)]
async fn mcp_deadline_the_hello_retry_backs_off_and_stops_at_its_bound() {
    let start = Instant::now();
    let by = start + Duration::from_secs(10);
    let mut attempts = Vec::new();
    let result: Result<(), Failure> = until_hello(
        by,
        || {
            attempts.push(start.elapsed().as_millis());
            async { Ok(Attempt::Refused) }
        },
        || true,
    )
    .await;
    assert_eq!(result, Err(Failure::NoSocket));
    assert_eq!(start.elapsed(), Duration::from_secs(10));
    assert_eq!(attempts, [0, 100, 300, 700, 1500, 3100, 5100, 7100, 9100]);
    // A slot that frees up is taken at the next attempt.
    let by = Instant::now() + Duration::from_secs(10);
    let mut tries = 0;
    let taken = until_hello(
        by,
        || {
            tries += 1;
            let attempt = if tries < 3 {
                Attempt::Refused
            } else {
                Attempt::Ready(tries)
            };
            async { Ok(attempt) }
        },
        || true,
    )
    .await;
    assert_eq!(taken, Ok(3));
    // No daemon and none can start.
    let missing: Result<(), Failure> =
        until_hello(by, || async { Ok(Attempt::Missing) }, || false).await;
    assert_eq!(missing, Err(Failure::NoDaemon));
}

// ---------------------------------------------------------- results by case

#[tokio::test(start_paused = true)]
async fn mcp_results_short_blocking_reads_send_exactly_one_read_with_bound_zero() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":500}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let wait = session.request().await;
    assert_eq!(wait.method, "wait");
    assert_eq!(wait.params["timeout_ms"], 0);
    wait.refuse("wait_timeout", json!({}));
    let reply = session.reply().await;
    assert_eq!(
        *structured(&reply),
        json!({"turn":format!("{A}/1"),"terminal":false,"timed_out":true})
    );
    for (id, name, arguments, items) in [
        (2, "events", json!({"target":A,"wait_ms":500}), "events"),
        (3, "mailbox", json!({"wait_ms":500}), "notices"),
    ] {
        session.call(id, name, arguments).await;
        if name == "events" {
            session.request().await.ok(session_status(A, ROOT, 1));
        }
        let read = session.request().await;
        assert_eq!(read.method, name);
        assert_eq!(read.params["wait_ms"], 0);
        read.ok(empty_page(items, 4));
        let reply = session.reply().await;
        assert_eq!(*structured(&reply), empty_page(items, 4), "{reply}");
    }
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_results_a_wait_without_a_reply_is_no_reply_at_d_and_closes_the_connection() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":5000}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let wait = session.request().await;
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_reply");
    assert_eq!(admitted.elapsed(), Duration::from_secs(5));
    assert_eq!(session.ping(2).await["id"], 2);
    assert!(wait.closed(), "a watched wait is closed at D");
}

#[tokio::test(start_paused = true)]
async fn mcp_results_a_bare_session_wait_whose_status_never_replies_invents_no_turn() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(1, "wait", json!({"target":A,"timeout_ms":5000}))
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let resolve = session.request().await;
    assert_eq!(resolve.method, "status");
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_reply");
    assert_eq!(admitted.elapsed(), Duration::from_secs(5));
    assert!(!resolve.closed(), "the unwatched status is drained");
    assert!(!session.requested(), "no wait was sent");
}

// ----------------------------------------------------- acknowledging mailbox

#[tokio::test(start_paused = true)]
async fn mcp_mailbox_ack_then_wait_returns_at_its_bound_from_admission() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session.call(1, "status", json!({})).await;
    session
        .call(2, "mailbox", json!({"wait_ms":600_000,"ack_through":3}))
        .await;
    session
        .request()
        .await
        .ok_at(admitted + Duration::from_secs(15), root_status());
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 1);
    let ack = session.request().await;
    assert_eq!(ack.method, "mailbox/ack");
    assert_eq!(
        ack.params,
        json!({"parent":ROOT,"handle":HANDLE,"through":3})
    );
    ack.ok(json!({"parent":ROOT,"acked_through":3,"head":3,"pending":0}));
    let mut afters = Vec::new();
    let mut sink = String::new();
    loop {
        tokio::select! {
            request = session.daemon.recv() => {
                let request = request.expect("request");
                assert_eq!(request.method, "mailbox");
                afters.push(request.params["after"].clone());
                let bound = request.params["wait_ms"].as_u64().expect("bound");
                let next = 3 + u64::try_from(afters.len()).expect("small");
                request.ok_at(Instant::now() + Duration::from_millis(bound),
                    empty_page("notices", next));
            }
            line = session.output.read_line(&mut sink) => {
                line.expect("read");
                break;
            }
        }
    }
    let elapsed = admitted.elapsed();
    assert!(
        elapsed >= Duration::from_secs(599) && elapsed <= Duration::from_secs(600),
        "{elapsed:?}"
    );
    assert_eq!(
        afters[0],
        Value::Null,
        "the first page reads from the cursor"
    );
    assert_eq!(afters[1], 4, "each step carries next_after");
    // Review crit-mcp-m1 row 8: the answer is call 2's final page, whose
    // cursor is the last step's.
    let reply: Value = serde_json::from_str(&sink).expect("JSON");
    assert_eq!(reply["id"], 2, "{reply}");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let last = 3 + u64::try_from(afters.len()).expect("small");
    assert_eq!(*structured(&reply), empty_page("notices", last));
    for (step, after) in afters.iter().enumerate().skip(1) {
        let step = u64::try_from(step).expect("small");
        assert_eq!(*after, 3 + step, "step {step} reads from the one before");
    }
}

#[tokio::test(start_paused = true)]
async fn mcp_mailbox_a_slow_ack_is_followed_by_one_zero_wait_page_read() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(1, "mailbox", json!({"wait_ms":100,"ack_through":2}))
        .await;
    session.node_facts().await;
    let ack = session.request().await;
    assert_eq!(ack.method, "mailbox/ack");
    ack.ok_at(
        admitted + Duration::from_secs(2),
        json!({"parent":ROOT,"acked_through":2,"head":2,"pending":0}),
    );
    let page = session.request().await;
    assert_eq!(page.method, "mailbox");
    assert_eq!(page.params["wait_ms"], 0);
    page.ok(empty_page("notices", 2));
    let reply = session.reply().await;
    assert_eq!(*structured(&reply), empty_page("notices", 2));
    assert_eq!(admitted.elapsed(), Duration::from_secs(2));
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_mailbox_an_ack_refusal_ends_the_call_without_a_page_read() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(1, "mailbox", json!({"wait_ms":5000,"ack_through":99}))
        .await;
    session.node_facts().await;
    session
        .request()
        .await
        .refuse("invalid_params", json!({"field":"through"}));
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "invalid_params");
    assert_eq!(structured(&reply)["error"]["data"]["field"], "through");
    assert_eq!(session.ping(2).await["id"], 2);
    assert!(!session.requested());
}

/// Review crit-mcp-m1 row 4: an acknowledgement sent whose reply is lost
/// (the connection failed after it was written) is `outcome_unknown`, and
/// no page read follows.
#[tokio::test(start_paused = true)]
async fn mcp_mailbox_an_ack_whose_reply_is_lost_is_outcome_unknown() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(1, "mailbox", json!({"wait_ms":5000,"ack_through":3}))
        .await;
    session.node_facts().await;
    let ack = session.request().await;
    assert_eq!(ack.method, "mailbox/ack");
    ack.fail_at(Instant::now(), Failure::Lost);
    let reply = session.reply().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "outcome_unknown");
    assert_eq!(
        structured(&reply)["error"]["data"],
        json!({"method":"mailbox/ack"})
    );
    assert_eq!(session.ping(2).await["id"], 2);
    assert!(!session.requested(), "no page read after a lost ack");
}

/// Review crit-mcp-m1 row 4: an acknowledgement sent and held past D (30 s)
/// is answered `outcome_unknown` at D and drained: its connection stays
/// open, a queued call waits for its reply, and no page read follows it.
#[tokio::test(start_paused = true)]
async fn mcp_mailbox_an_ack_held_past_d_is_outcome_unknown_and_drains() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(1, "mailbox", json!({"wait_ms":5000,"ack_through":3}))
        .await;
    session.node_facts().await;
    let ack = session.request().await;
    assert_eq!(ack.method, "mailbox/ack");
    let reply = session.reply().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "outcome_unknown");
    assert_eq!(admitted.elapsed(), super::tools::PLAIN_BOUND);
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9);
    assert!(!ack.closed(), "the sent ack is drained");
    assert!(!session.requested(), "call 2 waits for the drain");
    ack.ok(json!({"parent":ROOT,"acked_through":3,"head":3,"pending":0}));
    let next = session.request().await;
    assert_eq!(next.method, "status", "no page read after the drained ack");
    next.ok(root_status());
    assert_eq!(session.reply().await["id"], 2);
    assert!(!session.requested());
}

/// Review crit-mcp-m1 row 4: after a successful acknowledgement, a page
/// read the daemon never answers ends at D (60 s) as `daemon_unreachable`
/// carrying `acked_through`; the watched page's connection is closed and
/// nothing more is sent.
#[tokio::test(start_paused = true)]
async fn mcp_mailbox_a_stalled_page_after_an_ack_carries_acked_through() {
    let mut session = start(ROOT);
    session.init().await;
    let admitted = Instant::now();
    session
        .call(1, "mailbox", json!({"wait_ms":60_000,"ack_through":3}))
        .await;
    session.node_facts().await;
    let ack = session.request().await;
    assert_eq!(ack.method, "mailbox/ack");
    ack.ok(json!({"parent":ROOT,"acked_through":3,"head":5,"pending":2}));
    let page = session.request().await;
    assert_eq!(page.method, "mailbox");
    let reply = session.reply().await;
    assert_eq!(reply["id"], 1);
    assert_eq!(error_kind(&reply), "daemon_unreachable");
    assert_eq!(
        structured(&reply)["error"]["data"],
        json!({"reason":"no_reply","acked_through":3})
    );
    assert_eq!(admitted.elapsed(), Duration::from_secs(60));
    assert_eq!(session.ping(2).await["id"], 2);
    assert!(page.closed(), "the watched page is closed at D");
    assert!(!session.requested());
}

// ------------------------------------------------------------------ wait

#[tokio::test(start_paused = true)]
async fn mcp_wait_on_a_bare_session_stays_on_the_turn_it_resolved() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(1, "wait", json!({"target":A,"timeout_ms":90_000}))
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    session.request().await.ok(session_status(A, ROOT, 1));
    let first = session.request().await;
    assert_eq!(first.params["address"], format!("{A}/1"));
    let bound = first.params["timeout_ms"].as_u64().expect("bound");
    // Meanwhile turn 1 ends and turn 2 is queued: the next step is still
    // turn 1's.
    first.refuse_at(
        Instant::now() + Duration::from_millis(bound),
        "wait_timeout",
        json!({}),
    );
    let second = session.request().await;
    assert_eq!(second.params["address"], format!("{A}/1"));
    second.ok(
        json!({"turn":1,"state":"completed","revision":0,"failure":null,
        "stop_reason":"end_turn","final_text":"done"}),
    );
    let reply = session.reply().await;
    assert_eq!(
        *structured(&reply),
        json!({"turn":format!("{A}/1"),"terminal":true,"envelope_summary":
            {"state":"completed","revision":0,"failure_class":null,"stop_reason":"end_turn"}})
    );
}

#[tokio::test(start_paused = true)]
async fn mcp_wait_a_tree_timeout_returns_the_counts() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "wait",
            json!({"target":ROOT,"tree":true,"timeout_ms":1500}),
        )
        .await;
    session.node_facts().await;
    let wait = session.request().await;
    assert_eq!(
        wait.params,
        json!({"root":ROOT,"tree":true,"timeout_ms":500})
    );
    wait.refuse("wait_timeout", json!({"queued":2,"running":0}));
    let reply = session.reply().await;
    assert_eq!(
        *structured(&reply),
        json!({"settled":false,"timed_out":true,"queued":2,"running":0})
    );
}

#[tokio::test(start_paused = true)]
async fn mcp_events_with_a_filter_carry_after_forward_to_a_later_match() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "events",
            json!({"target":A,"types":["turn.ended"],"wait_ms":90_000}),
        )
        .await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let mut afters = Vec::new();
    for step in 1..=3_u64 {
        let request = session.request().await;
        afters.push(request.params["after"].clone());
        assert_eq!(request.params["types"], json!(["turn.ended"]));
        let bound = request.params["wait_ms"].as_u64().expect("bound");
        let at = Instant::now() + Duration::from_millis(bound);
        if step < 3 {
            request.ok_at(at, empty_page("events", step * 1000));
        } else {
            request.ok(json!({"events":[{"seq":2500,"type":"turn.ended"}],
                "next_after":2500,"more":false,"earliest_seq":1}));
        }
    }
    let reply = session.reply().await;
    assert_eq!(structured(&reply)["events"][0]["seq"], 2500);
    assert_eq!(afters, [Value::Null, json!(1000), json!(2000)]);
}

#[tokio::test(start_paused = true)]
async fn mcp_wait_past_thirty_seconds_steps_on_fresh_connections_with_progress() {
    for token in [Some("p1"), None] {
        let mut session = start(ROOT);
        session.init().await;
        let arguments = json!({"target":format!("{A}/1"),"timeout_ms":70_000});
        match token {
            Some(token) => session.call_with_token(1, "wait", arguments, token).await,
            None => session.call(1, "wait", arguments).await,
        }
        session.node_facts().await;
        session.request().await.ok(session_status(A, ROOT, 1));
        let mut steps = 0;
        let mut progress = Vec::new();
        let mut sink = String::new();
        loop {
            tokio::select! {
                request = session.daemon.recv() => {
                    let request = request.expect("request");
                    steps += 1;
                    let bound = request.params["timeout_ms"].as_u64().expect("bound");
                    assert!(bound <= 30_000);
                    request.refuse_at(Instant::now() + Duration::from_millis(bound),
                        "wait_timeout", json!({}));
                }
                line = session.output.read_line(&mut sink) => {
                    line.expect("read");
                    let line: Value = serde_json::from_str(&sink).expect("JSON");
                    sink.clear();
                    if line["method"] != "notifications/progress" {
                        assert_eq!(structured(&line)["timed_out"], true, "{line}");
                        break;
                    }
                    assert_eq!(line["params"]["progressToken"], "p1");
                    assert_eq!(line["params"]["total"], 70_000);
                    progress.push(line["params"]["progress"].as_u64().expect("progress"));
                }
            }
        }
        assert!(steps >= 2, "{steps}");
        match token {
            Some(_) => {
                // §5.2: one notification after each step without a result.
                assert_eq!(progress.len(), steps, "{progress:?}");
                assert!(
                    progress.windows(2).all(|pair| pair[0] < pair[1]),
                    "{progress:?}"
                );
            }
            None => assert!(progress.is_empty()),
        }
    }
}

#[tokio::test(start_paused = true)]
async fn mcp_wait_cancelled_mid_wait_closes_its_connection_and_answers_nothing() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":60_000}),
        )
        .await;
    session.call(2, "status", json!({})).await;
    session.node_facts().await;
    session.request().await.ok(session_status(A, ROOT, 1));
    let wait = session.request().await;
    let at = Instant::now();
    session.cancel(1).await;
    // The next call starts at once, on the connection the wait freed.
    let next = session.request().await;
    assert_eq!(next.method, "status");
    assert_eq!(at.elapsed(), Duration::ZERO);
    assert!(wait.closed());
    next.ok(root_status());
    assert_eq!(session.reply().await["id"], 2, "call 1 got no response");
}

// --------------------------------------------------------- unwatched drains

/// One unwatched read held by the daemon: the call and the arguments, and
/// the C1 requests before the held one (answered by `prepare`).
async fn held_read(session: &mut Session, name: &str, arguments: Value) -> Request {
    session.call(1, name, arguments).await;
    session.node_facts().await;
    loop {
        let request = session.request().await;
        match (name, request.method) {
            ("capabilities", "models") | ("status", "status") => return request,
            ("events" | "mailbox", method) if method == name => return request,
            (_, "status") => request.ok(session_status(A, ROOT, 1)),
            (_, "daemon/status") => {
                request.ok(json!({"harness_processes":{"limit":8,"in_use":1}}));
            }
            _ => panic!("unexpected {}", request.method),
        }
    }
}

/// One unwatched read held by the daemon, then cancelled three times or
/// left to its D: no response for it, its connection kept until its reply,
/// the next call started only then, and one connection at a time.
async fn drain_case(name: &str, arguments: Value, held_method: &str, expire: bool) {
    let mut session = start(ROOT);
    session.init().await;
    let held = held_read(&mut session, name, arguments).await;
    assert_eq!(held.method, held_method);
    if held.method != "status" && held.method != "models" {
        assert_eq!(held.params["wait_ms"], 0, "{name}");
    }
    session.call(2, "status", json!({})).await;
    if expire {
        // D passes: answered at D, the read drains on.
        let reply = session.reply().await;
        assert_eq!(reply["id"], 1);
        assert_eq!(error_kind(&reply), "daemon_unreachable");
        // Call 2 expires behind the drain.
        let expired = session.reply().await;
        assert_eq!(error_kind(&expired), "expired");
        session.call(3, "status", json!({})).await;
    } else {
        for _ in 0..3 {
            session.cancel(1).await;
        }
    }
    assert_eq!(session.ping(9).await["id"], 9, "{name}: no response");
    assert!(!held.closed(), "{name}: the connection is kept");
    assert!(!session.requested(), "{name}: the next call waits");
    held.ok(json!({"events":[],"notices":[],"next_after":0,"more":false}));
    let next = session.request().await;
    assert_eq!(next.method, "status", "{name}");
    next.ok(root_status());
    let reply = session.reply().await;
    assert_eq!(reply["id"], if expire { 3 } else { 2 }, "{name}: {reply}");
    assert_eq!(
        session.peak.load(Ordering::SeqCst),
        1,
        "{name}: one connection at a time"
    );
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_capabilities_holds_its_connection_until_models_replies() {
    drain_case("capabilities", json!({}), "models", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_capabilities_holds_its_connection_until_models_replies() {
    drain_case("capabilities", json!({}), "models", true).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_status_holds_its_connection_until_its_reply() {
    drain_case("status", json!({"target":A}), "status", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_status_holds_its_connection_until_its_reply() {
    drain_case("status", json!({"target":A}), "status", true).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_zero_wait_events_page_holds_its_connection() {
    drain_case("events", json!({"target":A}), "events", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_zero_wait_events_page_holds_its_connection() {
    drain_case("events", json!({"target":A}), "events", true).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_zero_wait_mailbox_page_holds_its_connection() {
    drain_case("mailbox", json!({}), "mailbox", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_zero_wait_mailbox_page_holds_its_connection() {
    drain_case("mailbox", json!({}), "mailbox", true).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_short_events_wait_first_step_holds_its_connection() {
    drain_case("events", json!({"target":A,"wait_ms":500}), "events", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_short_events_wait_first_step_holds_its_connection() {
    drain_case("events", json!({"target":A,"wait_ms":500}), "events", true).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_short_mailbox_wait_first_step_holds_its_connection() {
    drain_case("mailbox", json!({"wait_ms":500}), "mailbox", false).await;
}

#[tokio::test(start_paused = true)]
async fn mcp_drain_expired_short_mailbox_wait_first_step_holds_its_connection() {
    drain_case("mailbox", json!({"wait_ms":500}), "mailbox", true).await;
}

// ------------------------------------------------------------------ node

#[tokio::test(start_paused = true)]
async fn mcp_node_a_session_outside_every_tree_is_not_authorized() {
    let mut session = start(A);
    session.init().await;
    session.call(1, "status", json!({})).await;
    let request = session.request().await;
    assert_eq!(request.params, json!({"session":A,"limit":1}));
    request.ok(json!({"session_id":A,"root":null,"parent":null,"depth":0}));
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "not_authorized");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "not_in_tree");
}

#[tokio::test(start_paused = true)]
async fn mcp_scope_a_session_node_refuses_its_sibling_and_parent() {
    let mut session = start(A);
    session.init().await;
    session.call(1, "status", json!({"target":B})).await;
    session.request().await.ok(session_status(A, ROOT, 1));
    session.request().await.ok(session_status(B, ROOT, 1));
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "out_of_scope");
    assert_eq!(
        structured(&reply)["error"]["data"],
        json!({"target":B,"node":A})
    );
    session.call(2, "status", json!({"target":ROOT})).await;
    assert_eq!(error_kind(&session.reply().await), "out_of_scope");
    assert!(!session.requested());
}

#[tokio::test(start_paused = true)]
async fn mcp_guard_marker_refuses_every_call_without_contacting_the_daemon() {
    let mut session = start_with(
        ROOT,
        Authority::Handle(HANDLE.to_owned()),
        true,
        frame::Limits {
            complete_within: frame::COMPLETE_WITHIN,
            max_line: frame::MAX_LINE,
        },
    );
    session.init().await;
    session.call(1, "status", json!({})).await;
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "not_authorized");
    assert_eq!(
        structured(&reply)["error"]["data"]["reason"],
        "under_via_agent"
    );
    assert!(!session.requested());
    assert_eq!(session.elapsed(), Duration::ZERO);
}

// ------------------------------------------------------------------ guard

/// One process: pid, parent or error, exe or error.
type Entry = (
    u32,
    Result<u32, io::ErrorKind>,
    Result<guard::FileId, io::ErrorKind>,
);

/// An injected process table.
struct Table(Vec<Entry>);

impl guard::ProcTable for Table {
    fn parent(&self, pid: u32) -> io::Result<u32> {
        self.0
            .iter()
            .find(|entry| entry.0 == pid)
            .map_or(Err(io::ErrorKind::NotFound.into()), |entry| {
                entry.1.map_err(io::Error::from)
            })
    }

    fn exe(&self, pid: u32) -> io::Result<guard::FileId> {
        self.0
            .iter()
            .find(|entry| entry.0 == pid)
            .map_or(Err(io::ErrorKind::NotFound.into()), |entry| {
                entry.2.map_err(io::Error::from)
            })
    }
}

const VIA: guard::FileId = (1, 42);
const OTHER: guard::FileId = (1, 7);

fn walk(entries: Vec<Entry>, daemon: Option<u32>) -> bool {
    let mut table = vec![(100, Ok(50), Ok(VIA))];
    table.extend(entries);
    guard::Guard::with(Box::new(Table(table)), 100).refuses(daemon)
}

#[test]
fn mcp_guard_an_unreadable_exe_is_passed_over() {
    use io::ErrorKind::PermissionDenied;
    // sshd or sudo of another user, then the user's shell: served.
    assert!(!walk(
        vec![
            (50, Ok(40), Err(PermissionDenied)),
            (40, Ok(1), Ok(OTHER)),
            (1, Ok(0), Ok(OTHER))
        ],
        Some(999)
    ));
    // The same above a VIA anchor: refused by the executable rule.
    assert!(walk(
        vec![(50, Ok(40), Err(PermissionDenied)), (40, Ok(1), Ok(VIA))],
        Some(999)
    ));
    // The connected daemon's pid above it: refused.
    assert!(walk(
        vec![
            (50, Ok(30), Err(PermissionDenied)),
            (30, Ok(1), Err(PermissionDenied))
        ],
        Some(30)
    ));
}

#[test]
fn mcp_guard_an_unreadable_or_vanished_stat_ends_the_walk_unrefused() {
    use io::ErrorKind::{NotFound, PermissionDenied};
    // `hidepid`: the parent's stat is unreadable; a VIA anchor above is unseen.
    assert!(!walk(
        vec![(50, Err(PermissionDenied), Ok(OTHER)), (40, Ok(1), Ok(VIA))],
        Some(40)
    ));
    // A vanished ancestor.
    assert!(!walk(vec![(50, Err(NotFound), Err(NotFound))], Some(40)));
    // A cycle in a hostile table is bounded.
    assert!(!walk(
        vec![(50, Ok(60), Ok(OTHER)), (60, Ok(50), Ok(OTHER))],
        None
    ));
}

#[tokio::test(start_paused = true)]
async fn mcp_authority_a_missing_handle_refuses_every_call() {
    let mut session = start_with(ROOT, Authority::Unusable("no_handle"), false, limits());
    session.init().await;
    session.call(1, "status", json!({})).await;
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "not_authorized");
    assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_handle");
}

// ----------------------------------------------------------------- result

#[test]
fn mcp_result_final_text_is_cut_at_a_utf8_boundary() {
    let envelope = json!({"final_text":"aé€b","state":"completed"});
    let cut = super::exec::truncated(envelope.clone(), 4);
    assert_eq!(cut["final_text"], "aé");
    assert_eq!(cut["final_text_truncated"], json!({"bytes":7,"kept":3}));
    assert_eq!(super::exec::truncated(envelope.clone(), 7), envelope);
}

// ------------------------------------------------------ the real transport

/// A scripted daemon on a real Unix socket in a private runtime directory;
/// records every method sent to it and counts accepted connections. With
/// `hold`, the daemon/status of that index (0-based, over all
/// connections) is answered only once `release` is notified, and whether
/// that reply reached a connection the server still had open is kept in
/// `delivered`.
struct ScriptedSocket {
    _dir: tempfile::TempDir,
    paths: crate::client::Paths,
    methods: Arc<std::sync::Mutex<Vec<String>>>,
    accepted: Arc<AtomicUsize>,
    release: Arc<tokio::sync::Notify>,
    delivered: Arc<std::sync::Mutex<Option<bool>>>,
    /// While set, every connection is closed after its first line, before
    /// any reply: a daemon whose socket slots are all taken.
    refusing: Arc<std::sync::atomic::AtomicBool>,
}

/// Answers `hello` and `daemon/status` with what `replies` builds from the
/// method, its params and the server's own Store path.
fn scripted_socket(
    replies: impl Fn(&str, &Value, &str) -> Value + Send + Sync + 'static,
) -> ScriptedSocket {
    scripted_socket_holding(None, replies)
}

fn scripted_socket_holding(
    hold: Option<usize>,
    replies: impl Fn(&str, &Value, &str) -> Value + Send + Sync + 'static,
) -> ScriptedSocket {
    use std::os::unix::fs::DirBuilderExt as _;
    let dir = tempfile::tempdir().expect("temp dir");
    let runtime = dir.path().join("runtime");
    let state = dir.path().join("state");
    for path in [&runtime, &state] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .expect("dir");
    }
    let store = state.join("store.sqlite3").display().to_string();
    let listener = tokio::net::UnixListener::bind(runtime.join("via.sock")).expect("bind");
    let methods = Arc::new(std::sync::Mutex::new(Vec::new()));
    let accepted = Arc::new(AtomicUsize::new(0));
    let delivered = Arc::new(std::sync::Mutex::new(None));
    let release = Arc::new(tokio::sync::Notify::new());
    let statuses = Arc::new(AtomicUsize::new(0));
    let refusing = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let replies = Arc::new(replies);
    let daemon = (
        Arc::clone(&methods),
        Arc::clone(&accepted),
        Arc::clone(&release),
        Arc::clone(&delivered),
        Arc::clone(&refusing),
    );
    tokio::spawn(async move {
        let (seen, accepted, release, delivered, refusing) = daemon;
        while let Ok((stream, _)) = listener.accept().await {
            accepted.fetch_add(1, Ordering::SeqCst);
            let (seen, delivered, release, statuses, replies, store, refusing) = (
                Arc::clone(&seen),
                Arc::clone(&delivered),
                Arc::clone(&release),
                Arc::clone(&statuses),
                Arc::clone(&replies),
                store.clone(),
                Arc::clone(&refusing),
            );
            tokio::spawn(async move {
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let request: Value = serde_json::from_str(&line).expect("request");
                    let method = request["method"].as_str().unwrap_or_default().to_owned();
                    seen.lock().expect("methods").push(method.clone());
                    if refusing.load(Ordering::SeqCst) {
                        break;
                    }
                    let paused = method == "daemon/status"
                        && Some(statuses.fetch_add(1, Ordering::SeqCst)) == hold;
                    if paused {
                        release.notified().await;
                    }
                    let mut reply = replies(&method, &request["params"], &store);
                    reply["jsonrpc"] = json!("2.0");
                    reply["id"] = request["id"].clone();
                    let mut bytes = serde_json::to_vec(&reply).expect("encode");
                    bytes.push(b'\n');
                    // A peer that closed makes the write fail (EPIPE).
                    let written = write.write_all(&bytes).await.is_ok();
                    if paused {
                        *delivered.lock().expect("delivered") = Some(written);
                    }
                    if !written {
                        break;
                    }
                }
            });
        }
    });
    ScriptedSocket {
        _dir: dir,
        paths: crate::client::Paths { state, runtime },
        methods,
        accepted,
        release,
        delivered,
        refusing,
    }
}

/// An open gate 5 s long that is never cancelled.
fn gate() -> Gate {
    // A dropped sender reads as never cancelled.
    let (_, cancelled) = tokio::sync::watch::channel(false);
    Gate {
        deadline: Instant::now() + Duration::from_secs(5),
        cancelled,
    }
}

impl ScriptedSocket {
    fn methods(&self) -> Vec<String> {
        self.methods.lock().expect("methods").clone()
    }

    /// The real transport over this socket, with `table` for the guard.
    fn socket(&self, table: Table) -> super::daemon::Socket {
        super::daemon::Socket {
            paths: crate::client::Paths {
                state: self.paths.state.clone(),
                runtime: self.paths.runtime.clone(),
            },
            guard: guard::Guard::with(Box::new(table), 100),
        }
    }
}

/// Row 7: when the guard refuses, a version-mismatched `hello` (one that
/// names no `daemon_pid`) is followed by no `daemon/stop`: the ancestry
/// rule runs after every `hello`, with the socket peer's pid.
#[tokio::test]
async fn mcp_guard_runs_after_a_mismatched_hello_before_any_restart_traffic() {
    let daemon = scripted_socket(|method, _, store| match method {
        "hello" => json!({"error":{"code":-32001,"message":"versions differ",
            "data":{"kind":"version_mismatch","store_path":store}}}),
        _ => json!({"result":{"stopping":true}}),
    });
    // This test process is the scripted daemon, and the server's parent.
    let table = Table(vec![(
        100,
        Ok(std::process::id()),
        Err(io::ErrorKind::NotFound),
    )]);
    let result = super::daemon::request(
        &daemon.socket(table),
        "status",
        json!({}),
        false,
        gate(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .await;
    assert_eq!(result.err(), Some(Failure::UnderVia));
    assert_eq!(
        daemon.methods(),
        ["hello"],
        "no daemon/stop after the refusal"
    );
}

/// Row 23: as the CLI, every normal `hello` is followed by `daemon/status`
/// on the same connection; a daemon on another Store gets no request.
#[tokio::test]
async fn mcp_daemon_a_daemon_on_another_store_gets_no_request() {
    let other = tempfile::tempdir().expect("temp dir");
    let elsewhere = other.path().join("store.sqlite3").display().to_string();
    let daemon = scripted_socket(move |method, _, _| match method {
        "hello" => json!({"result":{"api_version":1,"daemon_pid":1}}),
        _ => json!({"result":{"store_path":elsewhere}}),
    });
    let socket = daemon.socket(Table(vec![]));
    let result = super::daemon::request(
        &socket,
        "status",
        json!({}),
        false,
        gate(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .await;
    assert_eq!(result.err(), Some(Failure::OtherStore));
    assert_eq!(daemon.methods(), ["hello", "daemon/status"]);
    // A daemon on this server's Store is served.
    let same = scripted_socket(|method, _, store| match method {
        "hello" => json!({"result":{"api_version":1,"daemon_pid":1}}),
        "daemon/status" => json!({"result":{"store_path":store}}),
        _ => json!({"result":{"ok":true}}),
    });
    let socket = same.socket(Table(vec![]));
    let result = super::daemon::request(
        &socket,
        "status",
        json!({}),
        false,
        gate(),
        &std::sync::atomic::AtomicBool::new(false),
    )
    .await;
    assert_eq!(result, Ok(Ok(json!({"ok":true}))));
    assert_eq!(same.methods(), ["hello", "daemon/status", "status"]);
}

/// Row 13: `children` passes an empty `label` to C1 `list`, which matches
/// it; past C1's 120 bytes the label is refused, naming the field.
#[tokio::test(start_paused = true)]
async fn mcp_children_an_empty_label_is_a_filter() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "children", json!({"label":""})).await;
    session.node_facts().await;
    let list = session.request().await;
    assert_eq!(list.method, "list");
    assert_eq!(list.params, json!({"parent":ROOT,"label":""}));
    list.ok(json!({"sessions":[],"next_cursor":null}));
    assert_eq!(session.reply().await["result"]["isError"], false);
    session
        .call(2, "children", json!({"label":"x".repeat(121)}))
        .await;
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "invalid_params");
    assert_eq!(structured(&reply)["error"]["data"]["field"], "label");
}

/// A tree daemon on [`ScriptedSocket`]: this Store, the root, session A.
fn tree_daemon(method: &str, params: &Value, store: &str) -> Value {
    match method {
        "hello" => json!({"result":{"api_version":1,"daemon_pid":1}}),
        "daemon/status" => json!({"result":{"store_path":store}}),
        "status" if params.get("root").is_some() => json!({"result": root_status()}),
        "status" => json!({"result": session_status(A, ROOT, 1)}),
        _ => json!({"result":{}}),
    }
}

/// The real server over the real transport and `daemon`'s socket.
fn served_by(daemon: &ScriptedSocket) -> Session {
    let context = Context::new(
        daemon.socket(Table(vec![])),
        parse_target(ROOT).expect("node"),
        Authority::Handle(HANDLE.to_owned()),
        false,
    );
    let (input, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, output) = tokio::io::duplex(64 * 1024 * 1024);
    let (server_err, errors) = tokio::io::duplex(1024 * 1024);
    let server = tokio::spawn(serve(
        Arc::new(context),
        server_in,
        Stdout::Writer(Box::new(server_out)),
        server_err,
        limits(),
    ));
    // Unused: requests go to the socket.
    let (_, idle) = mpsc::channel(1);
    Session {
        input: Some(input),
        output: BufReader::new(output),
        stderr: BufReader::new(errors),
        daemon: idle,
        server,
        peak: Arc::new(AtomicUsize::new(0)),
        opens: Arc::new(AtomicUsize::new(0)),
        started: Instant::now(),
    }
}

/// N1 (round 2) on real sockets: a `wait` whose connection's Store check
/// the daemon holds, stopped by a cancellation or by D (2 s): after a
/// ping barrier with call 2 queued, no other connection was made; the
/// check's reply reaches the still-open connection; `wait` is never sent;
/// and call 2 runs after.
async fn store_check_held_on_real_sockets(cancel: bool) {
    // daemon/status 0 and 1: the node and scope reads; 2: the wait's.
    let daemon = scripted_socket_holding(Some(2), tree_daemon);
    let mut session = served_by(&daemon);
    session.init().await;
    let timeout_ms = if cancel { 60_000 } else { 2_000 };
    session
        .call(
            1,
            "wait",
            json!({"target":format!("{A}/1"),"timeout_ms":timeout_ms}),
        )
        .await;
    let statuses = || {
        daemon
            .methods()
            .iter()
            .filter(|method| *method == "daemon/status")
            .count()
    };
    let by = std::time::Instant::now() + Duration::from_secs(20);
    while statuses() < 3 {
        assert!(std::time::Instant::now() < by, "{:?}", daemon.methods());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    if cancel {
        session.cancel(1).await;
    } else {
        let reply = session.reply().await;
        assert_eq!(error_kind(&reply), "daemon_unreachable", "answered at D");
    }
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9, "no answer to call 1");
    assert_eq!(
        daemon.accepted.load(Ordering::SeqCst),
        3,
        "no new connection"
    );
    daemon.release.notify_one();
    let reply = session.reply().await;
    assert_eq!(reply["id"], 2);
    assert_eq!(
        *daemon.delivered.lock().expect("delivered"),
        Some(true),
        "the check's connection was kept until its reply"
    );
    let methods = daemon.methods();
    assert!(
        !methods.iter().any(|method| method == "wait"),
        "{methods:?}"
    );
}

#[tokio::test]
async fn mcp_store_check_of_a_cancelled_wait_drains_on_one_real_socket() {
    store_check_held_on_real_sockets(true).await;
}

#[tokio::test]
async fn mcp_store_check_held_past_d_drains_on_one_real_socket() {
    store_check_held_on_real_sockets(false).await;
}

/// Review crit-mcp-m1 row 3: every socket slot stays taken until D (2 s):
/// three servers poll the same refusing daemon at once, each through the
/// real transport and its call's executor. Each call is answered at its
/// D, no later than half a second after, `daemon_unreachable` with
/// `no_socket`; nothing but `hello` reached the daemon. Once slots free
/// up, each server's next call is served.
#[tokio::test]
async fn mcp_deadline_contention_through_d_ends_each_poller_at_d_with_no_socket() {
    let daemon = scripted_socket(tree_daemon);
    daemon.refusing.store(true, Ordering::SeqCst);
    let mut sessions = Vec::new();
    for _ in 0..3 {
        let mut session = served_by(&daemon);
        session.init().await;
        sessions.push(session);
    }
    let admitted = std::time::Instant::now();
    for session in &mut sessions {
        session
            .call(
                1,
                "wait",
                json!({"target":format!("{A}/1"),"timeout_ms":2_000}),
            )
            .await;
    }
    for session in &mut sessions {
        let reply = session.reply().await;
        let elapsed = admitted.elapsed();
        assert_eq!(reply["id"], 1);
        assert_eq!(error_kind(&reply), "daemon_unreachable", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["reason"], "no_socket");
        assert!(
            elapsed >= Duration::from_secs(2) && elapsed < Duration::from_millis(2_500),
            "{elapsed:?}"
        );
    }
    let methods = daemon.methods();
    assert!(
        methods.len() >= 3 * 4 && methods.iter().all(|method| method == "hello"),
        "each poller retried, and sent only hello: {methods:?}"
    );
    daemon.refusing.store(false, Ordering::SeqCst);
    for session in &mut sessions {
        session.call(2, "status", json!({})).await;
        let reply = session.reply().await;
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    }
    let methods = daemon.methods();
    assert!(
        !methods.iter().any(|method| method == "wait"),
        "{methods:?}"
    );
}

// ------------------------------------------------------- mutations (M2)

/// The working directory every `delegate` here names.
const CWD: &str = "/work";

fn delegate_args(key: &str) -> Value {
    json!({"key": key, "prompt": "do it", "cwd": CWD, "model": "fake", "harness": "fake",
        "wall_ms": 5000, "label": "worker"})
}

/// The `spawn` a root node sends for [`delegate_args`].
fn spawn_params(key: &str) -> Value {
    json!({"prompt": "do it", "cwd": CWD, "model": "fake", "harness": "fake",
        "deadlines": {"wall_ms": 5000}, "label": "worker",
        "handle": super::child::handle(HANDLE, ROOT, key), "parent": ROOT,
        "parent_handle": HANDLE, "idempotency_key": key})
}

fn receipt(session: &str) -> Value {
    json!({"session_id": session, "turn": format!("{session}/1"), "state": "queued",
        "route": "fake", "adapter_version": "0", "vendor_version": null,
        "version_status": "tested", "capabilities": {}, "parent": ROOT, "root": ROOT,
        "depth": 1, "effective": {"model": "fake"}, "warnings": []})
}

/// The text of every stdout line and every stderr byte so far.
async fn transcript(session: &mut Session, lines: &[Value]) -> String {
    let mut text = lines.iter().fold(String::new(), |mut text, line| {
        text.push_str(&line.to_string());
        text.push('\n');
        text
    });
    // The server has written its stderr lines by the time their replies came.
    let mut stderr = Vec::new();
    while let Ok(Ok(read)) = timeout(
        Duration::from_millis(1),
        tokio::io::AsyncReadExt::read_buf(&mut session.stderr, &mut stderr),
    )
    .await
    {
        if read == 0 {
            break;
        }
    }
    text.push_str(&String::from_utf8_lossy(&stderr));
    text
}

/// Answers the scope read of `session`, a child of the root at depth 1.
async fn scoped(session: &mut Session, id: &str) {
    let request = session.request().await;
    assert_eq!(request.method, "status");
    assert_eq!(request.params, json!({"session": id, "limit": 1}));
    request.ok(session_status(id, ROOT, 1));
}

/// Roadmap §M2: `delegate` without `key` is `invalid_params` naming it,
/// and `delegation` (M4's) is an unknown argument; nothing is sent.
#[tokio::test(start_paused = true)]
async fn mcp_delegate_without_key_is_invalid_params_and_sends_nothing() {
    let mut session = start(ROOT);
    session.init().await;
    let mut without = delegate_args("k");
    without.as_object_mut().expect("object").remove("key");
    let mut delegation = delegate_args("k");
    delegation["delegation"] = json!(true);
    for (id, arguments, field) in [
        (1, without, "key"),
        (2, delegation, "delegation"),
        (
            3,
            json!({"key": "has space", "prompt": "p", "cwd": CWD, "model": "m"}),
            "key",
        ),
        (
            4,
            json!({"key": "k", "prompt": "p", "cwd": "rel", "model": "m"}),
            "cwd",
        ),
        (5, json!({"key": "k", "prompt": "p", "cwd": CWD}), "model"),
        (
            6,
            json!({"key": "k", "prompt": "p", "cwd": CWD, "model": "m",
                "bound": {"mode": "full", "other": 1}}),
            "bound",
        ),
    ] {
        session.call(id, "delegate", arguments).await;
        let reply = session.line().await;
        assert_eq!(error_kind(&reply), "invalid_params", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["field"], field);
    }
    assert!(!session.requested(), "nothing sent");
}

/// §3.2: `spawn` with `parent` = the node, `parent_handle` = the
/// authority, `idempotency_key` = `key` and the derived child handle; a
/// repeat sends the byte-identical `spawn`. Neither handle appears in any
/// output.
#[tokio::test(start_paused = true)]
async fn mcp_delegate_spawns_under_the_node_with_the_derived_handle() {
    let mut session = start(ROOT);
    session.init().await;
    let mut lines = Vec::new();
    let mut sent = Vec::new();
    for id in [1, 2] {
        session.call(id, "delegate", delegate_args("k1")).await;
        if id == 1 {
            session.node_facts().await;
        }
        let spawn = session.request().await;
        assert_eq!(spawn.method, "spawn");
        sent.push(serde_json::to_vec(&spawn.params).expect("encode"));
        assert_eq!(spawn.params, spawn_params("k1"));
        spawn.ok(receipt(A));
        let reply = session.reply().await;
        assert_eq!(
            *structured(&reply),
            json!({"session": A, "turn": format!("{A}/1"), "state": "queued", "parent": ROOT,
                "root": ROOT, "depth": 1, "route": "fake", "effective": {"model": "fake"},
                "warnings": [], "key": "k1"}),
        );
        lines.push(reply);
    }
    assert_eq!(sent[0], sent[1], "the repeat is byte-identical");
    // A refusal's error line, then a scan of everything written.
    session.call(3, "delegate", delegate_args("k2")).await;
    session.request().await.refuse(
        "idempotency_conflict",
        json!({"kind2": "idempotency_conflict"}),
    );
    lines.push(session.reply().await);
    let text = transcript(&mut session, &lines).await;
    for secret in [
        HANDLE.to_owned(),
        super::child::handle(HANDLE, ROOT, "k1"),
        super::child::handle(HANDLE, ROOT, "k2"),
    ] {
        assert!(!text.contains(&secret), "a handle was written");
    }
    assert!(
        text.contains("delegate: spawn: idempotency_conflict"),
        "{text}"
    );
}

/// Roadmap §M2: the daemon's refusals pass through with their `data`.
#[tokio::test(start_paused = true)]
async fn mcp_delegate_refusals_pass_through_with_their_data() {
    let mut session = start(ROOT);
    session.init().await;
    let cases = [
        (
            "bound_exceeds_parent",
            json!({"dimension": "unstated", "governing": ROOT}),
        ),
        ("tree_limit", json!({"limit": "max_depth"})),
        (
            "tree_deadline_passed",
            json!({"deadline_at": "2026-01-01T00:00:00Z"}),
        ),
    ];
    for (id, (kind, data)) in (1..).zip(cases) {
        session.call(id, "delegate", delegate_args("k")).await;
        if id == 1 {
            session.node_facts().await;
        }
        session.request().await.refuse(kind, data.clone());
        let reply = session.reply().await;
        assert_eq!(error_kind(&reply), kind);
        assert_eq!(structured(&reply)["error"]["data"], data);
    }
}

/// A mutation held by the daemon, cancelled three times with a `status`
/// queued behind it: no response, its connection drains, the queued call
/// starts only after the reply, and the server never holds a second
/// connection. Returns the opens before the held request.
async fn cancelled_mutation_drains(session: &mut Session, held: Request) {
    for _ in 0..3 {
        session.cancel(1).await;
    }
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9, "no answer to call 1");
    assert!(!held.closed(), "the mutation drains");
    assert!(!session.requested(), "the queued call waits for the drain");
    held.ok(json!({}));
    session.request().await.ok(root_status());
    assert_eq!(session.reply().await["id"], 2);
    assert_eq!(session.peak.load(Ordering::SeqCst), 1, "one connection");
}

/// Roadmap §M2: a `delegate` cancelled after the daemon took it drains,
/// and its repeat sends the same `spawn`, which the daemon replays.
#[tokio::test(start_paused = true)]
async fn mcp_delegate_cancelled_after_sending_drains_and_its_repeat_sends_the_same_spawn() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "delegate", delegate_args("k1")).await;
    session.node_facts().await;
    let spawn = session.request().await;
    let first = spawn.params.clone();
    cancelled_mutation_drains(&mut session, spawn).await;
    session.call(3, "delegate", delegate_args("k1")).await;
    let repeat = session.request().await;
    assert_eq!(repeat.params, first);
    repeat.ok(receipt(A));
    assert_eq!(structured(&session.reply().await)["session"], A);
}

/// Roadmap §M2: cancellation during a blocked plain `close` and a blocked
/// `steer` sends no response and keeps one connection until the reply.
#[tokio::test(start_paused = true)]
async fn mcp_drain_cancelled_close_and_steer_hold_one_connection() {
    for (name, arguments, method) in [
        (
            "close",
            json!({"session": A, "deadline_ms": 60_000}),
            "close",
        ),
        (
            "send",
            json!({"key": "k", "session": A, "prompt": "more", "mode": "steer"}),
            "steer",
        ),
    ] {
        let mut session = start(ROOT);
        session.init().await;
        session.call(1, name, arguments).await;
        session.node_facts().await;
        scoped(&mut session, A).await;
        let held = session.request().await;
        assert_eq!(held.method, method);
        cancelled_mutation_drains(&mut session, held).await;
    }
}

/// The end of a server whose mutation is being drained.
#[derive(Clone, Copy)]
enum Shutdown {
    Eof,
    Framing,
}

/// §5.3 "D then shutdown": `name` sends `method`, which the daemon holds
/// past D (`d` from admission): answered `outcome_unknown` with `data` at
/// D, the request drains, and `end` makes the server exit at once (0
/// after EOF; 1 ten seconds after a stalled line's first byte) while the
/// request is still in flight.
async fn held_past_d_then(
    name: &str,
    arguments: Value,
    method: &str,
    d: Duration,
    data: Value,
    end: Shutdown,
) {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, name, arguments).await;
    let admitted = Instant::now();
    session.node_facts().await;
    if method != "spawn" {
        scoped(&mut session, A).await;
    }
    let held = session.request().await;
    assert_eq!(held.method, method);
    let reply = session.reply().await;
    assert_eq!(admitted.elapsed(), d);
    assert_eq!(error_kind(&reply), "outcome_unknown", "{reply}");
    assert_eq!(structured(&reply)["error"]["data"], data);
    assert!(!held.closed(), "drained after D");
    session.call(2, "status", json!({})).await;
    assert_eq!(session.ping(9).await["id"], 9);
    assert!(!session.requested(), "nothing while it drains");
    let at = Instant::now();
    match end {
        Shutdown::Eof => {
            drop(session.input.take());
            assert_eq!(session.exit().await, 0);
            assert_eq!(at.elapsed(), Duration::ZERO, "exits at once");
        }
        Shutdown::Framing => {
            session.write(b"{\"jsonrpc\"").await;
            let code = session.exit().await;
            assert_eq!(code, 1);
            assert_eq!(
                at.elapsed(),
                frame::COMPLETE_WITHIN,
                "without waiting for the drain"
            );
        }
    }
    assert!(
        held.closed(),
        "the server is gone; the daemon still serves it"
    );
}

#[tokio::test(start_paused = true)]
async fn mcp_shutdown_a_close_held_past_d_is_outcome_unknown_then_eof_exits_at_once() {
    held_past_d_then(
        "close",
        json!({"session": A, "deadline_ms": 2000}),
        "close",
        Duration::from_secs(32),
        json!({"method": "close"}),
        Shutdown::Eof,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn mcp_shutdown_a_close_held_past_d_then_a_stalled_frame_exits_1_at_once() {
    held_past_d_then(
        "close",
        json!({"session": A}),
        "close",
        Duration::from_millis(via_core::DEFAULT_CLOSE_DEADLINE_MS) + super::tools::PLAIN_BOUND,
        json!({"method": "close"}),
        Shutdown::Framing,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn mcp_shutdown_a_delegate_held_past_d_is_outcome_unknown_then_eof_exits_at_once() {
    held_past_d_then(
        "delegate",
        delegate_args("k1"),
        "spawn",
        super::tools::PLAIN_BOUND,
        json!({"method": "spawn", "key": "k1"}),
        Shutdown::Eof,
    )
    .await;
}

#[tokio::test(start_paused = true)]
async fn mcp_shutdown_a_delegate_held_past_d_then_a_stalled_frame_exits_1_at_once() {
    held_past_d_then(
        "delegate",
        delegate_args("k1"),
        "spawn",
        super::tools::PLAIN_BOUND,
        json!({"method": "spawn", "key": "k1"}),
        Shutdown::Framing,
    )
    .await;
}

/// A connection lost after the `spawn` was written: `outcome_unknown`
/// with the key; a connection that never took it: `daemon_unreachable`.
#[tokio::test(start_paused = true)]
async fn mcp_delegate_whose_connection_is_lost_after_sending_is_outcome_unknown() {
    let mut session = start(ROOT);
    session.init().await;
    session.call(1, "delegate", delegate_args("k1")).await;
    session.node_facts().await;
    session
        .request()
        .await
        .fail_at(Instant::now(), Failure::Lost);
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "outcome_unknown");
    assert_eq!(
        structured(&reply)["error"]["data"],
        json!({"method": "spawn", "key": "k1"})
    );
}

/// §3.3 `queue`: `resume` with `op_key` = key + `/q` and the per-turn
/// parameters in C1's form.
#[tokio::test(start_paused = true)]
async fn mcp_send_queue_resumes_with_the_queue_key_and_turn_parameters() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "send",
            json!({"key": "k", "session": A, "prompt": "next", "bound": {"mode": "read_only"},
                "wall_ms": 10, "output_schema": null}),
        )
        .await;
    session.node_facts().await;
    scoped(&mut session, A).await;
    let resume = session.request().await;
    assert_eq!(resume.method, "resume");
    assert_eq!(
        resume.params,
        json!({"session": A, "handle": HANDLE, "prompt": "next", "op_key": "k/q",
            "bound": {"mode": "read_only"}, "deadlines": {"wall_ms": 10}, "output_schema": null})
    );
    resume.ok(
        json!({"turn": format!("{A}/2"), "state": "queued", "queue_position": 1,
        "effective": {"model": "fake"}, "warnings": []}),
    );
    assert_eq!(
        *structured(&session.reply().await),
        json!({"delivered_as": "queued", "turn": format!("{A}/2"), "state": "queued",
            "queue_position": 1, "effective": {"model": "fake"}, "warnings": [], "key": "k"})
    );
}

/// §3.3 `steer`: `steer` with `text`, `expect_turn` and `op_key` = key +
/// `/s`; a refusal is returned as it is.
#[tokio::test(start_paused = true)]
async fn mcp_send_steer_steers_with_the_steer_key() {
    let mut session = start(ROOT);
    session.init().await;
    let steer = json!({"key": "k", "session": A, "prompt": "more", "mode": "steer",
        "expect_turn": 1});
    session.call(1, "send", steer.clone()).await;
    session.node_facts().await;
    scoped(&mut session, A).await;
    let request = session.request().await;
    assert_eq!(request.method, "steer");
    assert_eq!(
        request.params,
        json!({"session": A, "handle": HANDLE, "text": "more", "op_key": "k/s",
            "expect_turn": 1})
    );
    request.ok(json!({"turn": format!("{A}/1"), "delivery": "injected"}));
    assert_eq!(
        *structured(&session.reply().await),
        json!({"delivered_as": "steered", "turn": format!("{A}/1"), "delivery": "injected",
            "key": "k"})
    );
    session.call(2, "send", steer).await;
    scoped(&mut session, A).await;
    session.request().await.refuse("no_active_turn", json!({}));
    assert_eq!(error_kind(&session.reply().await), "no_active_turn");
    assert!(!session.requested(), "steer never queues");
}

/// §3.3 `auto`: a steer refusal that delivered nothing is followed by the
/// keyed resume; any other outcome, an uncertain one included, is
/// returned and nothing is queued.
#[tokio::test(start_paused = true)]
async fn mcp_send_auto_queues_only_after_a_steer_that_delivered_nothing() {
    let mut session = start(ROOT);
    session.init().await;
    let auto = json!({"key": "k", "session": A, "prompt": "more", "mode": "auto"});
    let nothing = [
        ("no_active_turn", json!({})),
        ("unsupported_verb", json!({"verb": "steer"})),
        (
            "steer_failed",
            json!({"reason": "not_steerable", "delivery": "none"}),
        ),
    ];
    let mut id = 0;
    for (kind, data) in nothing {
        id += 1;
        session.call(id, "send", auto.clone()).await;
        if id == 1 {
            session.node_facts().await;
        }
        scoped(&mut session, A).await;
        let steer = session.request().await;
        assert_eq!(steer.method, "steer");
        assert_eq!(steer.params["op_key"], "k/s");
        steer.refuse(kind, data);
        let resume = session.request().await;
        assert_eq!(resume.method, "resume");
        assert_eq!(
            resume.params,
            json!({"session": A, "handle": HANDLE, "prompt": "more", "op_key": "k/q"})
        );
        resume.ok(
            json!({"turn": format!("{A}/2"), "state": "queued", "queue_position": 0,
            "effective": {}, "warnings": []}),
        );
        assert_eq!(
            structured(&session.reply().await)["delivered_as"],
            "queued",
            "{kind}"
        );
    }
    // An uncertain steer: returned, nothing queued.
    id += 1;
    session.call(id, "send", auto.clone()).await;
    scoped(&mut session, A).await;
    session.request().await.refuse(
        "steer_failed",
        json!({"reason": "not_delivered", "delivery": "uncertain"}),
    );
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "steer_failed");
    assert_eq!(structured(&reply)["error"]["data"]["delivery"], "uncertain");
    assert!(
        !session.requested(),
        "an uncertain steer is never followed by a resume"
    );
    // A delivered steer: steered.
    id += 1;
    session.call(id, "send", auto).await;
    scoped(&mut session, A).await;
    session
        .request()
        .await
        .ok(json!({"turn": format!("{A}/1"), "delivery": "injected"}));
    assert_eq!(
        structured(&session.reply().await)["delivered_as"],
        "steered"
    );
    assert!(!session.requested());
}

/// §3.3: per-turn parameters with `steer` or `auto`, and `expect_turn`
/// with `queue` or `auto`, are `invalid_params` naming the first; nothing
/// is sent.
#[tokio::test(start_paused = true)]
async fn mcp_send_per_turn_parameters_with_steer_or_auto_are_refused_naming_the_first() {
    let mut session = start(ROOT);
    session.init().await;
    let base = |mode: &str, extra: Value| {
        let mut arguments = json!({"key": "k", "session": A, "prompt": "p", "mode": mode});
        for (name, value) in extra.as_object().expect("object") {
            arguments[name] = value.clone();
        }
        arguments
    };
    for (id, arguments, field) in [
        (
            1,
            base("steer", json!({"bound": {"mode": "read_only"}})),
            "bound",
        ),
        (
            2,
            base("auto", json!({"bound": {"mode": "read_only"}})),
            "bound",
        ),
        (
            3,
            base("auto", json!({"max_steps": 3, "effort": "low"})),
            "effort",
        ),
        (4, base("auto", json!({"expect_turn": 1})), "expect_turn"),
        (5, base("queue", json!({"expect_turn": 1})), "expect_turn"),
        (6, base("sideways", json!({})), "mode"),
        (
            7,
            json!({"key": "k", "session": ROOT, "prompt": "p"}),
            "session",
        ),
    ] {
        session.call(id, "send", arguments).await;
        let reply = session.line().await;
        assert_eq!(error_kind(&reply), "invalid_params", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["field"], field, "{id}");
    }
    assert!(!session.requested(), "nothing sent");
}

/// §3.8: a plain `cancel` takes a turn address and no key; a tree cancel
/// needs one. Then the plain cancel sends the turn's number, so that a
/// repeat finds the same turn.
#[tokio::test(start_paused = true)]
async fn mcp_cancel_plain_takes_a_turn_address_and_sends_its_number() {
    let mut session = start(ROOT);
    session.init().await;
    for (id, arguments, field) in [
        (1, json!({"target": A}), "target"),
        (2, json!({"target": ROOT}), "target"),
        (3, json!({"target": format!("{A}/1"), "key": "k"}), "key"),
        (4, json!({"target": A, "tree": true}), "key"),
        (
            5,
            json!({"target": format!("{A}/1"), "tree": true, "key": "k"}),
            "target",
        ),
    ] {
        session.call(id, "cancel", arguments).await;
        let reply = session.line().await;
        assert_eq!(error_kind(&reply), "invalid_params", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["field"], field, "{id}");
    }
    assert!(!session.requested(), "nothing sent");
    let result = json!({"turn": format!("{A}/2"), "state": "cancelled", "already_terminal": true,
        "cancel": null});
    session
        .call(
            6,
            "cancel",
            json!({"target": format!("{A}/2"), "force_after_ms": 50}),
        )
        .await;
    session.node_facts().await;
    scoped(&mut session, A).await;
    let cancel = session.request().await;
    assert_eq!(cancel.method, "cancel");
    assert_eq!(
        cancel.params,
        json!({"session": A, "turn": 2, "handle": HANDLE, "force_after_ms": 50})
    );
    cancel.ok(result.clone());
    assert_eq!(*structured(&session.reply().await), result);
}

/// §6.3's self-target rule for a session node A: closing A, cancelling
/// A's own turn and sending to A are `out_of_scope` with nothing sent; a
/// tree cancel of A and a `delegate` under A are served. A root node's
/// `close` of itself is refused too, and its tree cancel served.
#[tokio::test(start_paused = true)]
async fn mcp_scope_the_node_takes_only_delegate_and_a_tree_cancel() {
    let mut session = start(A);
    session.init().await;
    let refused = [
        ("close", json!({"session": A})),
        ("close", json!({"session": A, "tree": true, "key": "k"})),
        ("cancel", json!({"target": format!("{A}/1")})),
        ("send", json!({"key": "k", "session": A, "prompt": "p"})),
        ("close", json!({"session": ROOT})),
        ("cancel", json!({"target": ROOT, "tree": true, "key": "k"})),
    ];
    for (id, (name, arguments)) in (1..).zip(refused) {
        session.call(id, name, arguments).await;
        if id == 1 {
            let facts = session.request().await;
            assert_eq!(facts.params, json!({"session": A, "limit": 1}));
            facts.ok(session_status(A, ROOT, 1));
        }
        let reply = session.reply().await;
        assert_eq!(error_kind(&reply), "out_of_scope", "{name} {reply}");
        assert!(!session.requested(), "nothing sent for {name}");
    }
    session
        .call(10, "cancel", json!({"target": A, "tree": true, "key": "t"}))
        .await;
    let cancel = session.request().await;
    assert_eq!(
        cancel.params,
        json!({"session": A, "tree": true, "handle": HANDLE, "op_key": "t"})
    );
    cancel.ok(json!({"operation": 1, "state": "done"}));
    assert_eq!(structured(&session.reply().await)["operation"], 1);
    session.call(11, "delegate", delegate_args("k")).await;
    let spawn = session.request().await;
    assert_eq!(spawn.params["parent"], A);
    assert_eq!(
        spawn.params["handle"],
        json!(super::child::handle(HANDLE, A, "k"))
    );
    spawn.ok(receipt(B));
    assert_eq!(structured(&session.reply().await)["session"], B);
    // A sibling's turn: read, then refused.
    session
        .call(12, "cancel", json!({"target": format!("{B}/1")}))
        .await;
    session.request().await.ok(session_status(B, ROOT, 1));
    assert_eq!(error_kind(&session.reply().await), "out_of_scope");

    let mut root = start(ROOT);
    root.init().await;
    root.call(1, "close", json!({"session": ROOT})).await;
    root.node_facts().await;
    assert_eq!(error_kind(&root.reply().await), "out_of_scope");
    root.call(
        2,
        "cancel",
        json!({"target": ROOT, "tree": true, "key": "t", "wait": true}),
    )
    .await;
    let cancel = root.request().await;
    assert_eq!(
        cancel.params,
        json!({"root": ROOT, "tree": true, "handle": HANDLE, "op_key": "t", "wait": true})
    );
}

/// §3.8: a plain `close` needs no key and sends the mode and deadline; a
/// tree close takes `key` as its `op_key`. D is the deadline plus 30 s.
#[tokio::test(start_paused = true)]
async fn mcp_close_plain_and_tree_send_their_params() {
    let mut session = start(ROOT);
    session.init().await;
    session
        .call(
            1,
            "close",
            json!({"session": A, "mode": "force", "deadline_ms": 2000}),
        )
        .await;
    session.node_facts().await;
    scoped(&mut session, A).await;
    let close = session.request().await;
    assert_eq!(
        close.params,
        json!({"session": A, "handle": HANDLE, "mode": "force", "deadline_ms": 2000})
    );
    close.refuse("children_open", json!({"open_children": 1}));
    let reply = session.reply().await;
    assert_eq!(error_kind(&reply), "children_open");
    assert_eq!(structured(&reply)["error"]["data"]["open_children"], 1);
    session
        .call(2, "close", json!({"session": A, "tree": true, "key": "t"}))
        .await;
    scoped(&mut session, A).await;
    let close = session.request().await;
    assert_eq!(
        close.params,
        json!({"session": A, "handle": HANDLE, "tree": true, "op_key": "t"})
    );
    for (id, arguments, field) in [
        (3, json!({"session": A, "key": "k"}), "key"),
        (4, json!({"session": A, "tree": true}), "key"),
        (5, json!({"session": format!("{A}/1")}), "session"),
        (6, json!({"session": A, "mode": "gentle"}), "mode"),
    ] {
        session.call(id, "close", arguments).await;
        let reply = session.line().await;
        assert_eq!(error_kind(&reply), "invalid_params", "{reply}");
        assert_eq!(structured(&reply)["error"]["data"]["field"], field);
    }
}
