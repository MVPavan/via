//! C1 §7.5 crash recovery (runtime-contracts §7): before admission, Host
//! reconciles every committed anchor, then each turn a previous daemon
//! submitted but never ended becomes `unknown` with Host's verified or
//! uncertain cleanup. Nothing is resent: the prompt may have reached the
//! vendor, and process exit proves neither non-submission nor inaction.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

use serde_json::Value;
use via_adapters::{
    Admitted, AnchorRecovery, ObservationBudget, Recovery, SessionCx, SessionDriver, SessionRef,
    observation_channel_in,
};
use via_store::{
    ANCHOR_PAGE_LIMIT, AnchorOwner, CancelCause, SessionRoute, StoreError, TerminalRecord,
    UnfinishedTurn,
};

use std::sync::atomic::Ordering;

use super::drive::{Cancelled, Commit, queued_cancellation};
use super::journal::Head;
use super::lane::Identity;
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{CLOSE_ALLOWANCE, Owner};
use super::resolve::{self, CORRUPT_ROW, Queueing};
use super::stop::stop_outcome;
use super::terminal::terminal_envelope;
use super::{Accepted, Engine, Terminal, TurnRecord, failure, journal};
use crate::api::{Cancel, Event, EventBody, FailureClass, Timestamps, Usage, Warning, rfc3339};
use crate::intake::{Effective, Frozen, TurnPlan};
use crate::{ApiError, Cleanup, Deadline, SessionId, TurnNumber};

/// Event page size, Store's bound.
const PAGE: u32 = 1000;
/// Queued turns read per page by the restart handoff (Store's page bound).
const HANDOFF_PAGE: u32 = 256;

/// What the restart handoff did with the queued turns it found.
#[derive(Debug, Default)]
pub struct Handoff {
    /// Enqueued with their session's dispatcher.
    pub enqueued: usize,
    /// Committed `queued → cancelled` behind an `unknown` predecessor, or
    /// for a durably `closing` session.
    pub cancelled: usize,
    /// Durably `closing` sessions the restart closed (design §4); one
    /// whose lane did not end within the close allowance stays `closing`
    /// (critical r1 #3).
    pub closed: usize,
    /// Failed `failed(store)` without agent I/O because a frozen value in
    /// the queued row is unparseable (design §7.3, O1.D8).
    pub failed: usize,
    /// Failed `failed(deadline_tree)`: their tree's deadline passed while
    /// the daemon was down (ownership §8.2 step 3).
    pub expired: usize,
}
/// Startup budget for Host's anchor reconciliation (its native stop is 3 s).
const HOST_RECOVERY: Duration = Duration::from_secs(5);

impl Engine {
    /// Reconciles committed anchors through Host, then resolves every durable
    /// nonterminal submitted turn as `unknown` and returns how many; the
    /// daemon admits requests only after this succeeds. A queued turn without
    /// submission intent stays queued.
    pub async fn recover(&self) -> Result<usize, String> {
        self.recover_logged(|_, _| {}).await
    }

    /// [`Self::recover`], calling `on_turn` for each turn it resolves as
    /// `unknown` before resolving it: the daemon logs one warning per turn
    /// with its session and turn (Task 4 design §7.6).
    pub async fn recover_logged(
        &self,
        mut on_turn: impl FnMut(&SessionId, TurnNumber) + Send,
    ) -> Result<usize, String> {
        // Design §6.5: every referenced blob is checked, then unreferenced
        // ones (a lost discard, a crash before adoption) are unlinked.
        let store_error = |error| format!("store_error: {error}");
        self.store.verify_blobs().await.map_err(store_error)?;
        self.store.sweep_blobs().await.map_err(store_error)?;
        // K2 (C1 §3.4): a keyed steer a previous daemon left without an
        // outcome gets the uncertain one; its input is never sent again.
        self.store
            .resolve_steer_intents(super::steer::uncertain())
            .await
            .map_err(store_error)?;
        let deadline = Deadline::at(tokio::time::Instant::now() + HOST_RECOVERY);
        let reconciled = self.reconcile(deadline).await?;
        let mut recovered = 0;
        let mut asked = HashSet::new();
        // Critical r1 #2: a resumed driver's lane becomes the session's
        // only once recovery committed every write of its own, so one owner
        // writes the session's sequence at a time; until then the driver's
        // channel holds what it delivers.
        let mut resumed = Vec::new();
        loop {
            let turns = self
                .store
                .unfinished_turns()
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            if turns.is_empty() {
                for (session, resumed) in resumed {
                    Resumed::adopt(resumed, self, &session)?;
                }
                return Ok(recovered);
            }
            // Each resolution commits or fails recovery, so the next read
            // never returns the same turn again.
            for turn in turns {
                // Critical r2 #10: a startup error names the turn or
                // session it failed for, and its cause.
                let scope = format!("turn {}/{}", turn.session_id, turn.turn.get());
                // Critical r1 #10: the turn's frozen values that do not
                // decode fail startup before anything is done for it.
                let effective = serde_json::from_str(&turn.effective).map_err(|error| {
                    RecoverError::Corrupt(format!("frozen effective values do not decode: {error}"))
                        .startup(&scope)
                })?;
                if asked.insert(turn.session_id.clone())
                    && let Some(driver) = self
                        .recover_session(&turn.session_id, &reconciled)
                        .await
                        .map_err(|error| error.startup(&format!("session {}", turn.session_id)))?
                {
                    resumed.push((turn.session_id.clone(), driver));
                }
                on_turn(&turn.session_id, turn.turn);
                self.recover_turn(turn, effective, &reconciled)
                    .await
                    .map_err(|error| error.startup(&scope))?;
                recovered += 1;
            }
        }
    }

    /// The restart handoff (design §10), after `recover` and before
    /// admission. Every durable `queued` turn is read in bounded pages, in
    /// `(session, turn)` order. Behind a durably `unknown` latest submitted
    /// predecessor whose cleanup is settled, with nothing unresolved in
    /// between, the turn is committed `queued → cancelled`
    /// (C1 §7.2, P6). Every other turn is registered like a receipt (counted
    /// queued, active and unresolved, even past the daemon-wide bound) and
    /// enqueued, with its dispatcher start requested. Nothing is resent. Any
    /// Store failure fails startup: the daemon never admits on a partial
    /// handoff.
    ///
    /// A durably `closing` session is finished before admission (design §4
    /// "Restart"): its queued turns are cancelled with cause `close`, then
    /// `Closed` commits after its lane ended and one bounded absence check
    /// ([`Engine::finish_restart_close`]). Open tree operations are
    /// replayed before both (ownership §8.2 step 2,
    /// [`Engine::replay_tree_ops`]), and the sessions a tree close targets
    /// or selects are left out of that completion, their stop winning over
    /// expiry.
    ///
    /// Ownership §8.2 step 3: a queued turn of a tree whose deadline has
    /// passed, with no durable stop (its session is not `closing`) and not
    /// cancelled behind an `unknown` predecessor, is committed
    /// `failed(deadline_tree)` with its notice and never handed to
    /// dispatch. Step 5: each tree with a deadline still ahead and a turn
    /// handed to dispatch gets its timer.
    ///
    /// Design §7.3 (O1.D8): a turn the handoff would enqueue, at its
    /// session's head, whose frozen row is present but unparseable fails
    /// `failed(store)` without agent I/O through `commit_submit_failed`, and
    /// its successors are handed off as usual. That write failing fails
    /// startup (§7.2 row 13). A corrupt turn behind an unresolved
    /// predecessor, or behind an `unknown` one whose cleanup is pending, is
    /// enqueued: the dispatcher's live rule meets it at the head, so turns
    /// still dispatch in order. A turn the handoff cancels is cancelled even
    /// when Store cannot read its row, so it never counts as submitted and
    /// the `unknown` barrier (C1 P6) holds for every turn behind it, across
    /// restarts too.
    pub async fn hand_off_queued(&self) -> Result<Handoff, String> {
        // Ownership §8.2 step 2: open tree operations first, so a tree's
        // sessions close deepest first and the queued turns an operation
        // stops are cancelled with its cause before step 3's expiry; the
        // generic pass below leaves out every session a tree close targets
        // or selects.
        let replayed = self.replay_tree_ops().await?;
        let mut handoff = Handoff {
            cancelled: replayed.cancelled,
            closed: replayed.closed,
            ..Handoff::default()
        };
        let mut closing = self.closing_on_disk().await?;
        closing.retain(|session| !replayed.excluded.contains(session));
        let mut trees = super::deadline::StartTrees::default();
        let mut after = None;
        loop {
            let page = self
                .store
                .queued_turns_page(after.clone(), HANDOFF_PAGE)
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            let full = page.len() == HANDOFF_PAGE as usize;
            after = page.last().cloned();
            for (session, turn) in page {
                let predecessors = self
                    .store
                    .predecessors(&session, turn)
                    .await
                    .map_err(|error| format!("store_error: {error}"))?;
                // The dispatcher's rule (§2.2): only behind an `unknown`
                // predecessor with settled cleanup; pending cleanup waits.
                // Design §6.7: the terminal's facts, never its envelope.
                let unknown = predecessors
                    .last_submitted
                    .as_ref()
                    .filter(|facts| !predecessors.unresolved && facts.state == "unknown");
                let cancel = unknown.is_some_and(|facts| {
                    facts
                        .cancel
                        .as_ref()
                        .is_none_or(|cancel| cancel.cleanup != "pending")
                });
                // A session a replayed tree close still owns is durably
                // `closing` too: its stop wins over expiry (§8.2 step 3).
                let close = closing.contains(&session) || replayed.excluded.contains(&session);
                let cause = close.then(|| (CancelCause::Close, rfc3339(SystemTime::now())));
                // Ownership §8.2 step 3, after step 2's replay: expiry.
                if !cancel && !close && trees.expire(self, &session, turn).await? {
                    handoff.expired += 1;
                    continue;
                }
                if cancel || close {
                    self.restart_cancel(&session, turn, cause).await?;
                    handoff.cancelled += 1;
                    continue;
                } else if !predecessors.unresolved
                    && unknown.is_none()
                    && self.frozen_row_corrupt(&session, turn, true).await?
                {
                    self.fail_corrupt_turn(&session, turn).await?;
                    handoff.failed += 1;
                    continue;
                }
                let slot = self.slot_for(&session);
                self.unresolved.receipt(&session, turn);
                self.active.fetch_add(1, Ordering::AcqRel);
                self.queued.fetch_add(1, Ordering::AcqRel);
                if slot.enqueue(turn) {
                    self.request_start(session.clone());
                }
                trees.enqueued(&session);
                handoff.enqueued += 1;
            }
            if !full {
                break;
            }
        }
        let bound = tokio::time::Instant::now() + CLOSE_ALLOWANCE;
        for session in closing {
            if self.finish_restart_close(&session, bound).await? {
                handoff.closed += 1;
            }
        }
        // Ownership §8.2 step 5: owners resume once admission opens: the
        // tree operations replay left open get their owner tasks, and each
        // tree with a deadline ahead and work handed to dispatch its timer.
        self.start_replayed(replayed.owners).await;
        trees.arm(self);
        Ok(handoff)
    }

    /// Commits a queued turn the restart cancels `queued → cancelled` with
    /// `cause` (C1 P6, its session's close, or a tree operation's replay,
    /// ownership §8.2): through the dispatcher's cancellation, or from its
    /// committed history when Store cannot read its row. Not certainly
    /// durable, it fails startup.
    pub(super) async fn restart_cancel(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        cause: Option<(CancelCause, String)>,
    ) -> Result<(), String> {
        if self.frozen_row_corrupt(session, turn, false).await? {
            return self.cancel_unreadable_turn(session, turn, cause).await;
        }
        let slot = self.slot_for(session);
        self.unresolved.receipt(session, turn);
        self.active.fetch_add(1, Ordering::AcqRel);
        self.queued.fetch_add(1, Ordering::AcqRel);
        if !matches!(
            self.cancel_queued(&slot, session, (turn, Owner::Dispatcher), false, cause)
                .await,
            Cancelled::Committed(_)
        ) {
            return Err(format!(
                "store_error: queued turn {session}/{} could not be cancelled",
                turn.get()
            ));
        }
        Ok(())
    }

    /// Whether `turn`'s queued row holds a frozen value that is present but
    /// unparseable (design §7.3): Store cannot read the row, or, for a turn
    /// the handoff would enqueue (`parse`), Core cannot read its `effective`
    /// or its session's frozen parameters or capabilities (Sol r1 #14).
    /// Any other read failure fails startup.
    async fn frozen_row_corrupt(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        parse: bool,
    ) -> Result<bool, String> {
        match self.store.queued_turn(session, turn).await {
            Ok(Some(queued)) => Ok(parse
                && (serde_json::from_value::<Effective>(queued.effective).is_err()
                    || Frozen::decode(&queued.route).is_none())),
            // Store's own parse of the row's values failed.
            Err(StoreError::CorruptEvidence) => Ok(true),
            Ok(None) => Err(format!(
                "store_error: queued turn {session}/{} is gone",
                turn.get()
            )),
            Err(error) => Err(format!("store_error: {error}")),
        }
    }

    /// Cancels a queued turn the handoff cancels (C1 P6, or its session's
    /// close) although Store cannot read its row: the cancellation needs only
    /// the turn's queueing, which comes from the committed history, and is
    /// otherwise the one `drive.rs`'s `queued_cancellation` builds. The turn
    /// is never submitted, so later turns still see the `unknown`
    /// predecessor. A cancellation that is not certainly durable fails
    /// startup.
    async fn cancel_unreadable_turn(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        cause: Option<(CancelCause, String)>,
    ) -> Result<(), String> {
        let queueing = self
            .queueing(session, turn)
            .await
            .map_err(|_| format!("store_error: {}", ApiError::STORE.kind))?;
        let slot = self.slot_for(session);
        let (started, record, terminal, extras) =
            queued_cancellation(&slot, session, turn, queueing, cause);
        match Self::commit_turn_ended_with(
            &self.store,
            &started,
            record,
            terminal,
            false,
            extras,
            Commit::default(),
        )
        .await
        {
            Ok(durable) if durable.uncertain.is_none() => Ok(()),
            Ok(_) | Err(_) => Err(format!(
                "store_error: queued turn {session}/{} could not be cancelled",
                turn.get()
            )),
        }
    }

    /// Fails a queued turn whose frozen row is corrupt (design §7.2 row 2,
    /// §7.3): `turn.submitted` and `turn.ended` `failed(store)`, with
    /// `cancel: null`, in one `commit_submit_failed` transaction and without
    /// agent I/O. Any failure of the write fails startup (§7.2 row 13).
    /// The corrupt row is recorded first, as the live rule records it, so
    /// `store_failure` reports it once admission opens (§7.5).
    async fn fail_corrupt_turn(&self, session: &SessionId, turn: TurnNumber) -> Result<(), String> {
        let scope = FailureScope::Turn(session, turn);
        self.store_failure(FailureSite::CorruptRow, WriteOutcome::NotCommitted, scope)
            .finish()
            .await;
        // The row itself may be unreadable: its queueing comes from the
        // committed history instead.
        let queueing = self
            .queueing(session, turn)
            .await
            .map_err(|_| format!("store_error: {}", ApiError::STORE.kind))?;
        let slot = self.slot_for(session);
        resolve::commit_submit_failed(
            &self.store,
            &slot.head,
            (session, turn),
            queueing,
            CORRUPT_ROW,
        )
        .await
        .map_err(|error| format!("store_error: {error}"))
    }

    /// The committed queueing of `turn` (its `turn.queued` time and
    /// sequence), read from the session's history, for a row Store cannot
    /// read (design §7.3): shared by the restart handoff and the live
    /// dispatcher. When it cannot be read, the error is the outcome of the
    /// write that needed it: nothing was written, and a corrupt read is
    /// [`WriteOutcome::ReadCorrupt`], which Store's read reply already
    /// recorded (T3-S5 round 3, decision 13).
    pub(super) async fn queueing(
        &self,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Result<Queueing, WriteOutcome> {
        let History {
            queued_at,
            queued_seq,
            ..
        } = self.history(session, turn).await?;
        let (cwd, _, plan) = self
            .frozen(session, false)
            .await
            .map_err(|error| match error {
                RecoverError::Store(error) => WriteOutcome::of_read(&error),
                // Read leniently, the values are never refused.
                RecoverError::Api(_) | RecoverError::Corrupt(_) => WriteOutcome::NotCommitted,
            })?;
        Ok(Queueing {
            queued_at,
            queued_seq,
            cwd,
            plan: Box::new(plan),
        })
    }

    /// The turn's evidence folder, as its envelope names it (C1 §5).
    pub(super) fn evidence_folder(&self, session: &SessionId, turn: TurnNumber) -> String {
        self.store
            .evidence_path(&via_store::EvidenceRoot::relative(session, turn))
            .display()
            .to_string()
    }

    /// The session's frozen `cwd` (design §11.1) and its stored identity
    /// (decision H3), which a rebuilt envelope reports as the live drive
    /// and `logs` would (C1 §5, critical r1 #11).
    ///
    /// `strict` (critical r1 #10): the session's frozen parameters or
    /// capabilities that do not decode are corrupt evidence, never absence,
    /// for a recovered turn that ran under them. A queued turn failed or
    /// cancelled because its row is corrupt (design §7.3) reads them
    /// leniently: that corruption is what its `failed(store)` reports.
    async fn frozen(
        &self,
        session: &SessionId,
        strict: bool,
    ) -> Result<(Option<String>, Option<Identity>, TurnPlan), RecoverError> {
        let Some(snapshot) = self
            .store
            .session_snapshot(session)
            .await
            .map_err(RecoverError::Store)?
        else {
            return Ok((None, None, TurnPlan::default()));
        };
        // The turn's own frozen values are not read back here.
        let plan = if strict {
            TurnPlan {
                frozen: Frozen::decode_cause(&snapshot.route).map_err(RecoverError::Corrupt)?,
                effective: None,
            }
        } else {
            TurnPlan::of(&snapshot.route, None)
        };
        Ok((snapshot.cwd, Identity::stored(&snapshot.route), plan))
    }

    /// Pages through every committed anchor with Host's reports for the same
    /// id range, in bounded memory. An anchor Host did not report in time
    /// stays uncertain; only a Store read or write failure is fatal
    /// (runtime-contracts §7).
    async fn reconcile(&self, deadline: Deadline) -> Result<Reconciled, String> {
        // Critical r1 #9: facts are kept only for the sessions recovery
        // asks about. Store lists at most 1,000 unfinished turns at once
        // (one running per session); past a full list a session it did not
        // name has no kept facts, which are then incomplete.
        let unfinished = self
            .store
            .unfinished_turns()
            .await
            .map_err(|error| format!("store_error: {error}"))?;
        let every = unfinished.len() < UNFINISHED_LIST;
        // x.3.2 X0 item 6.1: the server anchors the turns' links name.
        let linked = unfinished
            .iter()
            .filter_map(|turn| turn.server_anchor.clone())
            .collect();
        let relevant = unfinished.into_iter().map(|turn| turn.session_id).collect();
        let mut reconciled = Reconciled::for_sessions(relevant, every);
        reconciled.linked = linked;
        let mut after = None;
        loop {
            // At expiry paging stops: the unread rest of the inventory leaves
            // every recovered turn uncertain, and startup continues.
            if tokio::time::Instant::now() >= deadline.instant() {
                reconciled.incomplete = true;
                // Design §11: the unread anchors without absence proof still
                // count against the pool, as unidentified groups. One indexed
                // query saturating at the pool (never released during
                // admission, so no more are needed); its failure is a Store
                // failure and fails startup.
                let pool = u32::try_from(self.slot_limit).unwrap_or(u32::MAX);
                self.recovered.save_cursor(after.clone());
                let unread = self
                    .store
                    .unproven_anchors_up_to(after, pool)
                    .await
                    .map_err(|error| format!("store_error: {error}"))?;
                self.recovered.hold_unidentified(&self.slots, unread);
                return Ok(reconciled);
            }
            let owners = self
                .store
                .anchor_owners_page(after.clone(), ANCHOR_PAGE_LIMIT)
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            let Some(last) = owners.last() else {
                return Ok(reconciled);
            };
            let next = last.anchor_id.clone();
            let reports = match self
                .adapter
                .recover_page(after, ANCHOR_PAGE_LIMIT, deadline)
                .await
            {
                Ok(reports) => reports,
                Err(error) if error.is_store_failure() => {
                    return Err(format!("store_error: host reconciliation: {error}"));
                }
                // Unproven evidence: this page stays unreported.
                Err(_) => Vec::new(),
            };
            reconciled.add(&owners, &reports);
            self.hold_unproven(&owners, &reports);
            if owners.len() < ANCHOR_PAGE_LIMIT as usize {
                return Ok(reconciled);
            }
            after = Some(next);
            #[cfg(feature = "test-failpoints")]
            via_store::failpoint::hit_async("core.recovery.page_boundary")
                .await
                .map_err(|error| format!("store_error: {error}"))?;
        }
    }

    /// C2 §2 Recover (AD9, Sol r1 F12): asks the adapter set about
    /// `session` from its stored route identity, with Host's reconciled
    /// facts for it; nothing is submitted. A resumed driver is returned, to
    /// become the session's lane once its unfinished turn is recovered
    /// (critical r1 #2). The session's unfinished turns still end `unknown`
    /// (C1 §7.5), with the cleanup Host's facts prove.
    async fn recover_session(
        &self,
        session: &SessionId,
        reconciled: &Reconciled,
    ) -> Result<Option<Resumed>, RecoverError> {
        let snapshot = self
            .store
            .session_snapshot(session)
            .await
            .map_err(RecoverError::Store)?
            .ok_or(RecoverError::Api(ApiError::STORE))?;
        let (facts, complete) = reconciled.session_facts(session);
        let budget = ObservationBudget::new();
        let (sink, receiver) = observation_channel_in(&budget);
        let cx = SessionCx {
            observations: sink,
            tracker: self.tracker.clone(),
            cancel: self.cancel.child_token(),
        };
        let reference = super::lane::session_ref(&snapshot.route);
        let recovery = bounded(self.adapter.recover(&reference, facts, cx).await, complete);
        #[cfg(test)]
        let (recovery, receiver) = match super::lock(&self.faults.resume).take() {
            Some((driver, receiver)) => (Recovery::Resumed(Box::new(driver)), receiver),
            None => (recovery, receiver),
        };
        #[cfg(test)]
        {
            let answer = match &recovery {
                Recovery::Resumed(_) => "resumed",
                Recovery::Unknown { .. } => "unknown",
                Recovery::Dead { .. } => "dead",
            };
            super::lock(&self.faults.recoveries).push((session.clone(), facts.len(), answer));
        }
        Ok(match recovery {
            Recovery::Resumed(driver) => Some(Resumed {
                driver: *driver,
                receiver,
                budget,
                reference,
                route: snapshot.route,
            }),
            Recovery::Unknown { .. } | Recovery::Dead { .. } => None,
        })
    }

    /// Design §11: a group an earlier daemon left, whose absence recovery did
    /// not prove, holds a harness-process slot until a later Host absence proof
    /// drops its token. Past the pool the groups share the permits held, so
    /// no new child starts until cleanup proves room.
    /// A server-owned group holds one by its server owner, never a
    /// session's (x.3.2 X0 item 6.1).
    fn hold_unproven(&self, owners: &[AnchorOwner], reports: &[AnchorRecovery]) {
        for owner in owners {
            let proved = reports.iter().any(|report| {
                report.anchor_id == owner.anchor_id && report.cleanup == Cleanup::Quiescent
            });
            if !proved {
                let token = self.recovered.hold(&self.slots);
                self.adapter.hold_capacity(
                    owner.anchor_id.clone(),
                    owner.owner.clone(),
                    Box::new(token),
                );
            }
        }
    }

    /// Commits `cancel.requested`, `cancel.settled` with Host's cleanup and
    /// `turn.ended` (`unknown`) after every event the crashed daemon
    /// committed. The envelope names the turn's evidence folder, which is
    /// complete as written (Task 4 design §7.5).
    ///
    /// A durable `cancel.requested` (the crashed daemon's order, or an
    /// earlier recovery attempt's) is kept, with its `at` as
    /// `requested_at`.
    async fn recover_turn(
        &self,
        unfinished: UnfinishedTurn,
        effective: Effective,
        reconciled: &Reconciled,
    ) -> Result<(), RecoverError> {
        let UnfinishedTurn {
            session_id: session,
            turn,
            submitted_at,
            correlation,
            instance,
            server_anchor,
            ..
        } = unfinished;
        let History {
            last_seq,
            queued_at,
            queued_seq,
            started,
            requested_at,
            settled,
            warnings,
        } = self
            .history(&session, turn)
            .await
            .map_err(|_| ApiError::STORE)?;
        #[cfg(test)]
        self.hold(&self.faults.hold_after_history).await;
        // Sol r1 #12: the envelope reports this turn's own frozen values.
        // Critical r1 #10: the session's values that do not decode are
        // corrupt evidence, which fails recovery, and so startup, as
        // Store's own corrupt evidence of an unfinished turn does: nothing
        // is committed in their place.
        let (cwd, identity, mut plan) = self.frozen(&session, true).await?;
        plan.effective = Some(effective);
        let accepted = recovered_acceptance(correlation, started);
        // Recovery runs before admission: this turn's writes are the session's only ones.
        let head = Head::new(Some(last_seq + 1));
        let mut record = recovered_record((&session, turn), &head, accepted);
        let linked = (reconciled, server_anchor.as_deref());
        let cancel = self
            .settle_recovered(&mut record, linked, requested_at, settled)
            .await?;
        let head = head
            .lock(&self.store, &session)
            .await
            .map_err(|_| ApiError::STORE)?;
        let seq = head.next();
        let ended_at = rfc3339(SystemTime::now());
        let mut terminal = recovered_terminal(cancel.clone());
        terminal.warnings.extend(warnings);
        let link_released = terminal.quiescent;
        let event = Event {
            seq,
            session_id: &session,
            turn: Some(turn.get()),
            late: false,
            at: &ended_at,
            body: EventBody::TurnEnded {
                state: terminal.state,
                failure: terminal.failure.clone(),
                stop_reason: terminal.stop_reason,
                cancel: Some(cancel),
            },
        }
        .to_value()?;
        let timestamps = Timestamps {
            queued_at,
            submitted_at: Some(submitted_at),
            accepted_at: record.accepted.as_ref().map(|accepted| accepted.at.clone()),
            ended_at,
        };
        // The crashed daemon's clock is gone: no duration is claimed.
        let envelope = terminal_envelope(
            &session,
            turn,
            terminal,
            record.accepted,
            // A recovered turn was submitted: its folder was named then.
            (cwd, Some(self.evidence_folder(&session, turn))),
            timestamps,
            None,
            (queued_seq, seq),
            // The crashed daemon's samples are gone with it.
            Usage::UNAVAILABLE,
            // Sol r2 #6 (C1 §3.7): the instance the turn recorded.
            (identity, instance, &plan),
        );
        let envelope = serde_json::to_value(&envelope).map_err(|_| ApiError::STORE)?;
        // Ownership §8.3: recovery's `unknown` carries its notice.
        let notice = super::tree::notice(&plan.frozen, &envelope);
        let committed = journal::commit_terminal(
            &self.store,
            TerminalRecord {
                session_id: session,
                turn,
                envelope,
                event,
                steps: Vec::new(),
                link_released,
                notice,
            },
            None,
        )
        .await;
        // Recovery must be certain before admission: an uncertain commit, even
        // one read back as durable, fails startup instead (runtime §7).
        if committed.is_ok_and(|durable| durable.uncertain.is_none()) {
            head.committed(1);
            Ok(())
        } else {
            head.lost();
            Err(ApiError::STORE.into())
        }
    }

    /// Records the recovery stop of the turn's orphaned execution (C1 §7.5):
    /// `forced` only when Host's stop found its vendor live; cleanup
    /// `quiescent` only when Host proved every owned group absent, or when no
    /// anchor intent committed, so no process could exist. A durable
    /// `cancel.requested` (`requested`, its `at`) is the turn's one request
    /// (design §9); otherwise recovery commits it. A durable `cancel.settled`
    /// (`settled`, from a live settlement or an earlier recovery whose
    /// terminal did not commit) is likewise the turn's one settlement: the
    /// terminal cites it and nothing new is committed. A turn linked to a
    /// server anchor (`server_anchor`) has its cleanup from that anchor's
    /// facts; with a settlement, the meet (x.3.2 X0 item 6.2): `quiescent`
    /// only when the settlement says so and the anchor's absence is
    /// proved.
    async fn settle_recovered(
        &self,
        record: &mut TurnRecord,
        (reconciled, server_anchor): (&Reconciled, Option<&str>),
        requested: Option<String>,
        settled: Option<DurableSettlement>,
    ) -> Result<Cancel, ApiError> {
        let (quiescent, forced) = reconciled.cleanup(&record.session, record.turn, server_anchor);
        if let Some(settled) = settled {
            if record.first_failure.is_some() {
                return Err(ApiError::STORE);
            }
            // A settlement is only ever committed after its request.
            let requested_at = requested.ok_or(ApiError::STORE)?;
            let cleanup = match server_anchor {
                Some(_) if !quiescent => "uncertain",
                Some(_) | None => settled.cleanup,
            };
            return Ok(Cancel {
                outcome: settled.outcome,
                cleanup,
                requested_at,
                settled_at: settled.at,
            });
        }
        let (outcome, cleanup) = stop_outcome(quiescent, forced, false);
        let requested_at = if let Some(at) = requested {
            at
        } else {
            let at = rfc3339(SystemTime::now());
            self.commit_event(record, EventBody::CancelRequested {})
                .await;
            at
        };
        let cancel = self.settle(record, requested_at, outcome, cleanup).await;
        if record.first_failure.is_some() {
            // Recovery must be durable before admission; startup fails instead.
            return Err(ApiError::STORE);
        }
        Ok(cancel)
    }

    /// Reads the session's committed events in pages and keeps what the
    /// recovered envelope of `turn` cites. An unreadable or incomplete
    /// history fails with the outcome of the write that needed it, as
    /// [`Engine::queueing`] reports it.
    async fn history(
        &self,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Result<History, WriteOutcome> {
        let mut last_seq = 0;
        let mut queued_at = None;
        let mut queued_seq = None;
        let mut started = None;
        let mut requested_at = None;
        let mut settled = None;
        let mut warnings: Vec<Warning> = Vec::new();
        loop {
            let page = self
                .store
                .events(session, last_seq + 1, PAGE)
                .await
                .map_err(|error| WriteOutcome::of_read(&error))?;
            let full = page.len() == PAGE as usize;
            for stored in page {
                last_seq = stored.seq;
                if stored.event.get("turn").and_then(Value::as_u64) != Some(u64::from(turn.get())) {
                    continue;
                }
                let at = stored.event.get("at").and_then(Value::as_str);
                match stored.event.get("type").and_then(Value::as_str) {
                    Some("turn.queued") => {
                        queued_at = at.map(str::to_owned);
                        queued_seq = Some(stored.seq);
                    }
                    Some("turn.started") => {
                        started = at.map(str::to_owned);
                    }
                    Some("cancel.requested") if requested_at.is_none() => {
                        requested_at = at.map(str::to_owned);
                    }
                    Some("cancel.settled") if settled.is_none() => {
                        settled = Some(
                            DurableSettlement::read(&stored.event)
                                .map_err(|_| WriteOutcome::NotCommitted)?,
                        );
                    }
                    // The turn's own warning: committed while it ran, so
                    // never `late` (C1 §6.1).
                    Some("warning")
                        if stored.event.get("late").and_then(Value::as_bool) == Some(false) =>
                    {
                        let code = stored.event.get("code").and_then(Value::as_str);
                        let data = stored.event.get("data").cloned();
                        if let Some(listed) = code
                            .and_then(|code| Warning::adapter(code, data))
                            .map(Warning::capped)
                            && !warnings.iter().any(|kept| kept.code() == listed.code())
                        {
                            warnings.push(listed);
                        }
                    }
                    _ => {}
                }
            }
            if !full {
                break;
            }
        }
        Ok(History {
            last_seq,
            queued_at: queued_at.ok_or(WriteOutcome::NotCommitted)?,
            queued_seq: queued_seq.ok_or(WriteOutcome::NotCommitted)?,
            started,
            requested_at,
            settled,
            warnings,
        })
    }
}

/// A recovered turn's record at `head`, the session's only writer.
fn recovered_record(
    (session, turn): (&SessionId, TurnNumber),
    head: &std::sync::Arc<Head>,
    accepted: Option<Accepted>,
) -> TurnRecord {
    TurnRecord {
        session: session.clone(),
        turn,
        head: std::sync::Arc::clone(head),
        accepted,
        first_failure: None,
        uncertain: None,
        steps: super::progress::StepTracker::default(),
        vendor: super::lane::VendorRecord::default(),
    }
}

/// A recovered turn's terminal: `unknown` with Core's restart class and the
/// recovery settlement.
fn recovered_terminal(cancel: Cancel) -> Terminal {
    Terminal {
        state: "unknown",
        // C1 §8.2: Core's restart class; the state stays `unknown` (§7.5).
        failure: Some(failure(
            FailureClass::DaemonRestart,
            "the daemon restarted before the turn ended".to_owned(),
            None,
        )),
        // C1 §7.6: an unconfirmed outcome, like transport loss, is an error.
        stop_reason: "error",
        vendor_stop_reason: None,
        final_text: Some(String::new()),
        final_text_file: None,
        exit: None,
        warnings: Vec::new(),
        quiescent: cancel.cleanup == "quiescent",
        cancel: Some(cancel),
    }
}

/// Acceptance is reported only when both its evidence and its event
/// committed. Its vendor turn ID is the tagged correlation's (critical r1
/// #10); a token names none.
fn recovered_acceptance(correlation: Option<String>, started: Option<String>) -> Option<Accepted> {
    match (correlation, started) {
        (Some(correlation), Some(at)) => Some(Accepted {
            at,
            vendor_turn_id: correlation
                .strip_prefix(super::drive::VENDOR_CORRELATION)
                .map(str::to_owned),
        }),
        _ => None,
    }
}

/// A driver recovery resumed, with its session channel, not yet the
/// session's lane ([`Engine::recover_session`], [`Engine::recover_logged`]).
struct Resumed {
    driver: SessionDriver,
    receiver: tokio::sync::mpsc::Receiver<Admitted>,
    budget: ObservationBudget,
    reference: SessionRef,
    route: SessionRoute,
}

impl Resumed {
    /// Makes the driver `session`'s lane: its actor starts consuming.
    fn adopt(self, engine: &Engine, session: &SessionId) -> Result<(), String> {
        engine.adopt_lane(
            session,
            (self.driver, self.receiver, self.budget),
            (self.reference, &self.route),
        )
    }
}

/// What a recovered turn's envelope cites from the committed history.
struct History {
    /// The session's last committed sequence.
    last_seq: u64,
    queued_at: String,
    /// Sequence of the turn's `turn.queued`: the envelope's `first_seq`.
    queued_seq: u64,
    /// `turn.started` time, when acceptance's event committed.
    started: Option<String>,
    /// `at` of the turn's first durable `cancel.requested`.
    requested_at: Option<String>,
    /// The turn's first durable `cancel.settled`.
    settled: Option<DurableSettlement>,
    /// The turn's own committed adapter warnings of C1 §5's closed list,
    /// one per code, the first kept (C2 §4), as the live turn's envelope
    /// would have carried them.
    warnings: Vec<Warning>,
}

/// A durable `cancel.settled`: what the recovered terminal's `cancel` cites.
#[derive(Debug, PartialEq, Eq)]
struct DurableSettlement {
    at: String,
    outcome: &'static str,
    cleanup: &'static str,
}

impl DurableSettlement {
    /// Reads a committed `cancel.settled`; a value outside C1 §3.5's sets
    /// is corrupt evidence.
    fn read(event: &Value) -> Result<Self, ApiError> {
        let field = |name: &str| event.get(name).and_then(Value::as_str);
        let outcome = ["requested", "acknowledged", "forced", "unknown"]
            .into_iter()
            .find(|known| field("outcome") == Some(*known));
        let cleanup = ["quiescent", "uncertain", "pending"]
            .into_iter()
            .find(|known| field("cleanup") == Some(*known));
        match (field("at"), outcome, cleanup) {
            (Some(at), Some(outcome), Some(cleanup)) => Ok(Self {
                at: at.to_owned(),
                outcome,
                cleanup,
            }),
            _ => Err(ApiError::STORE),
        }
    }
}

/// Host's cleanup evidence for running turns, checked against every
/// committed anchor; anchors of already-ended turns are only counted.
#[derive(Default)]
struct Reconciled {
    /// `(quiescent, forced)` per running owning turn of a committed anchor.
    turns: HashMap<(SessionId, TurnNumber), (bool, bool)>,
    /// The server anchors the unfinished turns' links name (x.3.2 X0 item
    /// 6.1).
    linked: HashSet<String>,
    /// Whether each [`Self::linked`] anchor Host reported is quiescent.
    /// Its force is the server's: C2 lets server-anchor facts reach turns
    /// only as cleanup.
    servers: HashMap<String, bool>,
    /// Host's reports for every committed anchor of each session with an
    /// unfinished turn, one an earlier, ended turn owns included: the facts
    /// its adapter recovery is given (C2 §2 Recover, Sol r2 #7). At most
    /// [`RECOVERY_FACTS`] in all (critical r1 #9).
    facts: HashMap<SessionId, Vec<AnchorRecovery>>,
    /// Sessions with unfinished turns and a committed anchor Host returned
    /// no report for, or one past the cap.
    unreported: HashSet<SessionId>,
    /// Committed anchors Host returned no report for; each stays uncertain.
    missing: usize,
    /// The deadline stopped paging before the whole inventory was read.
    incomplete: bool,
    /// The sessions with unfinished turns, whose recovery asks for facts.
    relevant: HashSet<SessionId>,
    /// [`Self::relevant`] lists every session with an unfinished turn.
    every: bool,
    /// Facts kept, against [`RECOVERY_FACTS`].
    kept: usize,
}

/// Host facts recovery keeps across sessions (critical r1 #9): past it a
/// session's facts are incomplete, so its answer is never `Dead`.
const RECOVERY_FACTS: usize = 1024;

/// The most unfinished turns one Store list returns
/// (`Store::unfinished_turns`, `LIMIT 1000`).
const UNFINISHED_LIST: usize = 1000;

impl Reconciled {
    /// Facts for `relevant`'s sessions only, `every` one with an
    /// unfinished turn when true.
    fn for_sessions(relevant: HashSet<SessionId>, every: bool) -> Self {
        Self {
            relevant,
            every,
            ..Self::default()
        }
    }

    /// Folds one inventory page and Host's reports for the same id range.
    fn add(&mut self, owners: &[AnchorOwner], reports: &[AnchorRecovery]) {
        for anchor in owners {
            let (session_id, turn) = match &anchor.owner {
                via_store::ProcessOwner::Turn { session_id, turn } => (session_id, turn),
                via_store::ProcessOwner::Server { .. } => {
                    self.add_server(anchor, reports);
                    continue;
                }
            };
            let owner = TurnOwner {
                anchor_id: &anchor.anchor_id,
                session_id,
                turn: *turn,
                turn_running: anchor.turn_running,
            };
            let report = reports.iter().find(|report| {
                report.anchor_id == *owner.anchor_id && report.owner == anchor.owner
            });
            if report.is_none() {
                self.missing += 1;
            }
            // Critical r1 #9: only a session recovery asks about keeps its
            // facts, within the cap; past it the session's are incomplete.
            if self.relevant.contains(owner.session_id) {
                match report {
                    Some(report) if self.kept < RECOVERY_FACTS => {
                        self.kept += 1;
                        self.facts
                            .entry(owner.session_id.clone())
                            .or_default()
                            .push(AnchorRecovery {
                                anchor_id: report.anchor_id.clone(),
                                generation: report.generation.clone(),
                                owner: report.owner.clone(),
                                cleanup: report.cleanup,
                                forced: report.forced,
                            });
                    }
                    Some(_) | None => {
                        self.unreported.insert(owner.session_id.clone());
                    }
                }
            }
            if !owner.turn_running {
                continue;
            }
            let entry = self
                .turns
                .entry((owner.session_id.clone(), owner.turn))
                .or_insert((true, false));
            if let Some(report) = report {
                entry.0 &= report.cleanup == Cleanup::Quiescent;
                entry.1 |= report.forced;
            } else {
                // An unreported anchor is never proved absent.
                entry.0 = false;
            }
        }
    }

    /// Folds a server-owned anchor (x.3.2 X0 item 6.1): its cleanup is kept
    /// only when a link of an unfinished turn names it, and its force never
    /// (C2: server-anchor facts reach turns only as cleanup). No session's
    /// facts are fabricated from it.
    fn add_server(&mut self, anchor: &AnchorOwner, reports: &[AnchorRecovery]) {
        let report = reports
            .iter()
            .find(|report| report.anchor_id == anchor.anchor_id && report.owner == anchor.owner);
        if report.is_none() {
            self.missing += 1;
        }
        if self.linked.contains(&anchor.anchor_id) {
            let quiescent = report.is_some_and(|report| report.cleanup == Cleanup::Quiescent);
            self.servers.insert(anchor.anchor_id.clone(), quiescent);
        }
    }

    /// Host's reports for every committed anchor of `session` (C2 §2
    /// Recover), and whether they are complete: the whole inventory was
    /// read, `session` was among those whose facts were kept, and every
    /// anchor of the session has a kept report.
    fn session_facts(&self, session: &SessionId) -> (&[AnchorRecovery], bool) {
        let facts = self.facts.get(session).map_or(&[][..], Vec::as_slice);
        let known = self.every || self.relevant.contains(session);
        (
            facts,
            known && !self.incomplete && !self.unreported.contains(session),
        )
    }

    /// `(quiescent, forced)` for a turn. A turn linked to `server_anchor`
    /// has that anchor's cleanup, none reported proving nothing, and is
    /// never forced by it (x.3.2 X0 item 6.1). Otherwise, with a complete
    /// inventory and no committed anchor intent no process could exist, so
    /// nothing needs cleaning. An incomplete inventory proves nothing for
    /// any turn.
    fn cleanup(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        server_anchor: Option<&str>,
    ) -> (bool, bool) {
        let (quiescent, forced) = match server_anchor {
            Some(anchor) => (self.servers.get(anchor).copied().unwrap_or(false), false),
            None => self
                .turns
                .get(&(session.clone(), turn))
                .copied()
                .unwrap_or((true, false)),
        };
        (quiescent && !self.incomplete, forced)
    }
}

/// A turn-owned anchor of the inventory.
struct TurnOwner<'a> {
    anchor_id: &'a String,
    session_id: &'a SessionId,
    turn: TurnNumber,
    turn_running: bool,
}

/// An adapter's recovery answer on facts that are `complete` or not:
/// incomplete Host evidence never proves every process of the session gone
/// (C2 §2 Recover rows, Sol r2 #7), so `Dead` becomes `Unknown`.
fn bounded(recovery: Recovery, complete: bool) -> Recovery {
    match recovery {
        Recovery::Dead { .. } if !complete => Recovery::Unknown {
            reason: "Host's evidence for the session is incomplete".to_owned(),
        },
        recovery @ (Recovery::Resumed(_) | Recovery::Unknown { .. } | Recovery::Dead { .. }) => {
            recovery
        }
    }
}

/// Why a turn's recovery, and so startup, failed (critical r2 #10): Core's
/// or Store's error, or a frozen value that does not decode, with its
/// cause.
pub(super) enum RecoverError {
    Api(ApiError),
    Store(StoreError),
    Corrupt(String),
}

impl From<ApiError> for RecoverError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl RecoverError {
    /// The startup error, naming the turn or session it failed for.
    fn startup(self, scope: &str) -> String {
        match self {
            Self::Api(error) => format!("store_error: {scope}: {}", error.kind),
            Self::Store(error) => format!("store_error: {scope}: {error}"),
            Self::Corrupt(cause) => format!("store_error: {scope}: {cause}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AnchorOwner, AnchorRecovery, Cleanup, DurableSettlement, Reconciled, Recovery, SessionId,
        TurnNumber, bounded,
    };
    use via_store::AnchorPhase;

    /// Reconciliation for every session `sessions` names, the sessions
    /// with unfinished turns.
    fn relevant(sessions: &[&SessionId]) -> Reconciled {
        Reconciled::for_sessions(
            sessions.iter().map(|&session| session.clone()).collect(),
            true,
        )
    }

    fn owner(anchor_id: &str, session: &SessionId, turn_running: bool) -> AnchorOwner {
        at_phase(
            anchor_id,
            session,
            turn_running,
            Some(AnchorPhase::ArmIntent),
        )
    }

    fn at_phase(
        anchor_id: &str,
        session: &SessionId,
        turn_running: bool,
        phase: Option<AnchorPhase>,
    ) -> AnchorOwner {
        AnchorOwner {
            anchor_id: anchor_id.to_owned(),
            owner: via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: TurnNumber::try_from(1).expect("turn"),
            },
            turn_running,
            phase,
        }
    }

    fn report(anchor_id: &str, session: &SessionId, cleanup: Cleanup) -> AnchorRecovery {
        AnchorRecovery {
            anchor_id: anchor_id.to_owned(),
            generation: "g".to_owned(),
            owner: via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: TurnNumber::try_from(1).expect("turn"),
            },
            cleanup,
            forced: false,
        }
    }

    #[test]
    fn an_anchor_without_a_report_is_never_quiescent_and_is_counted_missing() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let turn = TurnNumber::try_from(1).expect("turn");
        let mut reconciled = relevant(&[&session]);
        reconciled.add(
            &[owner("a1", &session, true), owner("a2", &session, true)],
            &[report("a1", &session, Cleanup::Quiescent)],
        );
        assert_eq!(reconciled.missing, 1);
        assert_eq!(reconciled.cleanup(&session, turn, None), (false, false));
    }

    #[test]
    fn a_page_without_reports_after_the_deadline_stays_uncertain() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let turn = TurnNumber::try_from(1).expect("turn");
        let mut reconciled = relevant(&[&session]);
        reconciled.add(
            &[owner("a1", &session, true)],
            &[report("a1", &session, Cleanup::Quiescent)],
        );
        reconciled.add(&[owner("a2", &session, true)], &[]);
        assert_eq!(reconciled.missing, 1);
        assert_eq!(reconciled.cleanup(&session, turn, None), (false, false));
    }

    #[test]
    fn an_incomplete_inventory_leaves_every_turn_uncertain() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let unseen = SessionId::try_from("s_000000000001").expect("session");
        let turn = TurnNumber::try_from(1).expect("turn");
        let mut reconciled = relevant(&[&session, &unseen]);
        reconciled.add(
            &[owner("a1", &session, true)],
            &[report("a1", &session, Cleanup::Quiescent)],
        );
        reconciled.incomplete = true;
        assert_eq!(reconciled.cleanup(&session, turn, None), (false, false));
        assert_eq!(reconciled.cleanup(&unseen, turn, None), (false, false));
    }

    #[test]
    fn verified_uncertainty_stays_uncertain_and_ended_turns_are_not_retained() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let other = SessionId::try_from("s_000000000001").expect("session");
        let ended = SessionId::try_from("s_000000000002").expect("session");
        let turn = TurnNumber::try_from(1).expect("turn");
        let mut reconciled = relevant(&[&session, &other, &ended]);
        reconciled.add(
            &[
                owner("a1", &session, true),
                owner("b1", &other, true),
                owner("c1", &ended, false),
            ],
            &[
                report("a1", &session, Cleanup::Uncertain),
                report("b1", &other, Cleanup::Quiescent),
                report("c1", &ended, Cleanup::Quiescent),
            ],
        );
        assert_eq!(reconciled.missing, 0);
        assert_eq!(reconciled.cleanup(&session, turn, None), (false, false));
        assert_eq!(reconciled.cleanup(&other, turn, None), (true, false));
        assert_eq!(reconciled.turns.len(), 2);
    }

    /// Sol r2 #7 (C2 §2 Recover): a session's recovery facts are Host's
    /// reports for every committed anchor of the session, a persistent
    /// anchor an earlier, ended turn owns included; a committed anchor
    /// without a report, or an inventory the deadline cut, makes them
    /// incomplete, and incomplete facts never give `Dead`.
    #[test]
    fn recovery_facts_cover_every_session_anchor_and_incomplete_ones_never_give_dead() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let unreported = SessionId::try_from("s_000000000001").expect("session");
        let mut reconciled = relevant(&[&session, &unreported]);
        reconciled.add(
            &[
                owner("a1", &session, true),
                // An earlier turn's persistent anchor survives.
                owner("a0", &session, false),
                owner("b1", &unreported, true),
                owner("b0", &unreported, false),
            ],
            &[
                report("a1", &session, Cleanup::Quiescent),
                report("a0", &session, Cleanup::Uncertain),
                report("b1", &unreported, Cleanup::Quiescent),
            ],
        );
        let (facts, complete) = reconciled.session_facts(&session);
        let mut anchors: Vec<&str> = facts.iter().map(|fact| fact.anchor_id.as_str()).collect();
        anchors.sort_unstable();
        assert_eq!(anchors, ["a0", "a1"]);
        assert!(complete);
        let (facts, complete) = reconciled.session_facts(&unreported);
        assert_eq!(facts.len(), 1);
        assert!(!complete, "b0 has no report");
        let dead = || Recovery::Dead {
            evidence: "e".to_owned(),
        };
        assert!(matches!(bounded(dead(), false), Recovery::Unknown { .. }));
        assert!(matches!(bounded(dead(), true), Recovery::Dead { .. }));
        reconciled.incomplete = true;
        assert!(!reconciled.session_facts(&session).1, "a cut inventory");
    }

    /// A durable `cancel.settled` is read back as committed; a value outside
    /// C1 §3.5's sets, or a missing `at`, is corrupt evidence.
    #[test]
    fn a_durable_settlement_reads_only_c1_values() {
        let event = |outcome: &str, cleanup: &str| serde_json::json!({"type":"cancel.settled","at":"t","outcome":outcome,"cleanup":cleanup});
        assert_eq!(
            DurableSettlement::read(&event("acknowledged", "pending")).ok(),
            Some(DurableSettlement {
                at: "t".to_owned(),
                outcome: "acknowledged",
                cleanup: "pending",
            })
        );
        assert!(DurableSettlement::read(&event("stopped", "quiescent")).is_err());
        assert!(DurableSettlement::read(&event("forced", "gone")).is_err());
        assert!(
            DurableSettlement::read(&serde_json::json!({"outcome":"forced","cleanup":"quiescent"}))
                .is_err()
        );
    }

    /// Critical r1 #9 (runtime §8: bounded holders): recovery keeps Host's
    /// facts only for sessions with unfinished turns, a persistent anchor
    /// of an earlier turn included (Sol r2 #7), and at most
    /// [`RECOVERY_FACTS`] in all; past the cap a session's facts are
    /// incomplete, so they never give `Dead`. A session the unfinished list
    /// may have missed is never complete either.
    #[test]
    fn recovery_keeps_bounded_facts_of_sessions_with_unfinished_turns() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let historical = SessionId::try_from("s_000000000001").expect("session");
        let mut reconciled = relevant(&[&session]);
        let mut owners = vec![owner("a1", &session, true), owner("a0", &session, false)];
        let mut reports = vec![
            report("a1", &session, Cleanup::Quiescent),
            report("a0", &session, Cleanup::Quiescent),
        ];
        for anchor in 0..10 {
            let anchor = format!("h{anchor}");
            owners.push(owner(&anchor, &historical, false));
            reports.push(report(&anchor, &historical, Cleanup::Quiescent));
        }
        // A historical anchor without a report.
        owners.push(owner("hx", &historical, false));
        reconciled.add(&owners, &reports);
        assert_eq!(reconciled.session_facts(&session).0.len(), 2);
        assert!(reconciled.session_facts(&session).1);
        assert!(
            !reconciled.facts.contains_key(&historical) && reconciled.unreported.is_empty(),
            "nothing is kept of a session with no unfinished turn"
        );
        // The cap.
        let mut capped = relevant(&[&session]);
        let (owners, reports): (Vec<_>, Vec<_>) = (0..=super::RECOVERY_FACTS)
            .map(|anchor| {
                let anchor = format!("c{anchor}");
                (
                    owner(&anchor, &session, false),
                    report(&anchor, &session, Cleanup::Quiescent),
                )
            })
            .unzip();
        capped.add(&owners, &reports);
        let (facts, complete) = capped.session_facts(&session);
        assert!(facts.len() <= super::RECOVERY_FACTS);
        assert!(!complete, "past the cap the facts are incomplete");
        // A list that may have missed sessions proves nothing for them.
        let partial = Reconciled::for_sessions(std::iter::once(session.clone()).collect(), false);
        assert!(!partial.session_facts(&historical).1);
    }

    /// x.3.2 X0 item 6.1 (C2: server-anchor facts reach turns only as
    /// cleanup): recovery's stop found a linked server live (`forced`,
    /// Host's `stopped_live: true`) and proved its group gone. The linked
    /// turn's cleanup is `quiescent`, but the force is the server's, never
    /// the turn's: no `cancel.outcome: forced`.
    #[test]
    fn a_server_force_never_reaches_its_linked_turns() {
        let session = SessionId::try_from("s_000000000000").expect("session");
        let turn = TurnNumber::try_from(1).expect("turn");
        let mut reconciled = relevant(&[&session]);
        reconciled.linked.insert("0-server".to_owned());
        let server = via_store::ProcessOwner::Server {
            server_id: via_store::ServerId::try_from("v_000000000001").expect("server"),
        };
        let anchor = AnchorOwner {
            owner: server.clone(),
            ..owner("0-server", &session, false)
        };
        let stopped = AnchorRecovery {
            owner: server,
            forced: true,
            ..report("0-server", &session, Cleanup::Quiescent)
        };
        reconciled.add(&[anchor], &[stopped]);
        assert_eq!(
            reconciled.cleanup(&session, turn, Some("0-server")),
            (true, false)
        );
        assert_eq!(
            super::stop_outcome(true, false, false),
            ("requested", "quiescent")
        );
    }
}
