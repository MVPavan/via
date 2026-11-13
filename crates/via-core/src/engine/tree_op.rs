//! Tree operations in Core (ownership §3.8–§3.10, §8.4, §8.5): subtree
//! `cancel` and `close`, their acceptance under `admission`, joins and
//! the fences of an open operation. Each open operation's supervised owner
//! task is [`super::tree_owner`]'s, tree `wait` [`super::tree_wait`]'s,
//! results [`super::tree_result`]'s and restart replay
//! [`super::tree_replay`]'s.
//!
//! The Store's submission gate is what keeps a covered queued turn from
//! running (§3.8): acceptance commits the intent and starts the owner, and
//! publishes no close order. The close owner publishes each target's close
//! order only when it reaches that session, deepest first.

use std::collections::HashSet;
use std::sync::{
    Arc, Mutex as StdMutex,
    atomic::{AtomicBool, Ordering},
};

use serde_json::{Value, json};
use tokio::sync::watch;
use via_store::{
    Node, RootId, RootState, SessionTree, StoreError, TreeOpId, TreeOpIntent, TreeOpKey,
    TreeOpKind, TreeOpLookup, TreeOpRow, TreeTargets,
};

use super::stop::StopMode;
use super::{Admission, Engine, lock};
use crate::api::{DEFAULT_CLOSE_DEADLINE_MS, DEFAULT_FORCE_AFTER_MS, Named, retry_key};
use crate::{
    ApiError, CloseMode, SessionId, TreeCancelParams, TreeCloseParams, hash_handle, retry_identity,
};

/// The reply every waiter and join of one operation gets.
pub(super) type OpReply = Result<Value, ApiError>;

/// A close operation's parameters a join may escalate (ownership §3.8),
/// and the session whose close order the owner published last. Changed
/// and read under `admission`.
pub(super) struct Control {
    pub(super) mode: CloseMode,
    pub(super) deadline: tokio::time::Instant,
    deadline_ms: i64,
    pub(super) current: Option<SessionId>,
}

/// One tree operation of this daemon (ownership §3.8): open with its owner
/// task, or ended in this daemon without `done` (errored, or stopped by a
/// force), which a join answers from `reply`.
pub(super) struct LiveOp {
    pub(super) id: TreeOpId,
    pub(super) root: RootId,
    pub(super) node: Node,
    pub(super) close: bool,
    /// A close's sessions in the durable closing set while it is open: its
    /// target sessions and a session node. Empty for a cancel.
    pub(super) closing: HashSet<SessionId>,
    pub(super) control: StdMutex<Control>,
    /// The queued target whose cancellation the owner task holds, for its
    /// supervision ([`super::tree_owner`]'s `Owning`).
    pub(super) held: StdMutex<Option<(Arc<super::queue::Slot>, crate::TurnNumber)>>,
    /// The final reply, retained for later subscribers.
    pub(super) reply: watch::Sender<Option<OpReply>>,
    /// A cancel's early reply, once its queued targets are cancelled and
    /// its orders sent (§3.8).
    pub(super) sent: watch::Sender<Option<Value>>,
    /// Stopped on a Store failure (§3.8): root `status` reports
    /// `operation.error: "store"`.
    pub(super) errored: AtomicBool,
}

impl LiveOp {
    /// Errors the operation (ownership §3.8): its waiters and joins get
    /// `store_error`, and its intent stays open for the next start.
    pub(super) fn error(&self) {
        self.errored.store(true, Ordering::Release);
        self.reply.send_replace(Some(Err(errored(self.id))));
    }

    /// The operation of a committed intent row; `deadline` is its absolute
    /// operation deadline on this daemon's clock.
    pub(super) fn of(row: &TreeOpRow, deadline: tokio::time::Instant) -> Arc<Self> {
        let (close, mode) = match row.kind {
            TreeOpKind::Cancel => (false, CloseMode::Graceful),
            TreeOpKind::Close(via_store::CloseMode::Graceful) => (true, CloseMode::Graceful),
            TreeOpKind::Close(via_store::CloseMode::Force) => (true, CloseMode::Force),
        };
        let mut closing: HashSet<SessionId> = match &row.targets {
            TreeTargets::Turns(_) => HashSet::new(),
            TreeTargets::Sessions(sessions) => sessions.iter().cloned().collect(),
        };
        if let (true, Node::Session(node)) = (close, &row.node) {
            closing.insert(node.clone());
        }
        Arc::new(Self {
            id: row.id,
            root: row.root.clone(),
            node: row.node.clone(),
            close,
            closing,
            control: StdMutex::new(Control {
                mode,
                deadline,
                deadline_ms: row.deadline_ms,
                current: None,
            }),
            held: StdMutex::new(None),
            reply: watch::Sender::new(None),
            sent: watch::Sender::new(None),
            errored: AtomicBool::new(false),
        })
    }

    /// Errors the operation in this daemon (§3.8): its waiters and every
    /// later join get `store_error`, and root `status` reports it.
    pub(super) fn mark_errored(&self) {
        self.errored.store(true, Ordering::Release);
        self.reply.send_replace(Some(Err(errored(self.id))));
    }
}

/// What acceptance decided (§3.8).
enum Accepted {
    /// A stored result: a replayed key, or the closed-node rule.
    Reply(Value),
    /// A new or joined operation.
    Live(Arc<LiveOp>),
}

/// A tree request's facts, checked before `admission`. The operation
/// deadline is `after_ms` from acceptance, taken at the acceptance
/// transaction (a join's escalation at its own acceptance).
struct Request {
    node: Node,
    root: RootId,
    kind: TreeOpKind,
    key: Option<TreeOpKey>,
    after_ms: i64,
}

fn kind_name(close: bool) -> &'static str {
    if close { "close" } else { "cancel" }
}

fn is_close(kind: TreeOpKind) -> bool {
    matches!(kind, TreeOpKind::Close(_))
}

fn store_mode(mode: CloseMode) -> via_store::CloseMode {
    match mode {
        CloseMode::Graceful => via_store::CloseMode::Graceful,
        CloseMode::Force => via_store::CloseMode::Force,
    }
}

/// The `tree_operation` refusal naming the open operation `row` (§3.8).
fn tree_operation(row: &TreeOpRow) -> ApiError {
    let operation = json!({"id": row.id.0, "kind": kind_name(is_close(row.kind)),
        "node": row.node.as_str()});
    ApiError {
        detail: Some(Box::new(json!({ "operation": operation }))),
        ..ApiError::TREE_OPERATION
    }
}

/// The `store_error` of an errored operation (§3.8): its id and
/// `operation_state: "open"`, since its intent stays for replay.
pub(super) fn errored(id: TreeOpId) -> ApiError {
    ApiError {
        detail: Some(Box::new(
            json!({"operation": id.0, "operation_state": "open"}),
        )),
        ..ApiError::STORE
    }
}

impl Engine {
    /// The instant on this daemon's clock of a stored operation deadline,
    /// Unix ms on the deadline clock Store committed it on: now when it
    /// has passed (§3.8: each target gets the remaining time).
    pub(super) fn op_instant(&self, deadline_ms: i64) -> tokio::time::Instant {
        self.trees
            .instant(deadline_ms)
            .max(tokio::time::Instant::now())
    }

    /// The ownership §3.9 subtree `cancel`: acceptance (§3.8), then the
    /// reply once the queued targets are cancelled and the orders sent, or
    /// with `wait` once the operation ends.
    pub async fn tree_cancel(
        &self,
        params: TreeCancelParams,
        raw_params: &str,
    ) -> Result<Value, ApiError> {
        self.tree_cancel_accepted(params, raw_params)
            .await?
            .reply()
            .await
    }

    /// [`Self::tree_cancel`]'s acceptance, whose reply is still to come.
    pub async fn tree_cancel_accepted(
        &self,
        params: TreeCancelParams,
        raw_params: &str,
    ) -> Result<TreeReply, ApiError> {
        let node = params.node()?;
        let force_after = params.force_after_ms.unwrap_or(DEFAULT_FORCE_AFTER_MS);
        let request = self
            .tree_request(
                node,
                (params.handle.as_deref(), params.op_key.as_deref()),
                (TreeOpKind::Cancel, force_after),
                raw_params,
            )
            .await?;
        Ok(TreeReply(match self.accept_tree_op(request).await? {
            Accepted::Reply(reply) => Waiting::Now(reply),
            Accepted::Live(op) if params.wait => Waiting::Final(op),
            Accepted::Live(op) => Waiting::Early(op),
        }))
    }

    /// The ownership §3.10 subtree or root `close`: acceptance (§3.8), then
    /// the reply once the operation ends.
    pub async fn tree_close(
        &self,
        params: TreeCloseParams,
        raw_params: &str,
    ) -> Result<Value, ApiError> {
        self.tree_close_accepted(params, raw_params)
            .await?
            .reply()
            .await
    }

    /// [`Self::tree_close`]'s acceptance, whose reply is still to come.
    pub async fn tree_close_accepted(
        &self,
        params: TreeCloseParams,
        raw_params: &str,
    ) -> Result<TreeReply, ApiError> {
        let node = params.node()?;
        let deadline_ms = params.deadline_ms.unwrap_or(DEFAULT_CLOSE_DEADLINE_MS);
        let request = self
            .tree_request(
                node,
                (params.handle.as_deref(), params.op_key.as_deref()),
                (TreeOpKind::Close(store_mode(params.mode)), deadline_ms),
                raw_params,
            )
            .await?;
        Ok(TreeReply(match self.accept_tree_op(request).await? {
            Accepted::Reply(reply) => Waiting::Now(reply),
            Accepted::Live(op) => Waiting::Final(op),
        }))
    }

    /// A tree request's checks before `admission`, in C1 §3.2 order: the
    /// node exists (`root_not_found`, `session_not_found`), the handle is
    /// the node's or an ancestor's (`invalid_handle`), a session node is in
    /// a tree (`invalid_params` naming `session`); then the key and the
    /// operation's `after_ms` (a close's `deadline_ms` is positive, as
    /// C1 §3.6's), whose absolute deadline acceptance takes.
    async fn tree_request(
        &self,
        node: Node,
        (handle, op_key): (Option<&str>, Option<&str>),
        (kind, after_ms): (TreeOpKind, u64),
        raw_params: &str,
    ) -> Result<Request, ApiError> {
        let root = match &node {
            Node::Root(root) => {
                self.store
                    .root(root)
                    .await
                    .map_err(|error| ApiError::read(&error))?
                    .ok_or(ApiError::ROOT_NOT_FOUND)?;
                Some(root.clone())
            }
            Node::Session(session) => match self
                .store
                .session_tree(session)
                .await
                .map_err(|error| ApiError::read(&error))?
                .ok_or(ApiError::SESSION_NOT_FOUND)?
            {
                SessionTree::Outside => None,
                SessionTree::Member(edge) => Some(edge.root),
            },
        };
        let hash = hash_handle(handle.ok_or(ApiError::INVALID_HANDLE)?)?;
        if self
            .store
            .authenticate_node(&node, &hash)
            .await
            .map_err(|error| ApiError::read(&error))?
            != Some(true)
        {
            return Err(ApiError::INVALID_HANDLE);
        }
        let Some(root) = root else {
            return Err(ApiError::naming(
                ApiError::INVALID_PARAMS,
                Named::field("session"),
                "the session is in no tree",
            ));
        };
        let key = retry_key(op_key)?
            .map(|key| {
                retry_identity(raw_params, &hash, None).map(|identity| TreeOpKey {
                    op_key: key.to_owned(),
                    identity,
                })
            })
            .transpose()?;
        if after_ms == 0 && matches!(kind, TreeOpKind::Close(_)) {
            return Err(ApiError::INVALID_PARAMS);
        }
        let after_ms = i64::try_from(after_ms).map_err(|_| ApiError::INVALID_PARAMS)?;
        self.trees
            .now_ms()
            .checked_add(after_ms)
            .ok_or(ApiError::INVALID_PARAMS)?;
        Ok(Request {
            node,
            root,
            kind,
            key,
            after_ms,
        })
    }

    /// Acceptance, the one linearization point (ownership §3.8), under
    /// `admission`: after the latch `store_error`; a matching key replays
    /// (its result once done, else a join); the closed-node rule (§3.10);
    /// the stop fence; one open operation per tree (join or
    /// `tree_operation`); then the intent commit, which captures the
    /// targets and, for close, the `closing` marks, and the owner's start.
    /// No request waits while holding `admission`.
    async fn accept_tree_op(&self, request: Request) -> Result<Accepted, ApiError> {
        #[cfg(test)]
        self.faults.tree_op_admission.notify_one();
        let admission = self.admission.lock().await;
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        let close = is_close(request.kind);
        if let Some(key) = &request.key {
            let stored = self
                .store
                .tree_op(TreeOpLookup::Key(request.root.clone(), key.op_key.clone()))
                .await
                .map_err(|_| ApiError::STORE)?;
            if let Some(row) = stored {
                if row.key.as_ref().map(|stored| &stored.identity) != Some(&key.identity)
                    || is_close(row.kind) != close
                {
                    return Err(ApiError::IDEMPOTENCY_CONFLICT);
                }
                if let Some(result) = row.result {
                    return Ok(Accepted::Reply(result));
                }
                return self.join(&row, &request, &admission).await;
            }
        }
        if close && let Some(reply) = self.closed_node(&request.node).await? {
            return Ok(Accepted::Reply(reply));
        }
        if self.final_shutdown()
            || matches!(
                *lock(&self.signal.stop),
                Some(StopMode::Idle | StopMode::Force)
            )
        {
            return Err(ApiError::DAEMON_STOPPING);
        }
        let open = self
            .store
            .tree_op(TreeOpLookup::Open(request.root.clone()))
            .await
            .map_err(|_| ApiError::STORE)?;
        if let Some(row) = open {
            if is_close(row.kind) == close && row.node == request.node && request.key.is_none() {
                return self.join(&row, &request, &admission).await;
            }
            return Err(tree_operation(&row));
        }
        // The deadline runs from acceptance, not from the request's arrival:
        // Store reads the deadline clock inside the acceptance transaction,
        // so neither `admission` nor a writer backlog spends the allowance.
        #[cfg(test)]
        self.hold(&self.faults.hold_tree_op_commit).await;
        let committed = self
            .store
            .commit_tree_op(TreeOpIntent {
                node: request.node.clone(),
                kind: request.kind,
                key: request.key.clone(),
                after_ms: request.after_ms,
            })
            .await;
        let row = match committed {
            Ok(row) => row,
            Err(StoreError::WalFull) => return Err(ApiError::WAL_FULL),
            Err(error) => return Err(self.receipt_failed(&error, &admission)),
        };
        let op = LiveOp::of(&row, self.op_instant(row.deadline_ms));
        self.start_owner(&op, &row, false, &admission);
        Ok(Accepted::Live(op))
    }

    /// The closed-node rule (ownership §3.10) for a new close: a closed
    /// root's stored `close_result`; a closed session node with no open
    /// descendant, its stored close result. `None` starts an operation.
    async fn closed_node(&self, node: &Node) -> Result<Option<Value>, ApiError> {
        match node {
            Node::Root(root) => {
                let row = self
                    .store
                    .root(root)
                    .await
                    .map_err(|_| ApiError::STORE)?
                    .ok_or(ApiError::ROOT_NOT_FOUND)?;
                if row.state != RootState::Closed {
                    return Ok(None);
                }
                row.close_result.map(Some).ok_or(ApiError::STORE)
            }
            Node::Session(session) => {
                let snapshot = self
                    .store
                    .session_snapshot(session)
                    .await
                    .map_err(|_| ApiError::STORE)?
                    .ok_or(ApiError::SESSION_NOT_FOUND)?;
                if !snapshot.closed {
                    return Ok(None);
                }
                let settle = self
                    .store
                    .tree_settle(node)
                    .await
                    .map_err(|_| ApiError::STORE)?
                    .ok_or(ApiError::SESSION_NOT_FOUND)?;
                if settle.open_sessions > 0 {
                    return Ok(None);
                }
                self.store
                    .session_close_result(session)
                    .await
                    .map_err(|_| ApiError::STORE)?
                    .map(Some)
                    .ok_or(ApiError::STORE)
            }
        }
    }

    /// Joins the open operation `row` (ownership §3.8), under `admission`:
    /// an errored one is `store_error`; a joining close may only escalate,
    /// `force` over `graceful` and an earlier deadline (from this
    /// acceptance) over a later one, committed before the in-progress
    /// target's order is escalated; a joining cancel takes the operation's
    /// parameters. Its owner retires the operation under `admission` only,
    /// so an open row read here has its live operation; one whose `done`
    /// committed meanwhile refuses the escalation, and the join gets the
    /// committed result its owner is about to publish.
    async fn join(
        &self,
        row: &TreeOpRow,
        request: &Request,
        admission: &Admission<'_>,
    ) -> Result<Accepted, ApiError> {
        #[cfg(test)]
        self.hold(&self.faults.hold_before_join).await;
        let op = lock(&self.tree_ops)
            .get(&row.root)
            .filter(|op| op.id == row.id)
            .cloned()
            .ok_or(ApiError::STORE)?;
        if op.errored.load(Ordering::Acquire) {
            return Err(errored(op.id));
        }
        let TreeOpKind::Close(mode) = request.kind else {
            return Ok(Accepted::Live(op));
        };
        // Store reads the joining close's deadline inside the escalation
        // transaction, never earlier than this reading of the same clock:
        // a join whose deadline cannot be earlier writes nothing.
        let floor_ms = self.trees.now_ms().saturating_add(request.after_ms);
        let (escalated, current) = {
            let control = lock(&op.control);
            let force = mode == via_store::CloseMode::Force && control.mode != CloseMode::Force;
            let earlier = floor_ms < control.deadline_ms;
            (
                (force || earlier).then(|| {
                    if force {
                        via_store::CloseMode::Force
                    } else {
                        store_mode(control.mode)
                    }
                }),
                control.current.clone(),
            )
        };
        let Some(escalated) = escalated else {
            return Ok(Accepted::Live(op));
        };
        #[cfg(test)]
        self.hold(&self.faults.hold_tree_op_commit).await;
        let row = match self
            .store
            .commit_tree_op_escalation(op.id, escalated, request.after_ms)
            .await
        {
            Ok(row) => row,
            // `done` committed after acceptance read the row open: the
            // owner publishes that result once it gets `admission`.
            Err(StoreError::Constraint(_)) => return Ok(Accepted::Live(op)),
            Err(error) => return Err(self.receipt_failed(&error, admission)),
        };
        // The live operation takes the committed mode and deadline.
        let (mode, deadline) = {
            let mut control = lock(&op.control);
            if row.kind == TreeOpKind::Close(via_store::CloseMode::Force) {
                control.mode = CloseMode::Force;
            }
            if row.deadline_ms < control.deadline_ms {
                control.deadline_ms = row.deadline_ms;
                control.deadline = control.deadline.min(self.op_instant(row.deadline_ms));
            }
            (control.mode, control.deadline)
        };
        if let Some(slot) = current.and_then(|session| self.slot(&session)) {
            slot.escalate_close_to(mode, Some(deadline));
        }
        Ok(Accepted::Live(op))
    }

    /// Whether an open tree operation refuses a `steer` of `session`, or
    /// with `close` a plain `close` of it (ownership §3.4, §3.8):
    /// `tree_operation` naming the operation. Coverage is by ancestry from
    /// the Store, idle sessions included, and read under `admission`, the
    /// lock acceptance commits the intent under. A close's order for a
    /// target is published only when its owner reaches it, deepest first,
    /// so a plain close of a covered session is refused too.
    pub(super) async fn tree_op_fence(
        &self,
        session: &SessionId,
        close: bool,
        _admission: &Admission<'_>,
    ) -> Result<(), ApiError> {
        let covering = self
            .store
            .tree_op(TreeOpLookup::Covering(session.clone()))
            .await
            .map_err(|_| ApiError::STORE)?;
        match covering {
            Some(row) if is_close(row.kind) || !close => Err(tree_operation(&row)),
            _ => Ok(()),
        }
    }

    /// The live deadline of `root`'s operation in this daemon.
    #[cfg(test)]
    pub(super) fn tree_op_deadline(&self, root: &RootId) -> Option<tokio::time::Instant> {
        lock(&self.tree_ops)
            .get(root)
            .map(|op| lock(&op.control).deadline)
    }

    /// Root `status`'s `operation.error` (ownership §3.11): `"store"` once
    /// this daemon errored the tree's open operation.
    pub(super) fn tree_op_error(&self, root: &RootId, id: TreeOpId) -> Option<&'static str> {
        lock(&self.tree_ops)
            .get(root)
            .filter(|op| op.id == id && op.errored.load(Ordering::Acquire))
            .map(|_| "store")
    }

    /// Open tree operations of this daemon, an errored one included, whose
    /// intent stays open: unfinished work for idle exit, `--drain` and a
    /// plain stop (ownership §8.5). A force or the latch ends the count.
    pub fn tree_operations(&self) -> usize {
        *self.tree_owners.borrow()
    }

    /// Changes of [`Self::tree_operations`]: daemon main's serving loop
    /// re-checks its drain and idle conditions on each.
    pub fn tree_operations_changed(&self) -> watch::Receiver<usize> {
        self.tree_owners.subscribe()
    }
}

/// An accepted tree operation's reply (ownership §3.8): a wait that owns
/// nothing, so a caller that goes away may drop it; the operation and its
/// owner task are unaffected.
pub struct TreeReply(Waiting);

enum Waiting {
    /// A stored result.
    Now(Value),
    /// The operation's end.
    Final(Arc<LiveOp>),
    /// A cancel's early reply, or its end if that comes first.
    Early(Arc<LiveOp>),
}

impl TreeReply {
    /// The reply, once it is due.
    pub async fn reply(self) -> Result<Value, ApiError> {
        match self.0 {
            Waiting::Now(reply) => Ok(reply),
            Waiting::Final(op) => final_reply(&op).await,
            Waiting::Early(op) => {
                let mut reply = op.reply.subscribe();
                let mut sent = op.sent.subscribe();
                tokio::select! {
                    biased;
                    ended = reply.wait_for(Option::is_some) => match ended {
                        Ok(ended) => ended.clone().unwrap_or(Err(ApiError::DAEMON_STOPPING)),
                        Err(_) => Err(ApiError::DAEMON_STOPPING),
                    },
                    early = sent.wait_for(Option::is_some) => match early {
                        Ok(early) => Ok(early.clone().unwrap_or(Value::Null)),
                        Err(_) => Err(ApiError::DAEMON_STOPPING),
                    },
                }
            }
        }
    }
}

/// Waits for an operation's final reply; a dropped sender is a stop.
async fn final_reply(op: &LiveOp) -> Result<Value, ApiError> {
    let mut reply = op.reply.subscribe();
    match reply.wait_for(Option::is_some).await {
        Ok(reply) => reply.clone().unwrap_or(Err(ApiError::DAEMON_STOPPING)),
        Err(_) => Err(ApiError::DAEMON_STOPPING),
    }
}
