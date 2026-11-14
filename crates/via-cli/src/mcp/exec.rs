//! Running one admitted call (spec `docs/specs/mcp.md` §3, §5, §6.3): the
//! authority and node checks, the scope rule, each C1 request with the
//! call's deadline and the drain of a request the daemon does not watch,
//! the blocking-read loop with progress, and the result.

use std::{
    pin::pin,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::{
    sync::watch,
    time::{Instant, sleep_until},
};

use super::{
    child,
    daemon::{self, C1, Failure, Gate, Reply, cancellation},
    output::Out,
    protocol,
    tools::{CancelCall, CloseCall, Mode, SendCall, Target, Tool},
};

/// Longest bound of one C1 blocking read (§5.1).
const STEP_MAX: Duration = Duration::from_secs(30);

/// [`STEP_MAX`], or in test builds `VIA_TEST_MCP_STEP_MS`, so that a
/// daemon-backed test sees several steps in seconds.
fn step_max() -> Duration {
    #[cfg(feature = "test-failpoints")]
    if let Some(ms) = std::env::var("VIA_TEST_MCP_STEP_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    STEP_MAX
}

/// Kept back from each step for connect, `hello` and the reply (§5.1); a
/// later step is sent only while its bound is at least this.
const SLACK: Duration = Duration::from_secs(1);

/// The server's authority (§6.1): the handle, or why there is none.
pub(super) enum Authority {
    Handle(String),
    Unusable(&'static str),
}

/// The node's fixed tree position, read once (`status`).
#[derive(Clone)]
struct Facts {
    root: String,
    depth: u64,
}

/// What every call shares.
pub(super) struct Context<D> {
    pub(super) daemon: D,
    /// A root or a session (§1).
    pub(super) node: Target,
    pub(super) authority: Authority,
    /// Rule 1 of the guard (§2.4), read once at start.
    pub(super) marked: bool,
    facts: Mutex<Option<Facts>>,
}

impl<D> Context<D> {
    pub(super) fn new(daemon: D, node: Target, authority: Authority, marked: bool) -> Self {
        Self {
            daemon,
            node,
            authority,
            marked,
            facts: Mutex::new(None),
        }
    }
}

/// One admitted call (§2.2).
pub(super) struct Call {
    pub(super) tool: Tool,
    pub(super) admitted: Instant,
    /// D: the answer deadline, fixed at admission.
    pub(super) deadline: Instant,
    pub(super) progress: Option<Value>,
}

/// The call's one answer and its progress notifications; nothing is
/// queued once the client cancelled the call, and nothing queued is written
/// after (`output`).
pub(super) struct Responder {
    pub(super) id: Value,
    pub(super) out: Out,
    pub(super) cancelled: watch::Receiver<bool>,
    pub(super) answered: bool,
    pub(super) last_progress: u64,
}

impl Responder {
    fn cancelled(&self) -> bool {
        *self.cancelled.borrow()
    }

    fn answer(&mut self, result: &Value) {
        if self.answered || self.cancelled() {
            return;
        }
        self.answered = true;
        self.out
            .send_for(&protocol::success(&self.id, result), &self.cancelled);
    }
}

/// A tool result (§3): the object, and its JSON as one text block.
pub(super) fn ok(value: &Value) -> Value {
    json!({"content": [{"type": "text", "text": value.to_string()}],
        "structuredContent": value, "isError": false})
}

/// A tool execution error (§4.2).
pub(super) fn tool_error(kind: &str, message: &str, data: Value) -> Value {
    let mut error = json!({"error": {"kind": kind, "message": message}});
    error["error"]["data"] = data;
    json!({"content": [{"type": "text", "text": error.to_string()}],
        "structuredContent": error, "isError": true})
}

/// `daemon_unreachable` (§4.2) with `data.reason`, and `extra` members.
fn unreachable(failure: Failure, extra: &Value) -> Value {
    if failure == Failure::UnderVia {
        return not_authorized("under_via_agent");
    }
    let reason = match failure {
        Failure::NoDaemon => "no_daemon",
        Failure::NoSocket => "no_socket",
        Failure::OtherStore => "other_store",
        Failure::NoReply | Failure::Lost | Failure::UnderVia | Failure::Stopped => "no_reply",
    };
    let mut data = json!({"reason": reason});
    if let (Some(data), Some(extra)) = (data.as_object_mut(), extra.as_object()) {
        data.extend(extra.clone());
    }
    tool_error("daemon_unreachable", "no reply from the VIA daemon", data)
}

fn not_authorized(reason: &str) -> Value {
    let message = match reason {
        "under_via_agent" => "this standalone server runs under a VIA agent",
        "not_in_tree" => "the node is a session outside every tree",
        "no_handle" => "no handle was given (--handle-file or VIA_HANDLE)",
        _ => "the handle could not be read",
    };
    tool_error("not_authorized", message, json!({"reason": reason}))
}

/// A C1 error object as a tool error: its kind, message and other data.
fn c1_error(error: &Value) -> Value {
    let mut data = error["data"].clone();
    let kind = data["kind"].as_str().unwrap_or("internal").to_owned();
    if let Some(data) = data.as_object_mut() {
        data.remove("kind");
    }
    let message = error["message"].as_str().unwrap_or("request refused");
    tool_error(&kind, message, data)
}

fn out_of_scope(target: &Target, node: &Target) -> Value {
    tool_error(
        "out_of_scope",
        "the target is outside this server's node and its descendants",
        json!({"target": target.address(), "node": node.address()}),
    )
}

/// `outcome_unknown` (§4.2): `method` was sent and its reply did not come;
/// `key` names the request to repeat (absent for plain `cancel` and
/// `close`, repeated as they were).
fn outcome_unknown(method: &str, key: Option<&str>) -> Value {
    let mut data = json!({"method": method});
    if let Some(key) = key {
        data["key"] = json!(key);
    }
    tool_error(
        "outcome_unknown",
        "the request was sent and its reply did not come; repeat the call to learn its outcome",
        data,
    )
}

/// Whether a steer refusal delivered nothing, so that `auto` may queue
/// (§3.3).
fn delivered_nothing(error: &Value) -> bool {
    let data = &error["data"];
    match data["kind"].as_str() {
        Some("no_active_turn" | "unsupported_verb") => true,
        Some("steer_failed") => data["delivery"] == "none",
        Some(_) | None => false,
    }
}

/// What `send` delivers, to whom, and under which key (§3.3).
struct Delivery {
    key: String,
    session: String,
    prompt: String,
    handle: String,
}

/// How a call ends early.
enum Stop {
    /// Answer with this tool error.
    Error(Value),
    /// Already answered at D, or cancelled: nothing more is sent.
    Ended,
}

/// One C1 request's outcome while the call still answers.
enum Sent {
    Reply(Reply),
    Failed(Failure),
}

/// A blocking read's step (§5.1): its parameters, and what a reply means.
trait Blocking {
    /// Whether the daemon watches the step's connection (§5.3).
    fn watched(&self, bound_ms: u64) -> bool;
    fn params(&self, bound_ms: u64) -> Value;
    fn judge(&mut self, reply: Reply) -> Judged;
    /// Progress text after a step without a result (§5.2).
    fn message(&self, last: &Value, elapsed_ms: u64) -> String {
        let _ = last;
        format!("waited {} s", elapsed_ms / 1000)
    }
}

enum Judged {
    /// The result.
    Done(Value),
    /// No result yet; this is the answer if no later step replies.
    Continue(Value),
    Fail(Value),
}

/// A turn `wait` on one concrete address (§3.4).
struct TurnWait {
    address: String,
}

impl Blocking for TurnWait {
    fn watched(&self, _: u64) -> bool {
        true
    }

    fn params(&self, bound_ms: u64) -> Value {
        json!({"address": self.address, "timeout_ms": bound_ms})
    }

    fn judge(&mut self, reply: Reply) -> Judged {
        match reply {
            Ok(envelope) => Judged::Done(json!({"turn": self.address, "terminal": true,
                "envelope_summary": {"state": envelope["state"], "revision": envelope["revision"],
                    "failure_class": envelope["failure"]["class"],
                    "stop_reason": envelope["stop_reason"]}})),
            Err(error) if error["data"]["kind"] == "wait_timeout" => Judged::Continue(
                json!({"turn": self.address, "terminal": false, "timed_out": true}),
            ),
            Err(error) => Judged::Fail(c1_error(&error)),
        }
    }
}

/// A tree-settled `wait` (§3.4).
struct TreeWait {
    node: Value,
}

impl Blocking for TreeWait {
    fn watched(&self, _: u64) -> bool {
        true
    }

    fn params(&self, bound_ms: u64) -> Value {
        let mut params = self.node.clone();
        params["tree"] = json!(true);
        params["timeout_ms"] = json!(bound_ms);
        params
    }

    fn judge(&mut self, reply: Reply) -> Judged {
        match reply {
            Ok(snapshot) => Judged::Done(snapshot),
            Err(error) if error["data"]["kind"] == "wait_timeout" => {
                Judged::Continue(json!({"settled": false, "timed_out": true,
                    "queued": error["data"]["queued"], "running": error["data"]["running"]}))
            }
            Err(error) => Judged::Fail(c1_error(&error)),
        }
    }

    fn message(&self, last: &Value, _: u64) -> String {
        format!("queued {}, running {}", last["queued"], last["running"])
    }
}

/// An `events` or `mailbox` page read with its cursor carried forward
/// (§3.6, §3.7).
struct Page {
    base: Value,
    after: Option<u64>,
    limit: Option<u64>,
    types: Option<Vec<String>>,
    /// The page's item array: `events` or `notices`.
    items: &'static str,
}

impl Blocking for Page {
    fn watched(&self, bound_ms: u64) -> bool {
        bound_ms > 0
    }

    fn params(&self, bound_ms: u64) -> Value {
        let mut params = self.base.clone();
        if let Some(after) = self.after {
            params["after"] = json!(after);
        }
        if let Some(limit) = self.limit {
            params["limit"] = json!(limit);
        }
        if let Some(types) = &self.types {
            params["types"] = json!(types);
        }
        params["wait_ms"] = json!(bound_ms);
        params
    }

    fn judge(&mut self, reply: Reply) -> Judged {
        match reply {
            Ok(page) => {
                if page[self.items]
                    .as_array()
                    .is_some_and(|items| !items.is_empty())
                {
                    return Judged::Done(page);
                }
                if let Some(next) = page["next_after"].as_u64() {
                    self.after = Some(next);
                }
                Judged::Continue(page)
            }
            Err(error) => Judged::Fail(c1_error(&error)),
        }
    }
}

/// Milliseconds of `duration`, saturating.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Runs `call` and sends its answer, unless cancelled or already answered
/// at D. Returns only once no request of the call is in flight: a request
/// the daemon does not watch is drained to its reply first (§5.3).
pub(super) async fn run<D: C1>(ctx: std::sync::Arc<Context<D>>, call: Call, reply: Responder) {
    let mut execution = Execution {
        ctx: &ctx,
        call: &call,
        reply,
        method: "-",
    };
    let outcome = execution.execute().await;
    match outcome {
        Ok(result) => execution.reply.answer(&ok(&result)),
        Err(Stop::Error(error)) => {
            execution.log(&error);
            execution.reply.answer(&error);
        }
        Err(Stop::Ended) => {}
    }
}

/// One admitted call while it runs.
struct Execution<'a, D> {
    ctx: &'a Context<D>,
    call: &'a Call,
    reply: Responder,
    /// The last C1 method sent, for the log.
    method: &'static str,
}

impl<D: C1> Execution<'_, D> {
    /// One stderr line per tool error: the tool, the C1 method and the
    /// kind (§2.3), never ids, handles or text.
    fn log(&self, error: &Value) {
        let kind = error["structuredContent"]["error"]["kind"]
            .as_str()
            .unwrap_or("internal");
        self.reply.out.diagnostic(&format!(
            "{}: {}: {kind}",
            self.call.tool.name(),
            self.method
        ));
    }

    /// The call ends at D: answered `at_deadline`, nothing more is sent.
    /// Only an error is logged: a blocking read's last result is no failure.
    fn at_deadline(&mut self, at_deadline: &Value) -> Stop {
        if at_deadline["isError"] == true {
            self.log(at_deadline);
        }
        self.reply.answer(at_deadline);
        Stop::Ended
    }

    /// One C1 request within the call's deadline ([`daemon::request`]
    /// checks the call's cancellation and D at each of its exchanges). A
    /// cancelled call, or one past D, sends no new request. Cancellation
    /// answers nothing; at D the call is answered `at_deadline`, also when
    /// the reply is first seen at D. Either way the request is awaited to
    /// its end: at once, unless an exchange the daemon does not watch is in
    /// flight, which drains to its reply (§5.3); then the call ends.
    /// `unsent`, when given, is the answer at D instead of `at_deadline`
    /// while `method` itself was not yet sent (a mutation that is known
    /// not to have been asked for).
    async fn send(
        &mut self,
        method: &'static str,
        params: Value,
        watched: bool,
        at_deadline: Value,
        unsent: Option<Value>,
    ) -> Result<Sent, Stop> {
        // The server loop sets cancellation in this task, between polls, so
        // it cannot change from here until the request was first polled.
        if self.reply.cancelled() {
            return Err(Stop::Ended);
        }
        let deadline = self.call.deadline;
        let submitted = AtomicBool::new(false);
        let at_d = |submitted: &AtomicBool| {
            if submitted.load(Ordering::Acquire) {
                &at_deadline
            } else {
                unsent.as_ref().unwrap_or(&at_deadline)
            }
        };
        if Instant::now() >= deadline {
            return Err(self.at_deadline(at_d(&submitted)));
        }
        self.method = method;
        let gate = Gate {
            deadline,
            cancelled: self.reply.cancelled.clone(),
        };
        let request = daemon::request(&self.ctx.daemon, method, params, watched, gate, &submitted);
        let mut request = pin!(request);
        let mut cancelled = self.reply.cancelled.clone();
        // The request is polled before D's timer, so it has started before
        // either later branch awaits its end.
        tokio::select! {
            biased;
            () = cancellation(&mut cancelled) => {
                drop(request.await);
                Err(Stop::Ended)
            }
            done = &mut request => match done {
                Err(Failure::Stopped) if self.reply.cancelled() => Err(Stop::Ended),
                // A reply first seen at D loses to D (§5.1); a failure keeps
                // its own reason (`no_socket` at D).
                Ok(_) | Err(Failure::Stopped) if Instant::now() >= deadline => {
                    Err(self.at_deadline(at_d(&submitted)))
                }
                Ok(reply) => Ok(Sent::Reply(reply)),
                Err(failure) => Ok(Sent::Failed(failure)),
            },
            () = sleep_until(deadline) => {
                let stop = self.at_deadline(at_d(&submitted));
                drop(request.await);
                Err(stop)
            }
        }
    }

    /// A read that is not a blocking step: its result, or the tool error.
    async fn read(&mut self, method: &'static str, params: Value) -> Result<Value, Stop> {
        let at_deadline = unreachable(Failure::NoReply, &json!({}));
        match self.send(method, params, false, at_deadline, None).await? {
            Sent::Reply(Ok(result)) => Ok(result),
            Sent::Reply(Err(error)) => Err(Stop::Error(c1_error(&error))),
            Sent::Failed(failure) => Err(Stop::Error(unreachable(failure, &json!({})))),
        }
    }

    /// A mutation (§5.3): unwatched, so once sent it is drained to its
    /// reply on cancellation or at D. At D it is `outcome_unknown` once
    /// sent, `daemon_unreachable` before; a connection lost after sending
    /// is `outcome_unknown` too.
    async fn mutate(
        &mut self,
        method: &'static str,
        params: Value,
        key: Option<&str>,
    ) -> Result<Reply, Stop> {
        let unknown = outcome_unknown(method, key);
        let unsent = unreachable(Failure::NoReply, &json!({}));
        match self
            .send(method, params, false, unknown.clone(), Some(unsent))
            .await?
        {
            Sent::Reply(reply) => Ok(reply),
            Sent::Failed(Failure::Lost) => Err(Stop::Error(unknown)),
            Sent::Failed(failure) => Err(Stop::Error(unreachable(failure, &json!({})))),
        }
    }

    /// The handle the server presents (§6.1).
    fn handle(&self) -> Result<String, Stop> {
        match &self.ctx.authority {
            Authority::Handle(handle) => Ok(handle.clone()),
            Authority::Unusable(reason) => Err(Stop::Error(not_authorized(reason))),
        }
    }

    /// §6.3 for a mutation: a strict descendant of the node; the node
    /// itself only where `node_allowed` (a tree `cancel`).
    async fn mutation_scope(
        &mut self,
        facts: &Facts,
        target: &Target,
        node_allowed: bool,
    ) -> Result<(), Stop> {
        let node = &self.ctx.node;
        let own = match node {
            Target::Root(root) => *target == Target::Root(root.clone()),
            Target::Session(own) | Target::Turn(own, _) => target.session() == Some(own.as_str()),
        };
        if (own && !node_allowed) || (!own && matches!(target, Target::Root(_))) {
            return Err(Stop::Error(out_of_scope(target, node)));
        }
        self.scope(facts, target).await
    }

    /// The authority and the guard's marker rule, then the node's tree
    /// position (§1), read once.
    async fn authorize(&mut self) -> Result<Facts, Stop> {
        if self.ctx.marked {
            return Err(Stop::Error(not_authorized("under_via_agent")));
        }
        if let Authority::Unusable(reason) = &self.ctx.authority {
            return Err(Stop::Error(not_authorized(reason)));
        }
        let known = self
            .ctx
            .facts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if let Some(facts) = known {
            return Ok(facts);
        }
        let facts = match &self.ctx.node {
            Target::Root(root) => {
                self.read("status", json!({"root": root})).await?;
                Facts {
                    root: root.clone(),
                    depth: 0,
                }
            }
            Target::Session(session) | Target::Turn(session, _) => {
                let status = self
                    .read("status", json!({"session": session, "limit": 1}))
                    .await?;
                let Some(root) = status["root"].as_str() else {
                    return Err(Stop::Error(not_authorized("not_in_tree")));
                };
                Facts {
                    root: root.to_owned(),
                    depth: status["depth"].as_u64().unwrap_or(0),
                }
            }
        };
        *self
            .ctx
            .facts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(facts.clone());
        Ok(facts)
    }

    /// §6.3: allows the node itself and its strict descendants; anything
    /// else is `out_of_scope` before the tool's own request.
    async fn scope(&mut self, facts: &Facts, target: &Target) -> Result<(), Stop> {
        let node = &self.ctx.node;
        let refuse = || Err(Stop::Error(out_of_scope(target, node)));
        let session = match (node, target) {
            (_, Target::Root(root)) => {
                return if *node == Target::Root(root.clone()) {
                    Ok(())
                } else {
                    refuse()
                };
            }
            (Target::Session(own) | Target::Turn(own, _), target)
                if target.session() == Some(own.as_str()) =>
            {
                return Ok(());
            }
            (_, Target::Session(session) | Target::Turn(session, _)) => session.clone(),
        };
        let status = self
            .read("status", json!({"session": session, "limit": 1}))
            .await?;
        if status["root"].as_str() != Some(facts.root.as_str()) {
            return refuse();
        }
        let Target::Session(own) = node else {
            // A root node: every session of its tree is below it.
            return Ok(());
        };
        let mut current = status;
        // A tree is at most 4 deep (C1 §3.15), so this follows at most
        // three parents.
        for _ in 0..4 {
            let depth = current["depth"].as_u64().unwrap_or(0);
            if depth <= facts.depth {
                return refuse();
            }
            let parent = current["parent"].as_str().unwrap_or_default().to_owned();
            if depth == facts.depth + 1 {
                return if parent == *own { Ok(()) } else { refuse() };
            }
            current = self
                .read("status", json!({"session": parent, "limit": 1}))
                .await?;
        }
        refuse()
    }

    fn progress(&mut self, message: &str) {
        let Some(token) = &self.call.progress else {
            return;
        };
        if self.reply.cancelled() {
            return;
        }
        let elapsed = millis(self.call.admitted.elapsed());
        let progress = elapsed.max(self.reply.last_progress + 1);
        self.reply.last_progress = progress;
        let total = millis(self.call.deadline - self.call.admitted);
        let line = protocol::progress(token, progress, total, message);
        self.reply.out.send_for(&line, &self.reply.cancelled);
    }

    /// §5.1's loop until `end`: the first step always, later ones while
    /// their bound is at least [`SLACK`]. `extra` joins the error data of a
    /// call that got no reply.
    async fn blocking(
        &mut self,
        method: &'static str,
        end: Instant,
        step: &mut impl Blocking,
        extra: &Value,
    ) -> Result<Value, Stop> {
        let step_max = step_max();
        let bound = |end: Instant| {
            end.saturating_duration_since(Instant::now())
                .saturating_sub(SLACK)
                .min(step_max)
        };
        let mut last: Option<Value> = None;
        loop {
            let bound_ms = millis(bound(end));
            let at_deadline = last
                .as_ref()
                .map_or_else(|| unreachable(Failure::NoReply, extra), ok);
            let watched = step.watched(bound_ms);
            match self
                .send(method, step.params(bound_ms), watched, at_deadline, None)
                .await?
            {
                Sent::Reply(reply) => match step.judge(reply) {
                    Judged::Done(result) => return Ok(result),
                    Judged::Fail(error) => return Err(Stop::Error(error)),
                    Judged::Continue(result) => last = Some(result),
                },
                Sent::Failed(failure) => {
                    return last.ok_or_else(|| Stop::Error(unreachable(failure, extra)));
                }
            }
            let Some(result) = last.as_ref() else {
                continue;
            };
            // §5.2: after each step without a result, the last one included.
            let message = step.message(result, millis(self.call.admitted.elapsed()));
            self.progress(&message);
            if bound(end) < SLACK {
                return Ok(result.clone());
            }
        }
    }

    async fn execute(&mut self) -> Result<Value, Stop> {
        let facts = self.authorize().await?;
        let node = self.ctx.node.clone();
        let tool = self.call.tool.clone();
        match tool {
            Tool::Capabilities { harness } => self.capabilities(&facts, harness).await,
            Tool::Status { target } => {
                let target = target.unwrap_or(node);
                self.scope(&facts, &target).await?;
                let params = match &target {
                    Target::Root(root) => json!({"root": root}),
                    Target::Session(session) => json!({"session": session}),
                    Target::Turn(session, turn) => json!({"session": session, "turn": turn}),
                };
                self.read("status", params).await
            }
            Tool::Children {
                target,
                state,
                label,
                limit,
                cursor,
            } => {
                let target = target.unwrap_or(node);
                self.scope(&facts, &target).await?;
                let mut params = json!({"parent": target.address()});
                for (member, value) in [("state", state), ("label", label), ("cursor", cursor)] {
                    if let Some(value) = value {
                        params[member] = json!(value);
                    }
                }
                if let Some(limit) = limit {
                    params["limit"] = json!(limit);
                }
                self.read("list", params).await
            }
            Tool::Result {
                turn,
                max_text_bytes,
            } => {
                self.scope(&facts, &turn).await?;
                let envelope = self
                    .read("result", json!({"address": turn.address()}))
                    .await?;
                Ok(truncated(envelope, max_text_bytes))
            }
            Tool::Wait { target, tree, .. } => self.wait(&facts, target, tree).await,
            Tool::Events {
                target,
                after,
                limit,
                types,
                wait_ms,
            } => {
                self.scope(&facts, &target).await?;
                let base = match &target {
                    Target::Turn(..) => json!({"turn": target.address()}),
                    Target::Root(_) | Target::Session(_) => json!({"session": target.address()}),
                };
                let mut page = Page {
                    base,
                    after,
                    limit,
                    types,
                    items: "events",
                };
                let end = self.call.admitted + Duration::from_millis(wait_ms);
                self.blocking("events", end, &mut page, &json!({})).await
            }
            Tool::Mailbox {
                after,
                limit,
                wait_ms,
                ack_through,
            } => self.mailbox(after, limit, wait_ms, ack_through).await,
            Tool::Delegate { key, spawn } => self.delegate(key, spawn).await,
            Tool::Send(send) => self.send_tool(&facts, send).await,
            Tool::Cancel(cancel) => self.cancel(&facts, cancel).await,
            Tool::Close(close) => self.close(&facts, close).await,
        }
    }

    /// `send` (§3.3) to a strict descendant.
    async fn send_tool(&mut self, facts: &Facts, send: SendCall) -> Result<Value, Stop> {
        self.mutation_scope(facts, &send.session, false).await?;
        let delivery = Delivery {
            key: send.key,
            session: send.session.address(),
            prompt: send.prompt,
            handle: self.handle()?,
        };
        self.deliver(&delivery, send.mode, send.expect_turn, send.turn)
            .await
    }

    /// `cancel` (§3.8): a tree cancel may name the node; a plain one never
    /// the node's own turn.
    async fn cancel(&mut self, facts: &Facts, cancel: CancelCall) -> Result<Value, Stop> {
        self.mutation_scope(facts, &cancel.target, cancel.tree)
            .await?;
        let mut params = match &cancel.target {
            Target::Turn(session, turn) => json!({"session": session, "turn": turn}),
            Target::Root(root) => json!({"root": root, "tree": true}),
            Target::Session(session) => json!({"session": session, "tree": true}),
        };
        params["force_after_ms"] = json!(cancel.force_after_ms);
        params["wait"] = json!(cancel.wait.then_some(true));
        self.keyed("cancel", params, cancel.key).await
    }

    /// `close` (§3.8) of a strict descendant.
    async fn close(&mut self, facts: &Facts, close: CloseCall) -> Result<Value, Stop> {
        self.mutation_scope(facts, &close.session, false).await?;
        let params = json!({"session": close.session.address(), "mode": close.mode,
            "deadline_ms": close.deadline_ms, "tree": close.tree.then_some(true)});
        self.keyed("close", params, close.key).await
    }

    /// A `cancel`'s or `close`'s request with the handle, and `key` as its
    /// `op_key` when given (a tree operation); absent members (`null`)
    /// left out.
    async fn keyed(
        &mut self,
        method: &'static str,
        mut params: Value,
        key: Option<String>,
    ) -> Result<Value, Stop> {
        params["handle"] = json!(self.handle()?);
        if let Some(key) = &key {
            params["op_key"] = json!(key);
        }
        if let Some(params) = params.as_object_mut() {
            params.retain(|_, value| !value.is_null());
        }
        self.answered(method, params, key.as_deref()).await
    }

    /// `send` (§3.3) in its mode.
    async fn deliver(
        &mut self,
        delivery: &Delivery,
        mode: Mode,
        expect_turn: Option<u64>,
        turn: Map<String, Value>,
    ) -> Result<Value, Stop> {
        match mode {
            Mode::Queue => self.queue(delivery, turn).await,
            Mode::Steer => match self.steer(delivery, expect_turn).await? {
                Ok(steered) => Ok(steered),
                Err(error) => Err(Stop::Error(c1_error(&error))),
            },
            // The keyed steer first; the keyed resume only after a refusal
            // that delivered nothing. A repeat replays the stored steer
            // outcome, then the stored receipt.
            Mode::Auto => match self.steer(delivery, None).await? {
                Ok(steered) => Ok(steered),
                Err(error) if delivered_nothing(&error) => self.queue(delivery, turn).await,
                Err(error) => Err(Stop::Error(c1_error(&error))),
            },
        }
    }

    /// A mutation whose result is C1's, as it is.
    async fn answered(
        &mut self,
        method: &'static str,
        params: Value,
        key: Option<&str>,
    ) -> Result<Value, Stop> {
        self.mutate(method, params, key)
            .await?
            .map_err(|error| Stop::Error(c1_error(&error)))
    }

    /// `delegate` (§3.2): `spawn` under the node with the derived child
    /// handle, which appears in no output, log or error.
    async fn delegate(&mut self, key: String, spawn: Map<String, Value>) -> Result<Value, Stop> {
        let authority = self.handle()?;
        let node = self.ctx.node.address();
        let mut params = spawn;
        params.insert(
            "handle".to_owned(),
            json!(child::handle(&authority, &node, &key)),
        );
        params.insert("parent".to_owned(), json!(node));
        params.insert("parent_handle".to_owned(), json!(authority));
        params.insert("idempotency_key".to_owned(), json!(key));
        let receipt = self
            .answered("spawn", Value::Object(params), Some(&key))
            .await?;
        Ok(json!({
            "session": receipt["session_id"], "turn": receipt["turn"], "state": receipt["state"],
            "parent": receipt["parent"], "root": receipt["root"], "depth": receipt["depth"],
            "route": receipt["route"], "effective": receipt["effective"],
            "warnings": receipt["warnings"], "key": key,
        }))
    }

    /// `send`'s `queue` (§3.3): the keyed `resume`, `op_key` = key + `/q`.
    async fn queue(
        &mut self,
        delivery: &Delivery,
        turn: Map<String, Value>,
    ) -> Result<Value, Stop> {
        let mut params = turn;
        params.insert("session".to_owned(), json!(delivery.session));
        params.insert("handle".to_owned(), json!(delivery.handle));
        params.insert("prompt".to_owned(), json!(delivery.prompt));
        params.insert("op_key".to_owned(), json!(format!("{}/q", delivery.key)));
        let receipt = self
            .answered("resume", Value::Object(params), Some(&delivery.key))
            .await?;
        Ok(json!({
            "delivered_as": "queued", "turn": receipt["turn"], "state": receipt["state"],
            "queue_position": receipt["queue_position"], "effective": receipt["effective"],
            "warnings": receipt["warnings"], "key": delivery.key,
        }))
    }

    /// `send`'s keyed `steer` (§3.3), `op_key` = key + `/s`: the result, or
    /// C1's refusal for the caller to judge.
    async fn steer(
        &mut self,
        delivery: &Delivery,
        expect_turn: Option<u64>,
    ) -> Result<Result<Value, Value>, Stop> {
        let mut params = json!({"session": delivery.session, "handle": delivery.handle,
            "text": delivery.prompt, "op_key": format!("{}/s", delivery.key)});
        if let Some(turn) = expect_turn {
            params["expect_turn"] = json!(turn);
        }
        let reply = self.mutate("steer", params, Some(&delivery.key)).await?;
        Ok(reply.map(|steered| {
            json!({"delivered_as": "steered", "turn": steered["turn"],
                "delivery": steered["delivery"], "key": delivery.key})
        }))
    }

    async fn capabilities(
        &mut self,
        facts: &Facts,
        harness: Option<String>,
    ) -> Result<Value, Stop> {
        let node = self.ctx.node.clone();
        let (node_status, root_status) = match &node {
            Target::Root(root) => {
                let status = self.read("status", json!({"root": root})).await?;
                (status.clone(), status)
            }
            Target::Session(session) | Target::Turn(session, _) => {
                let status = self
                    .read("status", json!({"session": session, "limit": 1}))
                    .await?;
                let root = self.read("status", json!({"root": facts.root})).await?;
                (status, root)
            }
        };
        let daemon = self.read("daemon/status", json!({})).await?;
        let params = harness.map_or_else(|| json!({}), |harness| json!({"harness": harness}));
        let models = self.read("models", params).await?;
        let max_depth = &root_status["limits"]["max_depth"];
        Ok(json!({
            "node": node.address(), "root": facts.root, "depth": facts.depth,
            "max_depth": max_depth,
            "can_delegate": max_depth.as_u64().is_some_and(|max| facts.depth < max),
            "limits": root_status["limits"], "deadline_at": root_status["deadline_at"],
            "ceiling": root_status["ceiling"], "children": node_status["children"],
            "capacity": {"harness_processes": {
                "limit": daemon["harness_processes"]["limit"],
                "in_use": daemon["harness_processes"]["in_use"]}},
            "models": models["models"], "harnesses": models["harnesses"],
        }))
    }

    async fn wait(&mut self, facts: &Facts, target: Target, tree: bool) -> Result<Value, Stop> {
        self.scope(facts, &target).await?;
        let end = self.call.deadline;
        if tree {
            let node = match &target {
                Target::Root(root) => json!({"root": root}),
                Target::Session(session) | Target::Turn(session, _) => json!({"session": session}),
            };
            return self
                .blocking("wait", end, &mut TreeWait { node }, &json!({}))
                .await;
        }
        let address = match &target {
            Target::Turn(..) => target.address(),
            Target::Root(id) | Target::Session(id) => {
                // One concrete turn, resolved once (§3.4).
                let status = self
                    .read("status", json!({"session": id, "limit": 1}))
                    .await?;
                let latest = status["turns"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|turn| turn["n"].as_u64())
                    .max()
                    .ok_or_else(|| {
                        Stop::Error(tool_error(
                            "turn_not_found",
                            "the session has no turn",
                            json!({}),
                        ))
                    })?;
                format!("{id}/{latest}")
            }
        };
        self.blocking("wait", end, &mut TurnWait { address }, &json!({}))
            .await
    }

    async fn mailbox(
        &mut self,
        after: Option<u64>,
        limit: Option<u64>,
        wait_ms: u64,
        ack_through: Option<u64>,
    ) -> Result<Value, Stop> {
        let node = self.ctx.node.address();
        let mut extra = json!({});
        if let Some(through) = ack_through {
            let Authority::Handle(handle) = &self.ctx.authority else {
                return Err(Stop::Error(not_authorized("no_handle")));
            };
            let params = json!({"parent": node, "handle": handle, "through": through});
            let unknown = tool_error(
                "outcome_unknown",
                "the acknowledgement was sent and no reply came; repeating it is safe",
                json!({"method": "mailbox/ack"}),
            );
            // At D before the ack was sent: nothing was asked (§4.2).
            let unsent = unreachable(Failure::NoReply, &json!({}));
            match self
                .send("mailbox/ack", params, false, unknown.clone(), Some(unsent))
                .await?
            {
                Sent::Reply(Ok(acked)) => extra = json!({"acked_through": acked["acked_through"]}),
                Sent::Reply(Err(error)) => return Err(Stop::Error(c1_error(&error))),
                Sent::Failed(Failure::Lost) => return Err(Stop::Error(unknown)),
                Sent::Failed(failure) => return Err(Stop::Error(unreachable(failure, &json!({})))),
            }
        }
        let mut page = Page {
            base: json!({"parent": node}),
            after,
            limit,
            types: None,
            items: "notices",
        };
        // P (§3.6): the wait counts from admission; the ack consumed part of it.
        let end = self.call.admitted + Duration::from_millis(wait_ms);
        self.blocking("mailbox", end, &mut page, &extra).await
    }
}

/// `result`'s envelope with `final_text` cut at `max` bytes on a UTF-8
/// boundary, and `final_text_truncated: {bytes, kept}` (§3.5).
pub(super) fn truncated(mut envelope: Value, max: u64) -> Value {
    let Some(text) = envelope["final_text"].as_str() else {
        return envelope;
    };
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    if text.len() <= max {
        return envelope;
    }
    let mut kept = max;
    while !text.is_char_boundary(kept) {
        kept -= 1;
    }
    let bytes = text.len();
    let cut = text[..kept].to_owned();
    envelope["final_text"] = json!(cut);
    envelope["final_text_truncated"] = json!({"bytes": bytes, "kept": kept});
    envelope
}
