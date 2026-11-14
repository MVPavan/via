//! The server's C1 client (spec `docs/specs/mcp.md` §2.3): one fresh
//! connection per request, `hello` first, the standalone guard at every
//! `hello`, the CLI's Store check and auto-start, and the pre-`hello` retry
//! within the call's deadline.

use std::{io, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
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
}

/// The seam between a call and the daemon: one request, on a connection
/// of its own. `by` bounds connect, `hello` and its retries only; the
/// reply has no timer of the transport's, so a caller that keeps awaiting
/// drains it, and a caller that drops the future closes the connection.
pub(super) trait C1: Send + Sync + 'static {
    fn request(
        &self,
        method: &'static str,
        params: Value,
        by: Instant,
    ) -> impl Future<Output = Result<Reply, Failure>> + Send;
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

    /// A connection whose `hello` succeeded and whose daemon uses this
    /// server's Store, or the error to pass on. After every `hello`, before
    /// anything else is sent, the guard (§2.4) runs with the daemon's pid
    /// (`hello`'s `daemon_pid`, else the socket peer's). Auto-starts as the
    /// CLI; a version-mismatched daemon on this Store is stopped while idle
    /// and replaced once.
    async fn connect(&self, by: Instant) -> Result<Result<BufReader<UnixStream>, Value>, Failure> {
        if self.paths.runtime.exists() && crate::server::validate_dir(&self.paths.runtime).is_err()
        {
            return Err(Failure::NoDaemon);
        }
        let mut starter = Starter::new();
        let mut restarted = false;
        loop {
            let (mut stream, hello, peer) = until_hello(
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
            let Some(error) = hello.get("error") else {
                return self.same_store(stream, by).await;
            };
            let store = error["data"]["store_path"].as_str().unwrap_or_default();
            if restarted
                || error["data"]["kind"] != "version_mismatch"
                || !client::same_store(&self.paths.state.join("store.sqlite3"), store)
                    .unwrap_or(false)
            {
                return Ok(Err(error.clone()));
            }
            // The CLI's rule (runtime design §6.2): stop the idle
            // mismatched daemon, then start this binary's once.
            let stop = json!({"drain": false, "force": false});
            let stopped = timeout_at(by, exchange(&mut stream, 2, "daemon/stop", &stop)).await;
            match stopped {
                Ok(Ok(reply)) if reply["result"]["stopping"] == true => {}
                Ok(Ok(reply)) => {
                    return Ok(Err(reply
                        .get("error")
                        .cloned()
                        .unwrap_or_else(|| error.clone())));
                }
                Ok(Err(_)) | Err(_) => return Err(Failure::NoReply),
            }
            drop(stream);
            let socket = self.paths.runtime.join("via.sock");
            while socket.exists() {
                if Instant::now() >= by {
                    return Err(Failure::NoReply);
                }
                sleep_until((Instant::now() + STARTING_POLL).min(by)).await;
            }
            restarted = true;
        }
    }
}

impl Socket {
    /// The CLI's check after a normal `hello` (`client::request_within`):
    /// `daemon/status` on the same connection names this server's Store.
    async fn same_store(
        &self,
        mut stream: BufReader<UnixStream>,
        by: Instant,
    ) -> Result<Result<BufReader<UnixStream>, Value>, Failure> {
        let Ok(Ok(status)) =
            timeout_at(by, exchange(&mut stream, 2, "daemon/status", &json!({}))).await
        else {
            return Err(Failure::NoReply);
        };
        if let Some(error) = status.get("error") {
            return Ok(Err(error.clone()));
        }
        let reported = status["result"]["store_path"].as_str().unwrap_or_default();
        if client::same_store(&self.paths.state.join("store.sqlite3"), reported).unwrap_or(false) {
            Ok(Ok(stream))
        } else {
            Err(Failure::OtherStore)
        }
    }
}

impl C1 for Socket {
    async fn request(
        &self,
        method: &'static str,
        params: Value,
        by: Instant,
    ) -> Result<Reply, Failure> {
        let mut stream = match self.connect(by).await? {
            Ok(ready) => ready,
            Err(error) => return Ok(Err(error)),
        };
        // No timer here: a caller that keeps this future drains the reply.
        let reply = exchange(&mut stream, 3, method, &params)
            .await
            .map_err(|_| Failure::Lost)?;
        Ok(match reply.get("error") {
            Some(error) => Err(error.clone()),
            None => Ok(reply.get("result").cloned().unwrap_or(Value::Null)),
        })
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
