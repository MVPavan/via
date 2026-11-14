//! One client connection (Task 4 design §4, §10): a sequential task that
//! reads one bounded line, handles it and writes its reply within a
//! deadline; request parsing, method dispatch and `daemon/stop`.
//!
//! No value is built from a peer's bytes (design §10.2): each line is
//! scanned for its structure limits, the envelope's members are borrowed
//! from the line as raw text, and the parameters are decoded once into a
//! strict DTO. Replies are written from raw text, a stored envelope as
//! stored.

use std::{io, time::Duration};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::{Notify, oneshot},
    time::{Instant, timeout, timeout_at},
};
use via_core::{
    ApiError, CancelParams, CloseParams, DaemonStatusParams, DaemonStopParams, DescribeParams,
    Engine, EventsParams, HelloParams, ListParams, LogsParams, MailAckParams, MailboxParams,
    ModelsParams, REQUEST_LINE_MAX, ReadParams, Receipted, ResumeParams, RootOpenParams,
    SpawnParams, StatusParams, SteerParams, TreeCancelParams, TreeCloseParams, WaitParams,
    WaitTreeParams, json_limits, tree_request,
};

use super::Client;
use super::serving::{IdleStop, NOT_IDLE};

/// Bound on writing a `daemon/stop` receipt to a caller that may not read it.
const STOP_REPLY: Duration = Duration::from_secs(2);

/// Design §10.1: a line's first byte to its LF, per connection (runtime §8, F5).
const PARTIAL_LINE: Duration = Duration::from_secs(5);

/// Design §4 (A32): a reply not written within this long of being ready
/// closes the connection.
const REPLY_WRITE: Duration = Duration::from_secs(10);

/// Design §10.1: bound on writing `request_too_large` before the close.
const TOO_LARGE_WRITE: Duration = Duration::from_secs(2);

/// A31: the longest request `id`, encoded.
const ID_MAX: usize = 256;

/// The connection's two deadlines: the constants, or in test builds the
/// `VIA_TEST_PARTIAL_LINE_MS` and `VIA_TEST_REPLY_WRITE_MS` overrides.
#[derive(Clone, Copy)]
struct Deadlines {
    partial_line: Duration,
    reply_write: Duration,
}

impl Deadlines {
    fn get() -> Self {
        let deadlines = Self {
            partial_line: PARTIAL_LINE,
            reply_write: REPLY_WRITE,
        };
        #[cfg(feature = "test-failpoints")]
        let deadlines = {
            let lowered = |name, default| {
                std::env::var(name)
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map_or(default, Duration::from_millis)
            };
            Self {
                partial_line: lowered("VIA_TEST_PARTIAL_LINE_MS", deadlines.partial_line),
                reply_write: lowered("VIA_TEST_REPLY_WRITE_MS", deadlines.reply_write),
            }
        };
        deadlines
    }
}

/// How reading one request line ended.
enum Line {
    /// A whole line, its LF included, of at most `REQUEST_LINE_MAX` bytes.
    Complete,
    /// End of stream, a partial line at end of stream, or a partial line
    /// past its deadline: the connection closes without a reply.
    Closed,
    /// More than `REQUEST_LINE_MAX` bytes without their LF; nothing more
    /// is read.
    TooLarge,
}

/// Reads one request line into `line`. An idle connection waits with no
/// deadline; from the line's first byte to its LF the whole line has
/// `partial_line` (design §10.1). Cancel-safe only by closing the
/// connection: a cancelled read loses the bytes already taken.
async fn read_line<R: AsyncRead + Unpin>(
    read: &mut BufReader<R>,
    line: &mut Vec<u8>,
    partial_line: Duration,
) -> io::Result<Line> {
    if read.fill_buf().await?.is_empty() {
        return Ok(Line::Closed);
    }
    let deadline = Instant::now() + partial_line;
    let rest = async {
        loop {
            let available = read.fill_buf().await?;
            if available.is_empty() {
                return Ok(Line::Closed);
            }
            let (take, done) = match available.iter().position(|byte| *byte == b'\n') {
                Some(at) => (at + 1, true),
                None => (available.len(), false),
            };
            if line.len() + take > REQUEST_LINE_MAX {
                return Ok(Line::TooLarge);
            }
            line.extend_from_slice(&available[..take]);
            read.consume(take);
            if done {
                return Ok(Line::Complete);
            }
        }
    };
    timeout_at(deadline, rest).await.unwrap_or(Ok(Line::Closed))
}

pub(super) async fn handle_client(stream: UnixStream, mut client: Client) -> anyhow::Result<()> {
    let (read, mut write) = stream.into_split();
    let mut read = BufReader::new(read);
    let deadlines = Deadlines::get();
    let mut hello_done = false;
    // A `hello` got `version_mismatch`: only a plain `daemon/stop` is
    // accepted from here on (design §6.2).
    let mut mismatched = false;
    let version = crate::client::binary_version();
    loop {
        // Design §10.3 step 8: each line's buffer lives for one request.
        let mut line = Vec::new();
        // A request already being served completes; an idle connection closes.
        let ended = tokio::select! {
            ended = read_line(&mut read, &mut line, deadlines.partial_line) => ended?,
            _ = client.closing.wait_for(|closing| *closing) => break,
        };
        match ended {
            Line::Complete => {}
            Line::Closed => break,
            Line::TooLarge => {
                // Safe to ignore: the connection closes either way, and
                // nothing more of the line is read.
                let reply = failure(
                    RawValue::NULL,
                    &error_data(ApiError::REQUEST_TOO_LARGE.into()),
                );
                let _ = timeout(TOO_LARGE_WRITE, write.write_all(&reply)).await;
                break;
            }
        }
        let (id, method, params) = match parse_request(&line) {
            Ok(request) => request,
            Err((id, refusal)) => {
                let reply = failure(id.unwrap_or(RawValue::NULL), &error_data(refusal));
                if !send(&mut write, &reply, deadlines).await {
                    break;
                }
                continue;
            }
        };
        if mismatched && method == "daemon/stop" {
            if idle_stop_request(&client, params, &mut write, id).await {
                break;
            }
            continue;
        }
        if (!hello_done && method != "hello") || mismatched {
            let reply = failure(id, &error_data(HANDSHAKE_REQUIRED.into()));
            if !send(&mut write, &reply, deadlines).await {
                break;
            }
            continue;
        }
        if hello_done && method == "daemon/stop" {
            if stop_request(&client.engine, params, &mut write, id, &client.stop).await {
                break;
            }
            continue;
        }
        let reply = if method == "hello" {
            match typed::<HelloParams>(params) {
                Ok(hello) if hello.validate().is_ok() && hello.client_version == version => {
                    hello_done = true;
                    let hello = json!({"api_version":1,"daemon_version":version,
                        "daemon_pid":std::process::id(),"deprecations":[]});
                    raw(&hello).map_or_else(
                        |refusal| failure(id, &error_data(refusal)),
                        |result| success(id, &result),
                    )
                }
                Ok(hello) if hello.validate().is_ok() => {
                    // Stops nothing; the connection stays open (design §6.2).
                    mismatched = true;
                    let mut data = error_data(VERSION_MISMATCH.into());
                    data["data"]["daemon_version"] = json!(version);
                    data["data"]["store_path"] = json!(client.store_path);
                    failure(id, &data)
                }
                Ok(_) => failure(id, &error_data(VERSION_MISMATCH.into())),
                Err(refusal) => failure(id, &error_data(refusal)),
            }
        } else if watches_peer(&method, params) {
            // C1 §3.8, §3.11, ownership §3.5, §3.8: closing the connection of a
            // pending long-poll, or of an accepted tree operation's request,
            // releases only that waiter, and this connection's socket slot.
            let served = match method.as_str() {
                "wait" => watched(dispatch(&method, params, &client), &mut read).await,
                "events" => events(params, &client, &mut read).await,
                "mailbox" => mailbox(params, &client, &mut read).await,
                _ => tree_operation(&method, params, &client, &mut read).await,
            };
            match served {
                Some(Ok(result)) => success(id, &result),
                Some(Err(refusal)) => failure(id, &error_data(refusal)),
                None => break,
            }
        } else {
            match dispatch(&method, params, &client).await {
                Ok(result) => success(id, &result),
                Err(refusal) => failure(id, &error_data(refusal)),
            }
        };
        if !send(&mut write, &reply, deadlines).await {
            break;
        }
    }
    Ok(())
}

/// Serves a `wait` (C1 §3.8), or an `events` long-poll (§3.11), while
/// watching its connection. End of stream or a read error drops the `wait`
/// future and ends the connection (`None`); both are read-only, so the
/// turn's work, owned elsewhere, is unaffected, and Store keeps ownership
/// of an admitted read, whose reply is dropped. Bytes that arrive stay
/// buffered for the next request (pipelining, A48): `fill_buf` is
/// cancel-safe and consumes nothing, and from then on the `wait` just
/// finishes.
async fn watched<T, R: AsyncRead + Unpin>(
    wait: impl Future<Output = T>,
    read: &mut BufReader<R>,
) -> Option<T> {
    let mut wait = std::pin::pin!(wait);
    tokio::select! {
        result = &mut wait => return Some(result),
        filled = read.fill_buf() => {
            if !filled.is_ok_and(|bytes| !bytes.is_empty()) {
                return None;
            }
        }
    }
    Some(wait.await)
}

/// Serves C1 §3.11 `events`, the events array as Store wrote it (design
/// §4.3): a long-poll is [`watched`] as a pending `wait` is (`None` once
/// its connection ended); a call without `wait_ms` is served as before.
async fn events<R: AsyncRead + Unpin>(
    params: &str,
    client: &Client,
    read: &mut BufReader<R>,
) -> Option<Result<Box<RawValue>, Refusal>> {
    let events = match typed::<EventsParams>(params) {
        Ok(events) => events,
        Err(refusal) => return Some(Err(refusal)),
    };
    if events.long_polls() {
        let served = watched(client.engine.events(events), read).await?;
        Some(served.map_err(Refusal::from))
    } else {
        Some(client.engine.events(events).await.map_err(Refusal::from))
    }
}

/// Serves ownership §3.5 `mailbox` as `events`: a long-poll is [`watched`]
/// (`None` once its connection ended); a call without `wait_ms` is served
/// at once.
async fn mailbox<R: AsyncRead + Unpin>(
    params: &str,
    client: &Client,
    read: &mut BufReader<R>,
) -> Option<Result<Box<RawValue>, Refusal>> {
    let mailbox = match typed::<MailboxParams>(params) {
        Ok(mailbox) => mailbox,
        Err(refusal) => return Some(Err(refusal)),
    };
    let served = if mailbox.long_polls() {
        watched(client.engine.mailbox(mailbox), read).await?
    } else {
        client.engine.mailbox(mailbox).await
    };
    Some(served.map_err(Refusal::from).and_then(|page| raw(&page)))
}

/// Whether `method` is served [`watched`]: a `wait`, `events` or `mailbox`
/// long-poll, or a tree `cancel` or `close` after its acceptance.
fn watches_peer(method: &str, params: &str) -> bool {
    matches!(method, "wait" | "events" | "mailbox")
        || (matches!(method, "cancel" | "close") && tree_request(params))
}

/// Serves an ownership §3.9 or §3.10 tree operation, whose keyed retry
/// identity is the params' exact bytes. Acceptance runs to its end
/// whatever the connection does; the wait for the reply after it is
/// [`watched`] (`None` once its connection ended), and the operation's
/// owner task carries on.
async fn tree_operation<R: AsyncRead + Unpin>(
    method: &str,
    params: &str,
    client: &Client,
    read: &mut BufReader<R>,
) -> Option<Result<Box<RawValue>, Refusal>> {
    let engine = &client.engine;
    let accepted = if method == "cancel" {
        match typed::<TreeCancelParams>(params) {
            Ok(typed) => engine.tree_cancel_accepted(typed, params).await,
            Err(refusal) => return Some(Err(refusal)),
        }
    } else {
        match typed::<TreeCloseParams>(params) {
            Ok(typed) => engine.tree_close_accepted(typed, params).await,
            Err(refusal) => return Some(Err(refusal)),
        }
    };
    let reply = match accepted {
        Ok(accepted) => watched(accepted.reply(), read).await?,
        Err(error) => Err(error),
    };
    Some(reply.map_err(Refusal::from).and_then(|reply| raw(&reply)))
}

/// Writes one reply within `reply_write` of its being ready (design §4,
/// A32): the timer starts before the first write, so a peer that never
/// reads cannot hold the connection. False when the connection must close.
async fn send(
    write: &mut tokio::net::unix::OwnedWriteHalf,
    reply: &[u8],
    deadlines: Deadlines,
) -> bool {
    matches!(
        timeout(deadlines.reply_write, write.write_all(reply)).await,
        Ok(Ok(()))
    )
}

/// Handles C1 `daemon/stop`; returns whether the stop was accepted.
///
/// The `{"stopping":true}` receipt is acceptance only, and a lost reply never
/// cancels an accepted stop: daemon main is notified before the reply is
/// written, and a caller that does not read it holds the connection only for
/// a bounded time.
async fn stop_request(
    engine: &Engine,
    params: &str,
    write: &mut tokio::net::unix::OwnedWriteHalf,
    id: &RawValue,
    stop: &Notify,
) -> bool {
    let mut force = false;
    let mode = match typed::<DaemonStopParams>(params) {
        Ok(params) => {
            force = params.force;
            engine.request_stop(&params).await.map_err(Refusal::from)
        }
        Err(refusal) => Err(refusal),
    };
    let (reply, accepted) = if let Err(refusal) = mode {
        (failure(id, &error_data(refusal)), false)
    } else {
        if force {
            tracing::warn!("forced stop accepted");
        }
        stop.notify_one();
        (stopping(id), true)
    };
    // Safe to ignore: a caller disconnect or unread reply never cancels the
    // accepted stop, and a refusal's reply is bounded the same way.
    let _ = timeout(STOP_REPLY, write.write_all(&reply)).await;
    accepted
}

/// A version-mismatched client's `daemon/stop` (design §6.2): only a
/// plain stop, which daemon main accepts only while idle apart from this
/// connection. Returns whether the stop was accepted.
async fn idle_stop_request(
    client: &Client,
    params: &str,
    write: &mut tokio::net::unix::OwnedWriteHalf,
    id: &RawValue,
) -> bool {
    let decided = match typed::<DaemonStopParams>(params) {
        Ok(params) if params.drain || params.force => Err(Refusal::from(ApiError::INVALID_PARAMS)),
        Ok(_) => {
            let (reply, decision) = oneshot::channel();
            // A full queue means other mismatched clients are connected.
            match client.idle_stops.try_send(IdleStop { reply }) {
                Ok(()) => decision
                    .await
                    .unwrap_or(Err(NOT_IDLE))
                    .map_err(Refusal::from),
                Err(_) => Err(Refusal::from(NOT_IDLE)),
            }
        }
        Err(refusal) => Err(refusal),
    };
    let (reply, accepted) = match decided {
        Err(refusal) => (failure(id, &error_data(refusal)), false),
        Ok(()) => (stopping(id), true),
    };
    // Safe to ignore: the stop is accepted whether or not the reply arrives.
    let _ = timeout(STOP_REPLY, write.write_all(&reply)).await;
    accepted
}

/// The accepted stop's reply.
fn stopping(id: &RawValue) -> Vec<u8> {
    success(id, &json!({"stopping":true}))
}

async fn dispatch(method: &str, params: &str, client: &Client) -> Result<Box<RawValue>, Refusal> {
    let Client {
        engine,
        socket_path,
        store_path,
        ..
    } = client;
    match method {
        "daemon/status" => {
            typed::<DaemonStatusParams>(params)?;
            // Memory only: no Store read (design §6.6, §7.5).
            let counts = engine.counts();
            let processes = counts.harness_processes;
            raw(
                &json!({"daemon_version":crate::client::binary_version(),"pid":std::process::id(),
                "socket_path":socket_path,"store_path":store_path,"health":engine.health(),
                "store_failure":engine.store_failure_status(),
                "started_at":engine.started_at(),
                "sessions":{"idle":counts.idle,"active":counts.active,"closing":counts.closing},
                "harness_processes":{"limit":processes.limit,"in_use":processes.in_use,
                    "held_unproven":processes.held_unproven},
                "servers":engine.servers(),
                "sockets":client.sockets(),
                // Task 4 design §5.3, §5.5 (A37).
                "limits":engine.limits().to_value(),
                "storage":engine.storage().await}),
            )
        }
        // Task 4 design §4.6: nothing is written.
        "describe" => raw(&engine.describe(&typed::<DescribeParams>(params)?)?),
        "models" => raw(&engine.models(&typed::<ModelsParams>(params)?).await),
        "spawn" | "resume" => {
            // Core enqueues the new turn with its session's dispatcher under
            // admission; a replayed retry enqueues nothing. The retry
            // identity is streamed over the params' borrowed bytes.
            let Receipted { receipt, .. } = if method == "spawn" {
                engine.spawn(typed::<SpawnParams>(params)?, params).await?
            } else {
                engine
                    .resume(typed::<ResumeParams>(params)?, params)
                    .await?
            };
            raw(&receipt)
        }
        // A keyed steer's retry identity is the params' exact bytes.
        "steer" => raw(&engine.steer(typed::<SteerParams>(params)?, params).await?),
        // A tree `cancel` or `close` is served by [`tree_operation`].
        "cancel" => raw(&engine.cancel(typed::<CancelParams>(params)?).await?),
        "close" => {
            // A keyed close's retry identity is the params' exact bytes.
            raw(&engine.close(typed::<CloseParams>(params)?, params).await?)
        }
        // Design §4.1: the stored envelope, written as stored.
        "result" => Ok(engine.result(&typed::<ReadParams>(params)?.address).await?),
        // Ownership §3.7: a tree-settled wait.
        "wait" if tree_request(params) => {
            raw(&engine.wait_tree(typed::<WaitTreeParams>(params)?).await?)
        }
        "wait" => Ok(engine.wait(typed::<WaitParams>(params)?).await?),
        "list" => raw(&engine.list(typed::<ListParams>(params)?).await?),
        "logs" => raw(&engine.logs(typed::<LogsParams>(params)?).await?),
        "status" => raw(&engine.status(typed::<StatusParams>(params)?).await?),
        // Ownership §3.2, §3.6: a keyed `root/open`'s retry identity is the
        // params' exact bytes, its handle hashed.
        "root/open" => raw(&engine
            .root_open(typed::<RootOpenParams>(params)?, params)
            .await?),
        "mailbox/ack" => raw(&engine.mailbox_ack(typed::<MailAckParams>(params)?).await?),
        _ => Err(Refusal::from(METHOD_NOT_FOUND)),
    }
}

/// A reply value built by Core, as raw text.
fn raw(value: &Value) -> Result<Box<RawValue>, Refusal> {
    serde_json::value::to_raw_value(value).map_err(|_| Refusal::from(ApiError::STORE))
}

const METHOD_NOT_FOUND: ApiError = ApiError {
    code: -32601,
    kind: "method_not_found",
    message: "method not found",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

const HANDSHAKE_REQUIRED: ApiError = ApiError {
    code: -32000,
    kind: "handshake_required",
    message: "hello must be first",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

const VERSION_MISMATCH: ApiError = ApiError {
    code: -32001,
    kind: "version_mismatch",
    message: "client and daemon versions differ",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

const PARSE_ERROR: ApiError = ApiError {
    code: -32700,
    kind: "parse_error",
    message: "invalid JSON",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

const INVALID_REQUEST: ApiError = ApiError {
    code: -32600,
    kind: "invalid_request",
    message: "invalid JSON-RPC request",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

/// A request error; its C1 `data.kind2` refinement is the error's own.
#[derive(Clone)]
struct Refusal {
    error: ApiError,
}

impl From<ApiError> for Refusal {
    fn from(error: ApiError) -> Self {
        Self { error }
    }
}

/// The JSON-RPC envelope's members, each borrowed from the line as raw
/// text (design §10.3 step 2).
#[derive(Default)]
struct Envelope<'a> {
    jsonrpc: Option<&'a RawValue>,
    id: Option<&'a RawValue>,
    method: Option<&'a RawValue>,
    params: Option<&'a RawValue>,
    /// A member other than the four, or one of them twice.
    extra: bool,
}

impl<'de: 'a, 'a> Deserialize<'de> for Envelope<'a> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members<'a>(std::marker::PhantomData<&'a ()>);

        impl<'de: 'a, 'a> serde::de::Visitor<'de> for Members<'a> {
            type Value = Envelope<'a>;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a JSON-RPC request object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Envelope<'a>, A::Error> {
                let mut envelope = Envelope::default();
                while let Some(key) = map.next_key::<String>()? {
                    let slot = match key.as_str() {
                        "jsonrpc" => &mut envelope.jsonrpc,
                        "id" => &mut envelope.id,
                        "method" => &mut envelope.method,
                        "params" => &mut envelope.params,
                        _ => {
                            envelope.extra = true;
                            map.next_value::<serde::de::IgnoredAny>()?;
                            continue;
                        }
                    };
                    let value: &'de RawValue = map.next_value()?;
                    if slot.replace(value).is_some() {
                        envelope.extra = true;
                    }
                }
                Ok(envelope)
            }
        }

        deserializer.deserialize_map(Members(std::marker::PhantomData))
    }
}

/// One parsed request: its `id`, `method` and by-name `params`, borrowed
/// from the line; a refusal carries the `id` only when it is valid.
type Parsed<'a> = (&'a RawValue, String, &'a str);

/// Validates the C1 JSON-RPC 2.0 request (§1, design §10.2, §10.3): the
/// structure limits first, then an object with exactly `jsonrpc: "2.0"`, a
/// string, number or `null` `id` of at most 256 bytes (A31), a string
/// `method` and optional by-name `params`.
fn parse_request(line: &[u8]) -> Result<Parsed<'_>, (Option<&RawValue>, Refusal)> {
    let parse_error = || (None, Refusal::from(PARSE_ERROR));
    json_limits::scan(line).map_err(|_| parse_error())?;
    let text = std::str::from_utf8(line).map_err(|_| parse_error())?;
    let envelope: Envelope<'_> = serde_json::from_str(text).map_err(|error| {
        if error.is_data() {
            (None, Refusal::from(INVALID_REQUEST))
        } else {
            parse_error()
        }
    })?;
    let invalid = |id| (id, Refusal::from(INVALID_REQUEST));
    let id = envelope.id.ok_or_else(|| invalid(None))?;
    let valid_id = matches!(
        json_limits::shape(id.get()),
        json_limits::Shape::String | json_limits::Shape::Number | json_limits::Shape::Null
    ) && id.get().len() <= ID_MAX;
    if !valid_id {
        return Err(invalid(None));
    }
    let text_of = |member: Option<&RawValue>| {
        member.and_then(|member| serde_json::from_str::<String>(member.get()).ok())
    };
    if text_of(envelope.jsonrpc).as_deref() != Some("2.0") {
        return Err(invalid(Some(id)));
    }
    let method = text_of(envelope.method).ok_or_else(|| invalid(Some(id)))?;
    if envelope.extra {
        return Err(invalid(Some(id)));
    }
    // Omitted `params` are an empty object.
    let params = match envelope.params {
        None => "{}",
        Some(params)
            if matches!(
                json_limits::shape(params.get()),
                json_limits::Shape::Object { .. }
            ) =>
        {
            params.get()
        }
        Some(_) => return Err((Some(id), ApiError::INVALID_PARAMS.into())),
    };
    Ok((id, method, params))
}

/// Decodes by-name parameters once into a strict DTO (design §10.3 step
/// 4); unknown members are reported as `invalid_params` with `kind2:
/// unknown_field` (C1 §8.1).
fn typed<T: DeserializeOwned>(params: &str) -> Result<T, Refusal> {
    serde_json::from_str(params).map_err(|error| Refusal {
        error: ApiError {
            kind2: error
                .to_string()
                .starts_with("unknown field")
                .then_some("unknown_field"),
            ..ApiError::INVALID_PARAMS
        },
    })
}

/// The C1 §9 `error` member for `refusal`, under the key `error`'s parent:
/// `{"code", "message", "data"}` inside `{"data": …}` so callers can add
/// members to `data`.
fn error_data(refusal: Refusal) -> Value {
    let Refusal { error } = refusal;
    let data = error.data();
    json!({"code":error.code,"message":error.message,"data":data})
}

/// Most bytes of one reply line, LF included (runtime §8): a 1 MiB result
/// plus its wrapper, under 512 B with the `id` at most 256 B (design §4).
const REPLY_MAX: usize = 1024 * 1024 + 512;

/// A result too large for one reply (runtime §8, C1 -32012: a result that
/// cannot fit a bounded response).
const RESPONSE_TOO_LARGE: ApiError = ApiError {
    code: -32012,
    kind: "admission_refused",
    message: "the result does not fit a bounded response",
    unpersisted: None,
    kind2: None,
    commit_outcome: None,
    named: None,
    reason: None,
    floor: None,
    detail: None,
};

/// A success reply line: a raw `result` is written as given, never
/// re-encoded. Every result is bounded by construction (pages, `status`,
/// the envelope); a line that would still exceed [`REPLY_MAX`] is
/// replaced by [`RESPONSE_TOO_LARGE`], in release builds too, so no reply
/// is written over-size (bead via-00j).
fn success<R: Serialize + ?Sized>(id: &RawValue, result: &R) -> Vec<u8> {
    #[derive(Serialize)]
    struct Success<'a, R: ?Sized> {
        jsonrpc: &'static str,
        id: &'a RawValue,
        result: &'a R,
    }
    let reply = line(&Success {
        jsonrpc: "2.0",
        id,
        result,
    });
    if reply.len() > REPLY_MAX {
        return failure(id, &error_data(RESPONSE_TOO_LARGE.into()));
    }
    reply
}

/// An error reply line.
fn failure(id: &RawValue, error: &Value) -> Vec<u8> {
    #[derive(Serialize)]
    struct Failure<'a> {
        jsonrpc: &'static str,
        id: &'a RawValue,
        error: &'a Value,
    }
    line(&Failure {
        jsonrpc: "2.0",
        id,
        error,
    })
}

fn line(reply: &impl Serialize) -> Vec<u8> {
    // Serializing borrowed raw text and Core's values cannot fail.
    let mut bytes = serde_json::to_vec(reply).unwrap_or_default();
    bytes.push(b'\n');
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// C1 §3.8/§9: a receipted turn whose terminal is not durable reads as
    /// `store_error` carrying its session, turn and last committed state.
    #[test]
    fn unpersisted_turn_renders_the_complete_store_error_response() {
        let session = via_core::SessionId::try_from("s_0123456789ab").unwrap();
        let turn = via_core::TurnNumber::try_from(1).unwrap();
        let unpersisted = ApiError::unpersisted(&session, turn, via_core::TurnState::Running);
        let id = RawValue::from_string("7".to_owned()).unwrap();
        let reply: Value =
            serde_json::from_slice(&failure(&id, &error_data(Refusal::from(unpersisted)))).unwrap();
        assert_eq!(
            reply,
            json!({"jsonrpc":"2.0","id":7,"error":{"code":-32018,"message":"durable storage failed",
                "data":{"kind":"store_error","session":"s_0123456789ab","turn":1,
                    "durable_state":"running","terminal_persisted":false}}})
        );
    }

    /// Runtime §8 (bead via-00j): a reply line is at most 1 MiB + 512 B,
    /// LF included, in release builds too. A result whose line would be
    /// longer is never written: the reply is `admission_refused` instead.
    /// A result at 1 MiB is written as is.
    #[test]
    fn an_oversize_reply_is_refused_never_written() {
        let id = RawValue::from_string("7".to_owned()).unwrap();
        let result =
            |bytes: usize| RawValue::from_string(format!("\"{}\"", "x".repeat(bytes - 2))).unwrap();
        let fits = success(&id, &result(1024 * 1024));
        assert!(fits.len() <= 1024 * 1024 + 512, "{}", fits.len());
        let reply: Value = serde_json::from_slice(&fits).unwrap();
        assert_eq!(
            reply["result"].as_str().map(str::len),
            Some(1024 * 1024 - 2)
        );
        let over = success(&id, &result(1024 * 1024 + 512));
        assert!(over.len() < 1024, "{} bytes written", over.len());
        let reply: Value = serde_json::from_slice(&over).unwrap();
        assert_eq!(reply["id"], 7);
        assert_eq!(reply["error"]["code"], -32012);
        assert_eq!(reply["error"]["data"]["kind"], "admission_refused");
    }

    /// Design §10.1: the line cap includes the LF; a longer line is
    /// `TooLarge` without reading past the cap, and an idle stream closes.
    #[tokio::test]
    async fn line_cap_includes_the_line_feed() {
        let read = |bytes: Vec<u8>| async move {
            let mut reader = BufReader::new(std::io::Cursor::new(bytes));
            let mut line = Vec::new();
            let outcome = read_line(&mut reader, &mut line, Duration::from_secs(5))
                .await
                .unwrap();
            (outcome, line.len())
        };
        let mut exact = vec![b' '; REQUEST_LINE_MAX - 1];
        exact.push(b'\n');
        assert!(matches!(read(exact).await, (Line::Complete, len) if len == REQUEST_LINE_MAX));
        let mut over = vec![b' '; REQUEST_LINE_MAX];
        over.push(b'\n');
        assert!(matches!(read(over).await, (Line::TooLarge, _)));
        assert!(matches!(read(Vec::new()).await, (Line::Closed, 0)));
        assert!(matches!(read(b"{".to_vec()).await, (Line::Closed, _)));
    }
}
