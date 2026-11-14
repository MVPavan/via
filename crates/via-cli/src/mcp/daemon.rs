//! The server's C1 client (spec `docs/specs/mcp.md` §2.3): one fresh
//! connection per request, `hello` first, the standalone guard at every
//! `hello`, the CLI's Store check and auto-start, and the pre-`hello` retry
//! within the call's deadline. [`request`] runs one request's exchanges and
//! checks the call's [`Gate`] between them (§5.3).

use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    sync::watch,
    time::{Instant, sleep_until, timeout_at},
};

use crate::client::{self, Paths, Starter};

use super::guard::Guard;

/// A C1 reply: the `result`, or the `error` object.
pub(super) type Reply = Result<Value, Value>;

/// Why a request got no C1 reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Failure {
    /// No daemon listens, and none could be started.
    NoDaemon,
    /// Every connection closed before its `hello` reply until the bound.
    NoSocket,
    /// The `hello` reply did not come by the bound.
    NoReply,
    /// The connection failed after the request was written: whether the
    /// daemon served it is unknown.
    Lost,
    /// The standalone guard's ancestry rule refused (§2.4); nothing more
    /// was sent after `hello`.
    UnderVia,
    /// The daemon on this socket uses another Store than this server's
    /// state directory names (the CLI's check, §2.3); nothing was sent.
    OtherStore,
    /// The call was cancelled or reached D at an exchange boundary; the
    /// requested method was not sent, or its watched exchange was closed.
    Stopped,
}

/// What stops a call's exchanges: its cancellation and its D (§5.1,
/// §5.3), checked before each one is sent.
#[derive(Clone)]
pub(super) struct Gate {
    pub(super) deadline: Instant,
    pub(super) cancelled: watch::Receiver<bool>,
}

impl Gate {
    /// Cancelled, or at or past D: nothing more may be sent.
    pub(super) fn closed(&self) -> bool {
        *self.cancelled.borrow() || Instant::now() >= self.deadline
    }

    /// `work`, unless the call is cancelled first, or D passes first; a
    /// result ready at D is still taken, so a failure keeps its reason.
    async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let mut cancelled = self.cancelled.clone();
        tokio::select! {
            biased;
            () = cancellation(&mut cancelled) => None,
            done = work => Some(done),
            () = sleep_until(self.deadline) => None,
        }
    }
}

/// Resolves once the client cancelled; never if the server dropped the
/// sender (it is ending, and drops this call too).
pub(super) async fn cancellation(cancelled: &mut watch::Receiver<bool>) {
    if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// What `open` gave.
pub(super) enum Opened<C> {
    /// `hello` answered: the connection, for the Store check and request.
    Ready(C),
    /// A C1 error from `hello`, passed on.
    Refused(Value),
    /// A version-mismatched daemon on this Store (the CLI's restart rule,
    /// runtime design §6.2): its connection, and `hello`'s error.
    Mismatched(C, Value),
}

/// The seam between a call and the daemon: connections and the exchanges
/// on them. An exchange has no timer of the transport's: a caller that
/// keeps awaiting it drains the reply, and one that drops it closes the
/// connection.
pub(super) trait C1: Send + Sync + 'static {
    type Connection: Send;

    /// Connect, `hello` and the guard, auto-starting as the CLI; within
    /// `by`. Safe to drop: nothing but `hello` is asked.
    fn open(
        &self,
        by: Instant,
    ) -> impl Future<Output = Result<Opened<Self::Connection>, Failure>> + Send;

    /// One request on `connection` and its reply.
    fn exchange(
        &self,
        connection: &mut Self::Connection,
        method: &'static str,
        params: Value,
    ) -> impl Future<Output = Result<Reply, Failure>> + Send;

    /// After a mismatched daemon agreed to stop: resolves once it is gone,
    /// so that the next `open` starts this binary's; within `by`. Safe to
    /// drop.
    fn gone(&self, by: Instant) -> impl Future<Output = Result<(), Failure>> + Send;

    /// Whether each connection's daemon is checked to use this server's
    /// Store (`daemon/status` after `hello`, §2.3).
    fn checks_store(&self) -> bool;

    /// The check: whether a `daemon/status` result names this Store.
    fn same_store(&self, status: &Value) -> bool;
}

/// One C1 request (§2.3, §5.3), its exchanges in order: `open`; once, for a
/// mismatched daemon on this Store, `daemon/stop` and a fresh `open`; the
/// Store check; then `method`. Before every exchange, and before the fresh
/// `open`, a closed `gate` ends the request ([`Failure::Stopped`]) with
/// nothing more sent. While `open` or `gone` runs, or a `watched` method's
/// exchange, a gate that closes closes the connection at once; any other
/// exchange (`daemon/stop`, the Store check, an unwatched method), once
/// sent, is drained to its reply whatever happens to the call.
/// `submitted` is set as `method` is sent: before that, the daemon has been
/// asked nothing the call requested.
pub(super) async fn request<D: C1>(
    daemon: &D,
    method: &'static str,
    params: Value,
    watched: bool,
    gate: Gate,
    submitted: &AtomicBool,
) -> Result<Reply, Failure> {
    let mut restarted = false;
    let mut connection = loop {
        let Some(opened) = gate.unless_stopped(daemon.open(gate.deadline)).await else {
            return Err(Failure::Stopped);
        };
        match opened? {
            Opened::Ready(connection) => break connection,
            Opened::Refused(error) => return Ok(Err(error)),
            Opened::Mismatched(_, error) if restarted => return Ok(Err(error)),
            Opened::Mismatched(mut connection, error) => {
                if gate.closed() {
                    return Err(Failure::Stopped);
                }
                // Stop the idle mismatched daemon, then start this
                // binary's once. Unwatched: drained to its reply (§5.3).
                let stop = json!({"drain": false, "force": false});
                match daemon.exchange(&mut connection, "daemon/stop", stop).await {
                    Ok(Ok(reply)) if reply["stopping"] == true => {}
                    Ok(Ok(_)) => return Ok(Err(error)),
                    Ok(Err(refusal)) => return Ok(Err(refusal)),
                    Err(_) => return Err(Failure::NoReply),
                }
                drop(connection);
                if gate.closed() {
                    return Err(Failure::Stopped);
                }
                let Some(gone) = gate.unless_stopped(daemon.gone(gate.deadline)).await else {
                    return Err(Failure::Stopped);
                };
                gone?;
                // `gone` may end at D: no reconnect after it (§2.3).
                if gate.closed() {
                    return Err(Failure::Stopped);
                }
                restarted = true;
            }
        }
    };
    if daemon.checks_store() {
        if gate.closed() {
            return Err(Failure::Stopped);
        }
        // Unwatched: drained to its reply (§5.3).
        let status = daemon
            .exchange(&mut connection, "daemon/status", json!({}))
            .await;
        match status {
            Ok(Ok(status)) if daemon.same_store(&status) => {}
            Ok(Ok(_)) => return Err(Failure::OtherStore),
            Ok(Err(error)) => return Ok(Err(error)),
            Err(_) => return Err(Failure::NoReply),
        }
    }
    if gate.closed() {
        return Err(Failure::Stopped);
    }
    submitted.store(true, Ordering::Release);
    let exchange = daemon.exchange(&mut connection, method, params);
    if watched {
        gate.unless_stopped(exchange)
            .await
            .unwrap_or(Err(Failure::Stopped))
    } else {
        exchange.await
    }
}

/// First pre-`hello` retry delay, doubled up to [`RETRY_MAX`] (§2.3).
const RETRY_FIRST: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(2);

/// Delay between connects while a started daemon comes up (as the CLI).
const STARTING_POLL: Duration = Duration::from_millis(10);

/// The real daemon over its user-only socket.
pub(super) struct Socket {
    pub(super) paths: Paths,
    pub(super) guard: Guard,
}

/// What one connection attempt gave.
pub(super) enum Attempt<T> {
    /// `hello` answered: the connection, ready for the request.
    Ready(T),
    /// No socket to connect to.
    Missing,
    /// Closed before the `hello` reply.
    Refused,
}

/// §2.3's pre-`hello` loop until `by`: a missing socket asks `start` for a
/// daemon (false: none can start, `no_daemon`); a connection closed before
/// its `hello` reply is retried after 100 ms doubling to 2 s. The last
/// wait ends at `by` with `no_socket`.
pub(super) async fn until_hello<T, A, F>(
    by: Instant,
    mut attempt: A,
    mut start: impl FnMut() -> bool,
) -> Result<T, Failure>
where
    A: FnMut() -> F,
    F: Future<Output = Result<Attempt<T>, Failure>>,
{
    let mut retry = RETRY_FIRST;
    loop {
        if Instant::now() >= by {
            return Err(Failure::NoSocket);
        }
        match attempt().await? {
            Attempt::Ready(ready) => return Ok(ready),
            Attempt::Missing => {
                if !start() {
                    return Err(Failure::NoDaemon);
                }
                sleep_until((Instant::now() + STARTING_POLL).min(by)).await;
                if Instant::now() >= by {
                    return Err(Failure::NoDaemon);
                }
            }
            Attempt::Refused => {
                sleep_until((Instant::now() + retry).min(by)).await;
                retry = (retry * 2).min(RETRY_MAX);
            }
        }
    }
}

/// A connection whose `hello` was answered, that answer, and the peer's
/// pid from the socket.
type Hello = (BufReader<UnixStream>, Value, Option<u32>);

impl Socket {
    /// One connect and `hello`, bounded by `by`.
    async fn attempt(&self, by: Instant) -> Result<Attempt<Hello>, Failure> {
        let socket = self.paths.runtime.join("via.sock");
        let stream = match UnixStream::connect(&socket).await {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                return Ok(Attempt::Missing);
            }
            Err(_) => return Err(Failure::NoDaemon),
        };
        // C1 §1: the peer is checked before any byte is written.
        let peer = match stream.peer_cred() {
            Ok(peer) if peer.uid() == rustix::process::geteuid().as_raw() => {
                peer.pid().and_then(|pid| u32::try_from(pid).ok())
            }
            Ok(_) | Err(_) => return Err(Failure::NoDaemon),
        };
        let mut stream = BufReader::new(stream);
        let hello = json!({"api_version": 1, "client_version": client::binary_version(),
            "client": "via-mcp"});
        match timeout_at(by, exchange(&mut stream, 1, "hello", &hello)).await {
            Err(_) => Err(Failure::NoReply),
            Ok(Err(_)) => Ok(Attempt::Refused),
            Ok(Ok(reply)) => Ok(Attempt::Ready((stream, reply, peer))),
        }
    }

    /// What one `open` gave. After every `hello`, before anything else is
    /// sent, the guard (§2.4) runs with the daemon's pid (`hello`'s
    /// `daemon_pid`, else the socket peer's). Auto-starts as the CLI.
    async fn connect(&self, by: Instant) -> Result<Opened<Connection>, Failure> {
        if self.paths.runtime.exists() && crate::server::validate_dir(&self.paths.runtime).is_err()
        {
            return Err(Failure::NoDaemon);
        }
        let mut starter = Starter::new();
        let (stream, hello, peer) = until_hello(
            by,
            || self.attempt(by),
            || starter.check().is_ok() && starter.advance(&self.paths).is_ok(),
        )
        .await?;
        starter.ready();
        let daemon_pid = hello["result"]["daemon_pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .or(peer);
        if self.guard.refuses(daemon_pid) {
            return Err(Failure::UnderVia);
        }
        let connection = Connection { stream, next: 2 };
        let Some(error) = hello.get("error") else {
            return Ok(Opened::Ready(connection));
        };
        let store = error["data"]["store_path"].as_str().unwrap_or_default();
        if error["data"]["kind"] == "version_mismatch"
            && client::same_store(&self.paths.state.join("store.sqlite3"), store).unwrap_or(false)
        {
            Ok(Opened::Mismatched(connection, error.clone()))
        } else {
            Ok(Opened::Refused(error.clone()))
        }
    }
}

/// A connection whose `hello` was answered, and its next request id.
pub(super) struct Connection {
    stream: BufReader<UnixStream>,
    next: u64,
}

impl C1 for Socket {
    type Connection = Connection;

    async fn open(&self, by: Instant) -> Result<Opened<Connection>, Failure> {
        self.connect(by).await
    }

    async fn exchange(
        &self,
        connection: &mut Connection,
        method: &'static str,
        params: Value,
    ) -> Result<Reply, Failure> {
        let id = connection.next;
        connection.next += 1;
        let reply = exchange(&mut connection.stream, id, method, &params)
            .await
            .map_err(|_| Failure::Lost)?;
        Ok(match reply.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        })
    }

    /// The stopped daemon's socket is removed as it exits.
    async fn gone(&self, by: Instant) -> Result<(), Failure> {
        let socket = self.paths.runtime.join("via.sock");
        while socket.exists() {
            if Instant::now() >= by {
                return Err(Failure::NoReply);
            }
            sleep_until((Instant::now() + STARTING_POLL).min(by)).await;
        }
        Ok(())
    }

    fn checks_store(&self) -> bool {
        true
    }

    /// The CLI's check after a normal `hello` (`client::request_within`).
    fn same_store(&self, status: &Value) -> bool {
        let reported = status["store_path"].as_str().unwrap_or_default();
        client::same_store(&self.paths.state.join("store.sqlite3"), reported).unwrap_or(false)
    }
}

/// Writes one request line and reads its reply line. Not cancel-safe: a
/// dropped exchange leaves the connection unusable, and it is dropped too.
async fn exchange(
    stream: &mut BufReader<UnixStream>,
    id: u64,
    method: &str,
    params: &Value,
) -> io::Result<Value> {
    let mut line = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": id, "method": method,
        "params": params}))?;
    line.push(b'\n');
    stream.get_mut().write_all(&line).await?;
    let mut reply = Vec::new();
    let read = (&mut *stream)
        .take(client::MAX_LINE + 1)
        .read_until(b'\n', &mut reply)
        .await?;
    if read == 0 || reply.last() != Some(&b'\n') {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    let reply: Value = serde_json::from_slice(&reply)?;
    if reply["jsonrpc"] != "2.0" || reply["id"] != id {
        return Err(io::Error::other("daemon response ID mismatch"));
    }
    Ok(reply)
}
