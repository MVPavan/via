//! Tree operations in Core (ownership §3.8–§3.10, §8.4, §8.5): subtree
//! `cancel` and `close`, their acceptance under `admission`, and each open
//! operation's supervised owner task. Tree `wait` is
//! [`super::tree_wait`]'s, results [`super::tree_result`]'s and restart
//! replay [`super::tree_replay`]'s.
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
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use tokio::sync::watch;
use via_store::{
    CancelCause, Node, RootClosure, RootId, RootState, SessionTree, StoreError, TreeOpId,
    TreeOpIntent, TreeOpKey, TreeOpKind, TreeOpLookup, TreeOpRow, TreeTargets,
};

use super::drive::Cancelled;
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{CancelStep, CloseOrder, Owner, StopSpec};
use super::stop::StopMode;
use super::tree::unix_ms;
use super::tree_result::{split, terminal};
use super::{Admission, Engine, lock};
use crate::api::{DEFAULT_CLOSE_DEADLINE_MS, DEFAULT_FORCE_AFTER_MS, Named, retry_key, rfc3339};
use crate::{
    ApiError, CloseMode, SessionId, TreeCancelParams, TreeCloseParams, TurnNumber, hash_handle,
    retry_identity,
};

/// The reply every waiter and join of one operation gets.
type OpReply = Result<Value, ApiError>;

/// A close operation's parameters a join may escalate (ownership §3.8),
/// and the session whose close order the owner published last. Changed
/// and read under `admission`.
struct Control {
    mode: CloseMode,
    deadline: tokio::time::Instant,
    deadline_ms: i64,
    current: Option<SessionId>,
}

/// One tree operation of this daemon (ownership §3.8): open with its owner
/// task, or ended in this daemon without `done` (errored, or stopped by a
/// force), which a join answers from `reply`.
pub(super) struct LiveOp {
    id: TreeOpId,
    root: RootId,
    node: Node,
    close: bool,
    /// A close's sessions in the durable closing set while it is open: its
    /// target sessions and a session node. Empty for a cancel.
    closing: HashSet<SessionId>,
    control: StdMutex<Control>,
    /// The final reply, retained for later subscribers.
    reply: watch::Sender<Option<OpReply>>,
    /// A cancel's early reply, once its queued targets are cancelled and
    /// its orders sent (§3.8).
    sent: watch::Sender<Option<Value>>,
    /// Stopped on a Store failure (§3.8): root `status` reports
    /// `operation.error: "store"`.
    errored: AtomicBool,
}

impl LiveOp {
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

/// What an owner task ended with.
pub(super) enum Ended {
    /// The result committed with `done`.
    Done(Value),
    /// A Store failure stopped the task (§3.8): the intent, its fences and
    /// `closing` marks stay for the next start's replay.
    Errored,
    /// A force stop, the latch or a refused close stopped the task, with
    /// the reply its waiters get.
    Stopped(ApiError),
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

/// The instant on this daemon's clock of a stored Unix-ms deadline: now
/// when it has passed (§3.8: each target gets the remaining time).
pub(super) fn instant_at(deadline_ms: i64) -> tokio::time::Instant {
    let left = deadline_ms.saturating_sub(unix_ms(SystemTime::now()));
    let now = tokio::time::Instant::now();
    now.checked_add(Duration::from_millis(u64::try_from(left).unwrap_or(0)))
        .unwrap_or_else(|| now + FAR)
}

/// A deadline beyond any operation's: an unrepresentable instant's stand-in.
const FAR: Duration = Duration::from_hours(100 * 365 * 24);

/// Now and the deadline `after_ms` from now, both Unix ms: an operation's
/// `created_ms` and `deadline_ms` (ownership §3.8), taken at acceptance.
fn deadline_after(after_ms: i64) -> Result<(i64, i64), ApiError> {
    let now = unix_ms(SystemTime::now());
    now.checked_add(after_ms)
        .map(|deadline| (now, deadline))
        .ok_or(ApiError::INVALID_PARAMS)
}

impl Engine {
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
        if deadline_ms == 0 {
            return Err(ApiError::INVALID_PARAMS);
        }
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
    /// operation's `after_ms`, whose absolute deadline acceptance takes.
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
        let after_ms = i64::try_from(after_ms).map_err(|_| ApiError::INVALID_PARAMS)?;
        deadline_after(after_ms)?;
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
        // time spent waiting for `admission` is not the operation's.
        let (created_ms, deadline_ms) = deadline_after(request.after_ms)?;
        let committed = self
            .store
            .commit_tree_op(TreeOpIntent {
                node: request.node.clone(),
                kind: request.kind,
                key: request.key.clone(),
                deadline_ms,
                created_ms,
            })
            .await;
        let row = match committed {
            Ok(row) => row,
            Err(StoreError::WalFull) => return Err(ApiError::WAL_FULL),
            Err(error) => return Err(self.receipt_failed(&error, &admission)),
        };
        let op = LiveOp::of(&row, instant_at(row.deadline_ms));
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
        let (_, requested_ms) = deadline_after(request.after_ms)?;
        let (escalated, deadline_ms, current) = {
            let control = lock(&op.control);
            let force = mode == via_store::CloseMode::Force && control.mode != CloseMode::Force;
            let earlier = requested_ms < control.deadline_ms;
            (
                (force || earlier).then(|| {
                    if force {
                        via_store::CloseMode::Force
                    } else {
                        store_mode(control.mode)
                    }
                }),
                requested_ms.min(control.deadline_ms),
                control.current.clone(),
            )
        };
        let Some(escalated) = escalated else {
            return Ok(Accepted::Live(op));
        };
        match self
            .store
            .commit_tree_op_escalation(op.id, escalated, deadline_ms)
            .await
        {
            Ok(_) => {}
            // `done` committed after acceptance read the row open: the
            // owner publishes that result once it gets `admission`.
            Err(StoreError::Constraint(_)) => return Ok(Accepted::Live(op)),
            Err(error) => return Err(self.receipt_failed(&error, admission)),
        }
        let (mode, deadline) = {
            let mut control = lock(&op.control);
            if escalated == via_store::CloseMode::Force {
                control.mode = CloseMode::Force;
            }
            if deadline_ms < control.deadline_ms {
                control.deadline_ms = deadline_ms;
                control.deadline = control.deadline.min(instant_at(deadline_ms));
            }
            (control.mode, control.deadline)
        };
        if let Some(slot) = current.and_then(|session| self.slot(&session)) {
            slot.escalate_close_to(mode, Some(deadline));
        }
        Ok(Accepted::Live(op))
    }

    /// Registers `op` and starts its supervised owner task (ownership
    /// §3.8), under `admission`: a close's sessions join the durable
    /// closing set, which a plain stop and idle exit count. `recovered`
    /// marks a task restart replay started.
    #[expect(
        clippy::expect_used,
        reason = "every Engine is made in its Arc (Engine::open_with), which a borrowed Engine keeps alive"
    )]
    pub(super) fn start_owner(
        &self,
        op: &Arc<LiveOp>,
        row: &TreeOpRow,
        recovered: bool,
        _admission: &Admission<'_>,
    ) {
        if op.close {
            lock(&self.closing).extend(op.closing.iter().cloned());
        }
        lock(&self.tree_ops).insert(op.root.clone(), Arc::clone(op));
        self.tree_owners.send_modify(|owners| *owners += 1);
        let engine = self.me.upgrade().expect("the Engine's own Arc");
        let op = Arc::clone(op);
        let targets = row.targets.clone();
        self.tracker.spawn(async move {
            let ended = engine.own(&op, &targets, recovered).await;
            engine.end_owner(&op, ended).await;
        });
    }

    /// Publishes an owner task's end (ownership §3.8), under `admission`,
    /// which a join holds from its read of the open row to its answer: a
    /// committed result retires the operation; an errored one stays open,
    /// for joins in this daemon and the next start's replay, and with its
    /// closing marks stays unfinished work for idle exit and `--drain`
    /// (§8.5), as does one a refused close stopped; one a force or the
    /// latch stopped leaves the count.
    async fn end_owner(&self, op: &Arc<LiveOp>, ended: Ended) {
        let _admission = self.admission.lock().await;
        let reply = match ended {
            Ended::Done(result) => {
                let mut ops = lock(&self.tree_ops);
                if ops.get(&op.root).is_some_and(|live| Arc::ptr_eq(live, op)) {
                    ops.remove(&op.root);
                }
                Ok(result)
            }
            Ended::Errored => {
                op.errored.store(true, Ordering::Release);
                op.reply.send_replace(Some(Err(errored(op.id))));
                return;
            }
            // A refused close leaves its intent open: unfinished work, as
            // an errored one is.
            Ended::Stopped(error) if !self.forced() && !self.store_failed() => {
                op.reply.send_replace(Some(Err(error)));
                return;
            }
            Ended::Stopped(error) => {
                if op.close {
                    let mut closing = lock(&self.closing);
                    for session in &op.closing {
                        closing.remove(session);
                    }
                }
                Err(error)
            }
        };
        op.reply.send_replace(Some(reply));
        self.tree_owners
            .send_modify(|owners| *owners = owners.saturating_sub(1));
    }

    /// The owner task's body. A force stop or the latch is honoured only
    /// between its steps and in its pure waits: a step that owns a turn's
    /// cancellation or writes the operation runs to its reconciled end.
    async fn own(&self, op: &LiveOp, targets: &TreeTargets, recovered: bool) -> Ended {
        match targets {
            TreeTargets::Turns(turns) => self.own_cancel(op, turns, recovered).await,
            TreeTargets::Sessions(sessions) => self.own_close(op, sessions, recovered).await,
        }
    }

    /// Whether a force stop or the latch asks the owner to stop.
    fn forced(&self) -> bool {
        self.signal.force.borrow().is_some()
    }

    /// `wait` unless a force stop or the latch comes first: for a wait
    /// that owns nothing, so dropping it loses nothing.
    async fn unless_forced<T>(&self, wait: impl Future<Output = T>) -> Result<T, Ended> {
        let mut force = self.signal.force.subscribe();
        tokio::select! {
            biased;
            _ = force.wait_for(Option::is_some) => Err(Ended::Stopped(self.stopped())),
            done = wait => Ok(done),
        }
    }

    /// The reply of an owner a force or the latch stopped.
    fn stopped(&self) -> ApiError {
        if self.store_failed() {
            ApiError::STORE
        } else {
            ApiError::DAEMON_STOPPING
        }
    }

    /// An owner's end on a Store error: a stop after the latch, else the
    /// operation errors (§3.8).
    fn failed_on_store(&self) -> Ended {
        if self.store_failed() {
            Ended::Stopped(ApiError::STORE)
        } else {
            Ended::Errored
        }
    }

    /// A cancel's owner (ownership §3.9): each queued target is cancelled
    /// through its cancellation owner (this task, or the dispatcher whose
    /// claim the gate refused, or whose rolled-back claim it refuses), each
    /// running target gets the cancel order with the operation's absolute
    /// `force_at`; once every queued target is terminal, the early reply;
    /// once every target is terminal, the result and `done`.
    async fn own_cancel(
        &self,
        op: &LiveOp,
        targets: &[(SessionId, TurnNumber)],
        recovered: bool,
    ) -> Ended {
        let force_at = lock(&op.control).deadline;
        for (session, turn) in targets {
            if self.forced() {
                return Ended::Stopped(self.stopped());
            }
            let Some(slot) = self.slot(session) else {
                continue;
            };
            if let CancelStep::Queued = slot.cancel_step(*turn, StopSpec::CancelAt { force_at }) {
                // Owns the turn's cancellation: runs to its outcome.
                let cause = Some((CancelCause::Cancel, rfc3339(SystemTime::now())));
                let cancelled = self
                    .cancel_queued(&slot, session, (*turn, Owner::Request), false, cause)
                    .await;
                if !matches!(cancelled, Cancelled::Committed(_)) {
                    // Rolled back to `Waiting`: the gate refuses its
                    // submission and the dispatcher cancels it.
                    slot.cancel_failed(*turn, cancelled.published());
                }
            }
            // A joined owner's rollback, a plain cancel's or the tree
            // deadline's expiry Store refuses under this operation (§6.3:
            // the stop wins), leaves the turn `Waiting` the same way: the
            // gate's stop check settles it with this operation's cause.
        }
        // The early reply waits for every queued target's cancellation
        // owner: this task's, a joined one's, or the dispatcher's whose
        // claim or rolled-back turn the gate refuses.
        let Ok(rows) = self.store.target_turns(targets.to_vec()).await else {
            return self.failed_on_store();
        };
        for row in rows.iter().filter(|row| !row.submitted && !terminal(row)) {
            #[cfg(test)]
            self.faults.tree_cancel_settling.notify_one();
            match self
                .unless_forced(self.await_terminal(&row.session, row.turn))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Ended::Stopped(error),
                Err(ended) => return ended,
            }
        }
        match self.store.target_turns(targets.to_vec()).await {
            Ok(rows) if rows.iter().any(|row| !terminal(row)) => {
                let (queued, running) = split(&rows);
                op.sent.send_replace(Some(json!({
                    "operation": op.id.0,
                    "node": op.node.as_str(),
                    "state": "running",
                    "targets": {"queued": queued, "running": running},
                    "cleanup": "pending",
                })));
            }
            Ok(_) => {}
            Err(_) => return self.failed_on_store(),
        }
        for (session, turn) in targets {
            match self
                .unless_forced(self.await_terminal(session, *turn))
                .await
            {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Ended::Stopped(error),
                Err(ended) => return ended,
            }
        }
        let Ok(result) = self
            .cancel_result(op.id, &op.node, targets, recovered)
            .await
        else {
            return self.failed_on_store();
        };
        self.before_done().await;
        let done_ms = unix_ms(SystemTime::now());
        match self
            .metadata_write(|| {
                self.store
                    .commit_tree_op_done(op.id, result.clone(), done_ms)
            })
            .await
        {
            Ok(()) => Ended::Done(result),
            Err(ended) => ended,
        }
    }

    /// A close's owner (ownership §3.10): the target sessions deepest
    /// first, each through [`Self::close_target`], then a session node
    /// only while it is open; then the result: a root's `closed`, its
    /// `close_result`, the result and `done` in one transaction, a session
    /// node's result and `done`.
    async fn own_close(&self, op: &LiveOp, targets: &[SessionId], recovered: bool) -> Ended {
        let node = match &op.node {
            Node::Session(session) => Some(session),
            Node::Root(_) => None,
        };
        for session in targets.iter().chain(node) {
            if self.forced() {
                return Ended::Stopped(self.stopped());
            }
            if let Err(ended) = self.close_target(op, session).await {
                return ended;
            }
        }
        let Ok(result) = self.close_result(op.id, &op.node, targets, recovered).await else {
            return self.failed_on_store();
        };
        self.before_done().await;
        match self.finish_close_op(op.id, &op.node, &result).await {
            Ok(()) => Ended::Done(result),
            Err(ended) => ended,
        }
    }

    /// Test seams before an owner's result and `done` write: an open
    /// operation with nothing else left to do.
    #[cfg_attr(
        not(any(test, feature = "test-failpoints")),
        expect(
            clippy::unused_async,
            reason = "async in test builds, where the seams await"
        )
    )]
    async fn before_done(&self) {
        #[cfg(test)]
        self.hold(&self.faults.hold_before_done).await;
        #[cfg(feature = "test-failpoints")]
        let _ = via_store::failpoint::hit_async("core.tree_op.before_done").await;
    }

    /// Commits a close operation's end: a root's closure in one
    /// transaction, or a session node's result and `done`.
    pub(super) async fn finish_close_op(
        &self,
        op: TreeOpId,
        node: &Node,
        result: &Value,
    ) -> Result<(), Ended> {
        let done_ms = unix_ms(SystemTime::now());
        match node {
            Node::Root(_) => {
                self.metadata_write(|| {
                    self.store.commit_root_closed(RootClosure {
                        op,
                        close_result: result.clone(),
                        result: result.clone(),
                        done_ms,
                    })
                })
                .await
            }
            Node::Session(_) => {
                self.metadata_write(|| self.store.commit_tree_op_done(op, result.clone(), done_ms))
                    .await
            }
        }
    }

    /// One target's close (ownership §3.10), under `admission` until its
    /// order is published: a closed session is skipped; otherwise its close
    /// order is published with the operation's mode and remaining deadline,
    /// the `closing` mark being that close's admission step, and the close
    /// path runs as for a C1 `close`. A plain close already in progress is
    /// joined and escalated instead. The close is the slot's: the wait for
    /// it owns nothing and a force ends it.
    async fn close_target(&self, op: &LiveOp, session: &SessionId) -> Result<(), Ended> {
        // The owner between targets, holding no lock: a test seam for an
        // open operation with no running work.
        #[cfg(feature = "test-failpoints")]
        let _ = via_store::failpoint::hit_async("core.tree_op.before_target").await;
        #[cfg(test)]
        if self.faults.hold_before_target.fetch_update(
            Ordering::AcqRel,
            Ordering::Acquire,
            |left| left.checked_sub(1),
        ) == Ok(1)
        {
            self.faults.granted.notify_one();
            self.faults.release.notified().await;
        }
        let admission = self.admission.lock().await;
        if self.store_failed() {
            return Err(Ended::Stopped(ApiError::STORE));
        }
        let Ok(Some(snapshot)) = self.store.session_snapshot(session).await else {
            return Err(self.failed_on_store());
        };
        if snapshot.closed {
            lock(&self.closing).remove(session);
            return Ok(());
        }
        if self.final_shutdown() || *lock(&self.signal.stop) == Some(StopMode::Force) {
            return Err(Ended::Stopped(ApiError::DAEMON_STOPPING));
        }
        let (mode, deadline) = {
            let mut control = lock(&op.control);
            control.current = Some(session.clone());
            (control.mode, control.deadline)
        };
        let slot = self.slot_for(session);
        let watch = if let Some(watch) = slot.close_watch() {
            slot.escalate_close_to(mode, Some(deadline));
            watch
        } else {
            lock(&self.closing).insert(session.clone());
            let (watch, start) = slot.set_close(CloseOrder::new(mode, deadline, None));
            if start {
                self.request_start(session.clone());
            }
            watch
        };
        drop(slot);
        match self
            .unless_forced(self.await_close(watch, admission))
            .await?
        {
            Ok(_) => Ok(()),
            Err(error) if error.kind == ApiError::STORE.kind => Err(self.failed_on_store()),
            Err(error) => Err(Ended::Stopped(error)),
        }
    }

    /// An operation metadata write (ownership §3.8): one known not
    /// committed is retried once, and a second failure errors the
    /// operation; an uncertain one latches. Each failure reaches the hook.
    pub(super) async fn metadata_write<F, W>(&self, write: W) -> Result<(), Ended>
    where
        W: Fn() -> F,
        F: Future<Output = Result<(), StoreError>>,
    {
        for retry in [false, true] {
            let Err(error) = write().await else {
                return Ok(());
            };
            let outcome = WriteOutcome::of(&error);
            let latching = self.store_failure(FailureSite::TreeOp, outcome, FailureScope::Daemon);
            let latches = latching.latches();
            latching.finish().await;
            if latches {
                return Err(Ended::Stopped(ApiError::STORE));
            }
            if retry {
                break;
            }
        }
        Err(Ended::Errored)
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
