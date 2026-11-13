//! A tree operation's supervised owner task (ownership §3.8–§3.10): a
//! cancel's queued and running targets, a close's targets deepest first,
//! the operation's result and `done`, and its metadata writes. Acceptance
//! and joins are [`super::tree_op`]'s.

use std::sync::{Arc, Weak, atomic::Ordering};
use std::time::SystemTime;

use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::Instant;
use via_store::{CancelCause, Node, RootClosure, StoreError, TreeOpId, TreeOpRow, TreeTargets};

use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{CancelStep, CloseOrder, Owner, QueuedOutcome, Slot, StopSpec};
use super::stop::StopMode;
use super::tree::unix_ms;
use super::tree_op::LiveOp;
use super::tree_result::{split, terminal};
use super::{Admission, Engine, lock};
use crate::api::rfc3339;
use crate::{ApiError, SessionId, TurnNumber};

/// A joined queued cancellation's outcome.
type Joined = watch::Receiver<Option<QueuedOutcome>>;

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

impl Engine {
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
        let owning = Owning {
            engine: Weak::clone(&self.me),
            op: Arc::clone(op),
        };
        let targets = row.targets.clone();
        self.tracker.spawn(async move {
            let ended = engine.own(&owning.op, &targets, recovered).await;
            engine.end_owner(&owning.op, ended).await;
        });
    }

    /// Owner tasks that panicked since the Engine opened (runtime §2).
    pub(super) fn failed_owners(&self) -> usize {
        self.tree_owners_failed.load(Ordering::Acquire)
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
                op.error();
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
    /// through its cancellation owner (this task, one it joined, or the
    /// dispatcher whose claim the gate refused or to which a rollback was
    /// handed), each running target gets the cancel order with the
    /// operation's absolute `force_at`; once every queued target is
    /// terminal, the early reply; once every target is terminal, the result
    /// and `done`. No queued target is left waiting for a harness-process
    /// slot (runtime §6.3).
    async fn own_cancel(
        &self,
        op: &LiveOp,
        targets: &[(SessionId, TurnNumber)],
        recovered: bool,
    ) -> Ended {
        let force_at = lock(&op.control).deadline;
        let mut joined = Vec::new();
        for (session, turn) in targets {
            if self.forced() {
                return Ended::Stopped(self.stopped());
            }
            let Some(slot) = self.slot(session) else {
                continue;
            };
            if let Some(outcome) = self.cancel_step(&slot, session, *turn, force_at).await {
                joined.push((slot, session, *turn, outcome));
            }
        }
        if let Err(ended) = self.settle_joined(joined, force_at).await {
            return ended;
        }
        // The early reply waits for every queued target's cancellation
        // owner: this task's, a joined one's, or the dispatcher's whose
        // claim the gate refuses or to which a rollback was handed.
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
                    "recovered": recovered,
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

    /// Waits for the queued cancellations this task joined (ownership
    /// §3.9). One that rolled back (a plain cancel's or an expiry's, known
    /// not committed) left its turn `Waiting`, where the
    /// dispatcher waits for a harness-process slot before the gate: the
    /// turn is stepped again, and this task owns it. A joined expiry
    /// that Store refuses under this operation (§6.3: the stop wins) is
    /// handed to its dispatcher with this operation's cause; its outcome
    /// is that cancellation's.
    async fn settle_joined(
        &self,
        joined: Vec<(Arc<Slot>, &SessionId, TurnNumber, Joined)>,
        force_at: Instant,
    ) -> Result<(), Ended> {
        for (slot, session, turn, mut outcome) in joined {
            loop {
                #[cfg(test)]
                self.faults.tree_cancel_settling.notify_one();
                let published = self
                    .unless_forced(async {
                        outcome
                            .wait_for(Option::is_some)
                            .await
                            .ok()
                            .and_then(|outcome| *outcome)
                    })
                    .await?;
                if !matches!(
                    published,
                    Some(QueuedOutcome::NotCommitted | QueuedOutcome::ReadFailed)
                ) {
                    break;
                }
                match self.cancel_step(&slot, session, turn, force_at).await {
                    Some(next) => outcome = next,
                    None => break,
                }
            }
        }
        Ok(())
    }

    /// A cancel's step for one target (ownership §3.9): a `Waiting` turn's
    /// cancellation is this task's, run to its outcome; a claimed or
    /// running one gets the order with the operation's `force_at`. Returns
    /// the outcome of a cancellation another owner holds, joined.
    ///
    /// A rollback of this task's own cancellation, known not committed, is
    /// handed to the dispatcher with this operation's cause, as a gated
    /// turn is (runtime §6.3): it is cancelled with no harness-process
    /// slot, and callers joined on it wait for that outcome. An uncertain
    /// one stays `Cancelling`: the daemon latches.
    async fn cancel_step(
        &self,
        slot: &Slot,
        session: &SessionId,
        turn: TurnNumber,
        force_at: Instant,
    ) -> Option<Joined> {
        match slot.cancel_step(turn, StopSpec::CancelAt { force_at }) {
            CancelStep::Queued => {
                // Owns the turn's cancellation: runs to its outcome.
                let _held = Held { slot, turn };
                #[cfg(test)]
                if self
                    .faults
                    .owner_panics
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
                {
                    panic!("an injected tree operation owner failure");
                }
                let cause = Some((CancelCause::Cancel, rfc3339(SystemTime::now())));
                let cancelled = self
                    .cancel_queued(slot, session, (turn, Owner::Request), false, cause)
                    .await;
                match cancelled.published() {
                    QueuedOutcome::Committed => {}
                    QueuedOutcome::Uncertain => slot.cancel_failed(turn, QueuedOutcome::Uncertain),
                    QueuedOutcome::NotCommitted | QueuedOutcome::ReadFailed => {
                        slot.gated(turn, CancelCause::Cancel);
                    }
                }
                None
            }
            CancelStep::Joined(outcome) => Some(outcome),
            CancelStep::Ordered(_) | CancelStep::Settling(_) | CancelStep::Absent => None,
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
}

/// An owner task's supervision (runtime §2), held by the task as a deadline
/// timer holds its registration: however the task ends, its operation is
/// answered. A panic is an internal fault, never retried in this daemon: it
/// counts as a failed task for final shutdown's report, and the operation
/// errors as a Store failure errors it (ownership §3.8): its waiters and
/// joins get `store_error` with `operation_state: "open"`, and its intent,
/// fences and `closing` marks stay in Store for the next start's replay,
/// unfinished work for idle exit and `--drain` (runtime §6.3). It does not
/// latch: the owner writes Store only through paths that report their own
/// failures. A queued target the task held is released by [`Held`].
struct Owning {
    engine: Weak<Engine>,
    op: Arc<LiveOp>,
}

impl Drop for Owning {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        if let Some(engine) = self.engine.upgrade() {
            engine.tree_owners_failed.fetch_add(1, Ordering::AcqRel);
        }
        self.op.error();
    }
}

/// A queued target's cancellation an owner task holds. If the task panics
/// holding it, the turn goes to its dispatcher with the operation's cause,
/// as a rollback does (runtime §6.3): cancelled with no harness-process
/// slot, its joined callers answered by that cancellation, and nothing
/// left owned by the dead task. A turn already popped is untouched.
struct Held<'a> {
    slot: &'a Slot,
    turn: TurnNumber,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.slot.gated(self.turn, CancelCause::Cancel);
        }
    }
}
