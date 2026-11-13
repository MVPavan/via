//! `close` and the `closing` gate (C1 §3.6, §7.1; design §4): the admission
//! step under `admission`, the dispatcher's close pass, and the restart's
//! close completion.

use std::{
    sync::Arc,
    time::{Duration, SystemTime},
};

use serde_json::Value;
use via_store::{
    CancelCause, CloseIntent, ClosedOutcome, ClosedRecord, ClosingOutcome, ClosingRecord,
    KeyedOperation, OperationVerb, StoreError,
};

use super::drive::{Cancelled, Step};
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{CLOSE_ALLOWANCE, CloseOrder, CloseWatch, Owner, Slot, Sweep};
use super::stop::StopMode;
use super::{Admission, Engine, lock};
use crate::api::{DEFAULT_CLOSE_DEADLINE_MS, Event, EventBody, retry_key, rfc3339};
use crate::{ApiError, CloseMode, CloseParams, Deadline, SessionId, retry_identity};

/// Reason recorded on a `close`'s `session.closed` (C1 §7.1).
const CLOSE_REASON: &str = "close";

/// Delay between absence-check passes while groups stay held.
const ABSENCE_POLL: Duration = Duration::from_millis(50);

/// Closing sessions read per page by the restart completion.
const CLOSING_PAGE: u32 = 256;

/// What a keyed close's replay found (design §4 step 2).
enum Replay {
    /// A committed close result.
    Result(Value),
    /// A close attempt in progress under the key.
    InProgress(CloseWatch),
    /// No result and no attempt: new close work.
    New,
}

impl Engine {
    /// C1 §3.6 `close`: design §4's admission step under `admission`, then
    /// the caller waits, holding no lock, for the close attempt's outcome.
    pub async fn close(&self, params: CloseParams, raw_params: &str) -> Result<Value, ApiError> {
        let session = params.session;
        let (hash, _) = self
            .authenticate_existing(&session, params.handle.as_deref())
            .await?;
        let key = retry_key(params.op_key.as_deref())?;
        let deadline_ms = params.deadline_ms.unwrap_or(DEFAULT_CLOSE_DEADLINE_MS);
        if deadline_ms == 0 {
            return Err(ApiError::INVALID_PARAMS);
        }
        let deadline = tokio::time::Instant::now()
            .checked_add(Duration::from_millis(deadline_ms))
            .ok_or(ApiError::INVALID_PARAMS)?;
        let admission = self.admission.lock().await;
        // Step 1: after the latch the reply is `store_error` [O1.D13].
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        let snapshot = self
            .store
            .session_snapshot(&session)
            .await
            .map_err(|_| ApiError::STORE)?
            .ok_or(ApiError::SESSION_NOT_FOUND)?;
        // Step 2: `op_key` replay. Only a committed result and an attempt in
        // progress bypass the fence [r3.1, r4.1].
        let operation = match key {
            Some(key) => {
                let identity = retry_identity(raw_params, &hash, None)?;
                match self.replay(&session, key, identity).await? {
                    Replay::Result(result) => return Ok(result),
                    Replay::InProgress(watch) => return self.await_close(watch, admission).await,
                    Replay::New => Some(CloseIntent {
                        op_key: key.to_owned(),
                        identity,
                    }),
                }
            }
            None => None,
        };
        // Step 3: a closed session's result, derived for any closure.
        if snapshot.closed {
            return self
                .store
                .session_close_result(&session)
                .await
                .map_err(|_| ApiError::STORE)?
                .ok_or(ApiError::STORE);
        }
        // Ownership §3.8: a session an open tree close covers is closed by
        // that operation's owner, deepest first, never by a plain close.
        self.tree_op_fence(&session, true, &admission).await?;
        // Step 4: the stop fence [r1.5, r3.2]: final shutdown was entered,
        // whatever the stop mode, or an idle or force stop was accepted.
        if self.final_shutdown()
            || matches!(
                *lock(&self.signal.stop),
                Some(StopMode::Idle | StopMode::Force)
            )
        {
            return Err(ApiError::DAEMON_STOPPING);
        }
        let slot = self.slot_for(&session);
        // Step 5: a close in progress; a second forcing close escalates it.
        if let Some(watch) = slot.close_watch() {
            if params.mode == CloseMode::Force {
                slot.escalate_close();
            }
            return self.await_close(watch, admission).await;
        }
        let durably_closing = snapshot.closing || lock(&self.closing).contains(&session);
        if !durably_closing {
            // Step 6: `Closing` and the intent row in one transaction;
            // ownership §3.4: refused, with nothing written, while the
            // session has open children.
            let committed = self
                .store
                .commit_closing(ClosingRecord {
                    session_id: session.clone(),
                    operation: operation.clone(),
                })
                .await;
            match committed {
                Ok(ClosingOutcome::Closing) => {}
                Ok(ClosingOutcome::ChildrenOpen(open)) => {
                    drop(slot);
                    self.retire(&session);
                    return Err(ApiError::children_open(open));
                }
                Err(error) => {
                    drop(slot);
                    return Err(self.closing_failed(&session, &error, &admission));
                }
            }
        }
        // Step 7: publication and dispatcher start, atomically under
        // `admission` [r4.4].
        lock(&self.closing).insert(session.clone());
        let order = CloseOrder::new(params.mode, deadline, operation);
        let (watch, start) = slot.set_close(order);
        if start {
            self.request_start(session.clone());
        }
        self.await_close(watch, admission).await
    }

    /// Design §4 step 2 for a keyed close; the caller holds `admission`.
    async fn replay(
        &self,
        session: &SessionId,
        key: &str,
        identity: via_store::Identity,
    ) -> Result<Replay, ApiError> {
        let stored = self
            .store
            .keyed_operation(session, key)
            .await
            .map_err(|_| ApiError::STORE)?;
        Ok(match stored {
            Some(stored) if stored.verb != OperationVerb::Close || stored.identity != identity => {
                return Err(ApiError::IDEMPOTENCY_CONFLICT);
            }
            Some(KeyedOperation {
                result: Some(result),
                ..
            }) => Replay::Result(result),
            // An intent row with no close order is new close work [r4.1].
            Some(_) => self
                .slot(session)
                .and_then(|slot| slot.close_watch())
                .map_or(Replay::New, Replay::InProgress),
            None => Replay::New,
        })
    }

    /// A `Closing` commit that failed (design §4 step 6): not committed, no
    /// state changes; uncertain, memory treats the session as closing, so
    /// `resume` is refused. Either way the failure hook runs.
    fn closing_failed(
        &self,
        session: &SessionId,
        error: &StoreError,
        admission: &Admission<'_>,
    ) -> ApiError {
        if matches!(error, StoreError::Refused(_)) {
            // Closed meanwhile: not possible under `admission`, never a failure.
            self.retire(session);
            return ApiError::SESSION_CLOSED;
        }
        let outcome = WriteOutcome::of(error);
        if outcome.head_unknown() {
            lock(&self.closing).insert(session.clone());
        }
        self.retire(session);
        self.store_failure(
            FailureSite::Closing,
            outcome,
            FailureScope::Session(session),
        )
        .finish_held(admission);
        outcome.api_error()
    }

    /// Subscribes to the close attempt under `admission`, releases it, and
    /// awaits the outcome [r4.6]. The attempt's watch retains its outcome,
    /// so a publication before the subscription still counts [r5.8, r6.6].
    pub(super) async fn await_close(
        &self,
        watch: CloseWatch,
        admission: Admission<'_>,
    ) -> Result<Value, ApiError> {
        #[cfg(test)]
        self.hold(&self.faults.hold_before_subscribe).await;
        // After the order check, before the subscription (design §10).
        #[cfg(feature = "test-failpoints")]
        let _ = via_store::failpoint::hit_async("core.close.before_subscribe").await;
        let mut outcome = watch.subscribe();
        drop(watch);
        drop(admission);
        let reply = outcome
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|reply| reply.clone());
        reply.unwrap_or(Err(ApiError::DAEMON_STOPPING))
    }

    /// The dispatcher's close pass (design §4 dispatcher steps 1–7), after
    /// its force and latch checks. `Some` continues the dispatcher loop, where
    /// a force or latch exit publishes on the close watch; `None` means the
    /// dispatcher exited after `Closed`. `refused` counts Store's refusals of
    /// `Closed` in this attempt.
    pub(super) async fn close_pass(
        &self,
        slot: &Arc<Slot>,
        session: &SessionId,
        refused: &mut bool,
    ) -> Option<Step> {
        let task = slot.close_task()?;
        let cause = (CancelCause::Close, task.requested_at.clone());
        let mut force = self.signal.force.subscribe();
        // Steps 1–2: cancel every `Waiting` turn FIFO with cause `close`;
        // wait for request-owned cancellations. Step 3: a running turn is
        // inline, so none runs here.
        loop {
            if force.borrow().is_some() {
                return Some(Step::Next);
            }
            match slot.sweep(Some(&cause)) {
                Sweep::Done => break,
                Sweep::Wait => {
                    tokio::select! {
                        () = slot.woken() => {}
                        _ = force.wait_for(Option::is_some) => {}
                    }
                }
                Sweep::Cancel(turn, cause) => {
                    let cancelled = self
                        .cancel_queued(slot, session, (turn, Owner::Dispatcher), false, cause)
                        .await;
                    match cancelled {
                        Cancelled::Committed(_) => {}
                        // The claim stays; the read streak retries it on the
                        // dispatcher timer and bounds it (design §7.3).
                        Cancelled::Unread => return Some(Step::Unread(turn)),
                        Cancelled::Failed(_) | Cancelled::Latched | Cancelled::Expired => {
                            slot.cancel_failed(turn, cancelled.published());
                            return Some(Step::Next);
                        }
                    }
                }
            }
        }
        // The order again: a joining tree close may have escalated its mode
        // or deadline (ownership §3.8) while the sweep ran. The slot's order
        // is the one control state; read here, before any cleanup starts.
        let task = slot.close_task().unwrap_or(task);
        // Step 4: the bounded absence check, selecting on force [r5.9].
        // C2 §2 Close: the session's driver closes first, releasing any
        // connection it holds, by the same bound.
        let bound = task
            .deadline
            .min(tokio::time::Instant::now() + CLOSE_ALLOWANCE);
        #[cfg(test)]
        lock(&self.faults.close_cleanup).push((task.mode, bound));
        let mode = match task.mode {
            CloseMode::Graceful => via_adapters::CloseMode::Graceful,
            CloseMode::Force => via_adapters::CloseMode::Force,
        };
        // Joining an idle-lane close (C1 §3.6; C2 §3 idle lanes): before
        // the driver close starts, this close takes it over with its mode
        // and deadline and owns its report; after, it waits for it, and
        // that driver close stays an idle-lane close with no destination
        // (`leftovers` null; `close_lane` returns no report). Either way
        // this waits for the lane's end: the 3 s bounds the driver close
        // only, and the lane's drain follows it, so the wait may outlast
        // that bound and this close's own deadline (critical r4 #3). The result is
        // still derived from durable rows only (T3 design §4 [r1.8]):
        // folding an owned report's cleanup and leftovers into it belongs to
        // S-LEFTOVER (via-jm4.28).
        tokio::select! {
            biased;
            _ = force.wait_for(Option::is_some) => return Some(Step::Next),
            _report = self.close_lane(session, mode, Deadline::at(bound)) => {}
        }
        // An escalation during the driver close shortens the absence
        // check's bound; the driver close keeps the mode it started with
        // (C2 §3: a lane's ending is set once; runtime §6.3's narrow
        // exception).
        let bound = escalated(Some(slot), bound);
        tokio::select! {
            biased;
            _ = force.wait_for(Option::is_some) => return Some(Step::Next),
            // The hook has recorded a failed proof write, and `Closed`
            // derives its cleanup from the durable proofs.
            _ = self.absence_check(session, bound, Some(slot)) => {}
        }
        #[cfg(test)]
        self.hold(&self.faults.hold_before_closed).await;
        // Step 5: under `admission`, force is re-checked [r5.9]; none starts
        // once `failure_pending` is observed [O1.D12].
        let admission = self.admission.lock().await;
        if *lock(&self.signal.stop) == Some(StopMode::Force) || self.store_failed() {
            return Some(Step::Next);
        }
        match self.commit_closed(slot, session, task.operation).await {
            Ok(ClosedOutcome::Closed(result)) => {
                // A confirmed `Closed` leaves the durable closing set [r3.5].
                lock(&self.closing).remove(session);
                slot.finish_close(Ok(result));
                *refused = false;
                // Step 7: notify, then exit and retire the slot.
                if self.exit_held(session, slot, &admission) {
                    return None;
                }
                Some(Step::Next)
            }
            // Step 6 [r1.7]: once more, then `admission_refused`.
            Ok(ClosedOutcome::Unfinished) => {
                if *refused {
                    *refused = false;
                    slot.finish_close(Err(ApiError::CLOSE_REFUSED));
                } else {
                    *refused = true;
                }
                Some(Step::Next)
            }
            Err(outcome) => {
                // `closing` stays durable, and the session in the closing set.
                *refused = false;
                self.store_failure(FailureSite::Closed, outcome, FailureScope::Session(session))
                    .finish_held(&admission);
                slot.finish_close(Err(outcome.api_error()));
                Some(Step::Next)
            }
        }
    }

    /// Design §4's bounded absence check: re-probe passes over held groups,
    /// the session's own first, until nothing is held or `bound`. A group
    /// still unproved leaves the close's cleanup `uncertain`, which `Closed`
    /// derives from the durable proofs; that is not a failure.
    ///
    /// A live close's `slot` carries a joining tree close's escalation
    /// (ownership §3.8): the order is read again right before every pass,
    /// so no pass starts on a superseded bound, and an escalation wakes the
    /// poll sleep. A pass in progress keeps the bound it started with: it
    /// owns its proof writes, which are never abandoned.
    ///
    /// # Errors
    ///
    /// The Store failure of a proof write, as the failure hook classified it,
    /// even when a later pass retried the write: a not-committed proof is
    /// recorded against the session, an uncertain one has latched and ends
    /// the check. The live close leaves both to the hook and derives its
    /// cleanup as above; the restart close completion fails startup on
    /// either [O1.D9].
    async fn absence_check(
        &self,
        session: &SessionId,
        mut bound: tokio::time::Instant,
        slot: Option<&Slot>,
    ) -> Result<(), WriteOutcome> {
        let mut failed = None;
        loop {
            // Right before the pass, whichever way the sleep below ended.
            bound = escalated(slot, bound);
            #[cfg(test)]
            lock(&self.faults.absence_bounds).push(bound);
            // Host ends the pass by `bound` itself, and reports a proof
            // commit that outlived it as uncertain: a second timeout at
            // `bound` here would race that report and could drop it.
            let pass = self
                .adapter
                .reprobe_held(Deadline::at(bound), Some(session.clone()))
                .await;
            if let Some(outcome) = self
                .proof_failures(&pass, FailureScope::Session(session))
                .await
            {
                // An uncertain outcome ends the loop below, so the last
                // outcome recorded is the worst.
                failed = Some(outcome);
            }
            match pass {
                Ok(report) if report.held == report.proved => break,
                // An uncertain proof commit latched (design §7.2 row 12).
                Err(_) => break,
                Ok(_) => {}
            }
            bound = escalated(slot, bound);
            let now = tokio::time::Instant::now();
            if now >= bound {
                break;
            }
            let poll = now + ABSENCE_POLL;
            loop {
                let until = bound.min(poll);
                let Some(slot) = slot else {
                    tokio::time::sleep_until(until).await;
                    break;
                };
                #[cfg(test)]
                self.hold(&self.faults.hold_absence_poll).await;
                // Any wake re-reads the order; only an escalation moves the
                // bound, and the sleep then keeps the earlier one. With the
                // timer and a wake both ready the timer wins: the read
                // before the next pass takes the escalation either way.
                tokio::select! {
                    biased;
                    () = tokio::time::sleep_until(until) => break,
                    () = slot.woken() => bound = escalated(Some(slot), bound),
                }
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Commits `Closed` for a closing session at its head's next sequence;
    /// the caller holds `admission` (lock order `admission` → head). A head
    /// that cannot be read wrote nothing; a corrupt one latches (§7.1).
    async fn commit_closed(
        &self,
        slot: &Slot,
        session: &SessionId,
        operation: Option<CloseIntent>,
    ) -> Result<ClosedOutcome, WriteOutcome> {
        let head = slot
            .head
            .lock(&self.store, session)
            .await
            .map_err(|error| WriteOutcome::of_read(&error))?;
        let event = Event {
            seq: head.next(),
            session_id: session,
            turn: None,
            late: false,
            at: &rfc3339(SystemTime::now()),
            body: EventBody::SessionClosed {
                reason: CLOSE_REASON,
            },
        }
        .to_value()
        .map_err(|_| WriteOutcome::NotCommitted)?;
        let committed = self
            .store
            .commit_closed(ClosedRecord {
                session_id: session.clone(),
                event,
                operation,
            })
            .await;
        match committed {
            Ok(ClosedOutcome::Closed(result)) => {
                head.committed(1);
                // Task 4 design §11.2: a closed-now answer.
                self.session_closed();
                Ok(ClosedOutcome::Closed(result))
            }
            Ok(ClosedOutcome::Unfinished) => Ok(ClosedOutcome::Unfinished),
            Err(error) => {
                let outcome = WriteOutcome::of(&error);
                if outcome.head_unknown() {
                    head.lost();
                }
                Err(outcome)
            }
        }
    }

    /// Every durably `closing` session, read in bounded pages for the
    /// restart close completion (design §4 "Restart").
    pub(super) async fn closing_on_disk(&self) -> Result<Vec<SessionId>, String> {
        let mut sessions = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .store
                .closing_sessions_page(after.clone(), CLOSING_PAGE)
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            let full = page.len() == CLOSING_PAGE as usize;
            after = page.last().cloned();
            sessions.extend(page);
            if !full {
                return Ok(sessions);
            }
        }
    }

    /// A Store failure latched before a restart close's write is finalized
    /// under `admission` and fails startup [O1.D9].
    fn latched_before_closed(
        &self,
        session: &SessionId,
        admission: &Admission<'_>,
    ) -> Result<(), String> {
        if self.store_failed() {
            self.finish_pending(admission);
            return Err(format!(
                "store_error: closing session {session} could not be closed: \
                 Store failure latched while it closed"
            ));
        }
        Ok(())
    }

    /// The restart close completion (design §4): after the queued pass
    /// cancelled the session's queued turns with cause `close`, the
    /// session's lane, a resumed one's, is closed and its end awaited as
    /// for a live close (critical r1 #3), then the Store-failure latch is
    /// checked (critical r2 F7), then one bounded absence check, then,
    /// under `admission` held from a second latch check through the write
    /// (critical r3 #5), `Closed`, derived as for a live close. A lane that
    /// has not ended by `bound` still owns admitted observations: the
    /// session stays `closing` (false). Any failure fails startup [O1.D9].
    pub(super) async fn finish_restart_close(
        &self,
        session: &SessionId,
        bound: tokio::time::Instant,
    ) -> Result<bool, String> {
        let mode = via_adapters::CloseMode::Graceful;
        let closed = self.close_lane(session, mode, Deadline::at(bound));
        if tokio::time::timeout_at(bound, closed).await.is_err() || !self.lane_drained(session) {
            return Ok(false);
        }
        // Critical r2 F7 (runtime §7): a Store failure latched meanwhile,
        // as by the lane close's uncertain journal write, is finalized under
        // `admission` and fails startup before any write here [O1.D9].
        self.latched_before_closed(session, &self.admission.lock().await)?;
        // A failed proof write fails startup before `Closed` [O1.D9].
        if let Err(outcome) = self.absence_check(session, bound, None).await {
            return Err(format!(
                "store_error: closing session {session} could not be closed: \
                 an absence proof was not recorded ({outcome:?})"
            ));
        }
        #[cfg(test)]
        self.hold(&self.faults.hold_before_closed).await;
        // Critical r3 #5: checked again under `admission`, held through
        // `commit_closed`, as a live close does.
        let admission = self.admission.lock().await;
        self.latched_before_closed(session, &admission)?;
        let slot = self.slot_for(session);
        let closed = self.commit_closed(&slot, session, None).await;
        drop(admission);
        drop(slot);
        self.retire(session);
        match closed {
            Ok(ClosedOutcome::Closed(_)) => Ok(true),
            Ok(ClosedOutcome::Unfinished) => Err(format!(
                "store_error: closing session {session} still has unfinished turns"
            )),
            Err(outcome) => Err(format!(
                "store_error: closing session {session} could not be closed ({outcome:?})"
            )),
        }
    }
}

/// `bound`, or the earlier deadline a joining tree close escalated `slot`'s
/// close order to (ownership §3.8).
fn escalated(slot: Option<&Slot>, bound: tokio::time::Instant) -> tokio::time::Instant {
    slot.and_then(Slot::close_task)
        .map_or(bound, |task| bound.min(task.deadline))
}
