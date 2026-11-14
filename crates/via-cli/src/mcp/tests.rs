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
    daemon::{Attempt, C1, Failure, Reply, until_hello},
    exec::{Authority, Context},
    frame, guard, serve,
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

/// The scripted daemon behind the C1 seam; counts requests in flight.
struct Fake {
    requests: mpsc::Sender<Request>,
    live: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
}

/// One request in flight while it lives.
struct Live(Arc<AtomicUsize>);

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl C1 for Fake {
    fn request(
        &self,
        method: &'static str,
        params: Value,
        _by: Instant,
    ) -> impl Future<Output = Result<Reply, Failure>> + Send {
        let requests = self.requests.clone();
        let live = Arc::clone(&self.live);
        let peak = Arc::clone(&self.peak);
        async move {
            let now = live.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            let _live = Live(live);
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
}

/// One served MCP session: the client's ends of stdio and the daemon's.
struct Session {
    input: Option<DuplexStream>,
    output: BufReader<DuplexStream>,
    daemon: mpsc::Receiver<Request>,
    server: JoinHandle<i32>,
    peak: Arc<AtomicUsize>,
    started: Instant,
}

fn start_with(node: &str, authority: Authority, marked: bool, limits: frame::Limits) -> Session {
    let (requests, daemon) = mpsc::channel(64);
    let peak = Arc::new(AtomicUsize::new(0));
    let fake = Fake {
        requests,
        live: Arc::new(AtomicUsize::new(0)),
        peak: Arc::clone(&peak),
    };
    let node = parse_target(node).expect("node");
    let context = Arc::new(Context::new(fake, node, authority, marked));
    let (input, server_in) = tokio::io::duplex(64 * 1024);
    let (server_out, output) = tokio::io::duplex(64 * 1024 * 1024);
    let server = tokio::spawn(serve(context, server_in, server_out, limits));
    Session {
        input: Some(input),
        output: BufReader::new(output),
        daemon,
        server,
        peak,
        started: Instant::now(),
    }
}

fn start(node: &str) -> Session {
    start_with(
        node,
        Authority::Handle(HANDLE.to_owned()),
        false,
        frame::Limits {
            complete_within: frame::COMPLETE_WITHIN,
            max_line: frame::MAX_LINE,
        },
    )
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
async fn mcp_framing_stdin_eof_exits_zero_at_once_also_during_a_drain() {
    let mut session = start(ROOT);
    let held = draining(&mut session).await;
    let at = Instant::now();
    drop(session.input.take());
    assert_eq!(session.exit().await, 0);
    assert_eq!(at.elapsed(), Duration::ZERO);
    assert!(held.closed());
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
                "params":{"protocolVersion":asked,"capabilities":{}}}))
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
        (1, json!({"name":"delegate","arguments":{}})),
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
async fn mcp_tools_list_names_the_read_tools_with_neutral_descriptions() {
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
            "events"
        ]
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
                assert!(!progress.is_empty());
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

#[tokio::test(start_paused = true)]
async fn mcp_drain_unwatched_reads_hold_one_connection_until_their_reply() {
    let cases = [
        ("capabilities", json!({}), "models"),
        ("status", json!({"target":A}), "status"),
        ("events", json!({"target":A}), "events"),
        ("mailbox", json!({}), "mailbox"),
        ("events", json!({"target":A,"wait_ms":500}), "events"),
        ("mailbox", json!({"wait_ms":500}), "mailbox"),
    ];
    for expire in [false, true] {
        for (name, arguments, held_method) in &cases {
            let mut session = start(ROOT);
            session.init().await;
            let held = held_read(&mut session, name, arguments.clone()).await;
            assert_eq!(held.method, *held_method);
            if held.method != "status" && held.method != "models" {
                assert_eq!(held.params["wait_ms"], 0, "{name}");
            }
            session.call(2, "status", json!({})).await;
            if expire {
                // D passes: answered at D, the read drains on.
                let reply = session.reply().await;
                assert_eq!(reply["id"], 1);
                assert_eq!(error_kind(&reply), "daemon_unreachable");
                // Call 2 was admitted at the same instant: it expires too.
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
    }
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
    let mut session = start_with(
        ROOT,
        Authority::Unusable("no_handle"),
        false,
        frame::Limits {
            complete_within: frame::COMPLETE_WITHIN,
            max_line: frame::MAX_LINE,
        },
    );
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
