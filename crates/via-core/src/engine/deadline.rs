//! A tree's aggregate deadline in Core (ownership §6.3, §8.2 step 3): the
//! clock it is measured on, shared with Store, one timer per tree with
//! unfinished work, its sweep of the tree's queued turns at the deadline,
//! and the running turn's clamp. Store's transactions make every deadline
//! decision on that clock; Core only acts on their outcome.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use via_store::{
    DeadlineClock, RootId, SessionTree, StoreClient, StoreError, SubmissionGate, TerminalRecord,
    TreeExpiry,
};

use super::journal::{self, Head};
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{Backoff, Claim, QueuedOutcome, Slot};
use super::resolve::{Queueing, SubmitFailed, stop_cause};
use super::terminal::terminal_envelope;
use super::{Engine, Terminal, failure, lock, tree};
use crate::api::{Event, EventBody, FailureClass, Timestamps, Usage, rfc3339};
use crate::{Deadline, SessionId, TurnNumber, TurnState};

/// The failure message of a queued turn its tree's deadline ended.
const EXPIRED: &str = "the tree's deadline passed before the turn was submitted";

/// The failure message of a running turn its tree's deadline ended.
const CLAMPED: &str = "the tree's deadline passed while the turn ran";

/// The tree clock and the live deadline timers (ownership §6.3).
pub(super) struct Trees {
    /// Wall time, Unix ms, and the monotonic instant of the same moment, at
    /// the Engine's open: tree deadlines are absolute wall times, measured
    /// from here on the monotonic clock, as a turn's own deadlines are
    /// measured from its submission (design §2 [r1.11]).
    epoch: (i64, tokio::time::Instant),
    /// The same clock as Store reads it inside its transactions: the one
    /// source of every deadline decision.
    clock: DeadlineClock,
    /// One timer per tree with a deadline and unfinished work, and whether
    /// a receipt registered work since its last settled read began.
    timers: StdMutex<HashMap<RootId, bool>>,
    /// Timers that panicked: failed tasks, for final shutdown's report.
    failed: AtomicUsize,
}

impl Trees {
    pub(super) fn new() -> Self {
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_millis()).ok())
            .unwrap_or(0);
        let instant = tokio::time::Instant::now();
        // Read under the runtime, so Store's thread sees its clock: a
        // paused test clock is Store's too.
        let handle = tokio::runtime::Handle::try_current().ok();
        let clock = DeadlineClock::new(move || {
            let _entered = handle.as_ref().map(tokio::runtime::Handle::enter);
            let elapsed = i64::try_from(instant.elapsed().as_millis()).unwrap_or(i64::MAX);
            wall.saturating_add(elapsed)
        });
        Self {
            epoch: (wall, instant),
            clock,
            timers: StdMutex::new(HashMap::new()),
            failed: AtomicUsize::new(0),
        }
    }

    /// Timers that panicked since the Engine opened.
    pub(super) fn failed(&self) -> usize {
        self.failed.load(Ordering::Acquire)
    }

    /// The tree clock, for Store.
    pub(super) fn clock(&self) -> DeadlineClock {
        self.clock.clone()
    }

    /// Now on the tree clock, Unix ms.
    pub(super) fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// The monotonic instant of the wall time `at_ms`; one already past is
    /// the epoch's.
    pub(super) fn instant(&self, at_ms: i64) -> tokio::time::Instant {
        let ahead = u64::try_from(at_ms.saturating_sub(self.epoch.0)).unwrap_or(0);
        let far = Duration::from_hours(24 * 365 * 30);
        self.epoch
            .1
            .checked_add(Duration::from_millis(ahead))
            .unwrap_or_else(|| self.epoch.1 + far)
    }

    /// A running turn's Core deadline (ownership §6.3): its own wall
    /// deadline, or its tree's (`tree`, Unix ms) when that is earlier, with
    /// the chosen deadline's wall time and whether it is the tree's.
    pub(super) fn clamp(
        &self,
        (wall, wall_at): (Deadline, String),
        tree: Option<i64>,
    ) -> (Deadline, String, bool) {
        match tree {
            Some(tree) if self.instant(tree) < wall.instant() => {
                (Deadline::at(self.instant(tree)), deadline_at(tree), true)
            }
            _ => (wall, wall_at, false),
        }
    }

    /// Live timers (ownership §6.3: bounded by the trees with unfinished
    /// work).
    #[cfg(test)]
    pub(super) fn live(&self) -> usize {
        lock(&self.timers).len()
    }
}

/// The restart handoff's trees (ownership §8.2 steps 3 and 5): each
/// session's tree, read once, and the trees given work, whose timers are
/// armed once the handoff is done.
#[derive(Default)]
pub(super) struct StartTrees {
    trees: HashMap<SessionId, Option<(RootId, Option<i64>)>>,
    armed: Vec<(RootId, Option<i64>)>,
}

impl StartTrees {
    /// Expires `turn` of `session` when its tree's deadline has passed:
    /// whether it did. The caller has found no stop for it. Before
    /// admission nothing else writes, so this read decides.
    pub(super) async fn expire(
        &mut self,
        engine: &Engine,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Result<bool, String> {
        let tree = if let Some(tree) = self.trees.get(session) {
            tree.clone()
        } else {
            let tree = engine
                .tree_of(session)
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            self.trees.insert(session.clone(), tree.clone());
            tree
        };
        let now = engine.trees.now_ms();
        if tree
            .and_then(|(_, deadline)| deadline)
            .is_none_or(|deadline| now < deadline)
        {
            return Ok(false);
        }
        engine.expire_at_start(session, turn).await?;
        Ok(true)
    }

    /// `session`'s turn was handed to dispatch.
    pub(super) fn enqueued(&mut self, session: &SessionId) {
        if let Some(Some((root, deadline))) = self.trees.get(session) {
            self.armed.push((root.clone(), *deadline));
        }
    }

    /// Arms the timers of the trees given work.
    pub(super) fn arm(self, engine: &Engine) {
        for (root, deadline) in self.armed {
            engine.arm_tree(&root, deadline);
        }
    }
}

/// The C1 time of a tree deadline.
pub(super) fn deadline_at(ms: i64) -> String {
    rfc3339(SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
}

/// How one expiry attempt ended.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum Expiry {
    /// Committed, or a stop intent holds the turn: its owner settles it.
    Done,
    /// A read failed and nothing was written: the turn is `Waiting` again,
    /// for a later attempt.
    Unread,
    /// The daemon latched.
    Latched,
}

impl Engine {
    /// A receipt (or the restart handoff) gave the tree of `root` a queued
    /// turn: the tree's timer is armed when the tree has a deadline and
    /// none is live (ownership §6.3). A live one is marked touched, so its
    /// settled read cannot disarm it over this work. The resolution watch
    /// is subscribed before the timer is spawned, so no resolution is
    /// missed. The caller has committed the turn.
    pub(super) fn arm_tree(&self, root: &RootId, deadline: Option<i64>) {
        let Some(deadline) = deadline else {
            return;
        };
        let resolved = {
            let mut timers = lock(&self.trees.timers);
            if let Some(touched) = timers.get_mut(root) {
                *touched = true;
                return;
            }
            timers.insert(root.clone(), false);
            self.unresolved.subscribe_resolved()
        };
        let armed = Armed {
            engine: Weak::clone(&self.me),
            root: root.clone(),
            registered: true,
            claim: None,
        };
        self.tracker.spawn(tree_timer(
            armed,
            self.trees.instant(deadline),
            (self.cancel.clone(), resolved),
        ));
    }

    /// Whether the tree of `root` has no queued or running turn; a read
    /// that fails is an error, not unfinished work: the timer retries it.
    async fn tree_settled(&self, root: &RootId) -> Result<bool, StoreError> {
        #[cfg(test)]
        if self
            .faults
            .settled_unread
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                left.checked_sub(1)
            })
            .is_ok()
        {
            return Err(StoreError::WriterLost);
        }
        let status = self.store.public().root_status(root).await?;
        Ok(status.is_none_or(|status| status.queued_turns == 0 && status.running_turns == 0))
    }

    /// The timer's sweep of the tree of `root` at its deadline (ownership
    /// §6.3): Store names the tree's queued, never-submitted turns that no
    /// stop holds, and each is taken from `Waiting` and committed
    /// `failed(deadline_tree)`, whatever permit its dispatcher waits for.
    /// A turn not yet published, claimed or held by another owner, and a
    /// failed read, are retried after a backoff; the sweep repeats until
    /// Store names none. Store refuses receipts after the deadline, so the
    /// tree gains no new queued turn meanwhile. Under force or the latch
    /// nothing is written: their paths settle the queue. Final shutdown
    /// (its fence, or `cancel`) is honoured only between operations: an
    /// expiry the sweep owns, its Store write included, finishes and its
    /// outcome is observed, so the session head stays true for the force
    /// path. The turn the sweep holds is in `held`, for [`Armed`].
    async fn sweep(
        &self,
        root: &RootId,
        cancel: &via_adapters::CancellationToken,
        held: &mut Option<Held>,
    ) {
        let sweeping = || self.grant() && !self.final_shutdown() && !cancel.is_cancelled();
        let mut backoff = Backoff::new();
        while sweeping() {
            let mut busy = false;
            match self.store.tree_expirable(root).await {
                Ok(rows) if rows.is_empty() => return,
                Ok(rows) => {
                    for (session, turn) in rows {
                        if !sweeping() {
                            return;
                        }
                        let taken = self
                            .slot(&session)
                            .filter(|_| !lock(&self.closing).contains(&session))
                            .filter(|slot| slot.take_expiring(turn, Claim::Waiting));
                        let Some(slot) = taken else {
                            busy = true;
                            continue;
                        };
                        *held = Some((Arc::clone(&slot), session.clone(), turn));
                        #[cfg(test)]
                        if self
                            .faults
                            .expiry_panics
                            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                                left.checked_sub(1)
                            })
                            .is_ok()
                        {
                            panic!("an injected tree timer failure after its claim");
                        }
                        let expiry = self.expire_owned(&slot, &session, turn).await;
                        *held = None;
                        match expiry {
                            Expiry::Done => {}
                            Expiry::Unread => busy = true,
                            Expiry::Latched => return,
                        }
                    }
                }
                Err(_) => busy = true,
            }
            if busy {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(backoff.next()) => {}
                }
            } else {
                backoff.reset();
            }
        }
    }

    /// Commits `turn`, taken `Cancelling{expiry}`, `failed(deadline_tree)`
    /// (design §7.2 row 9's policy): a failed read writes nothing and rolls
    /// the claim back for a later attempt; a commit that did not happen is
    /// retried once, holding the head, with the same record
    /// ([`commit_expiry`]), and a failed retry escalates; an uncertain one
    /// latches. A stop intent Store found wins (ownership §6.3): the turn
    /// is handed to its dispatcher with the stop's cause, as a submission
    /// the gate refused is, which cancels it without waiting for a
    /// harness-process slot.
    pub(super) async fn expire_owned(
        &self,
        slot: &Slot,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Expiry {
        let Some(queueing) = self.cancel_reads(slot, session, turn).await else {
            slot.cancel_failed(turn, QueuedOutcome::ReadFailed);
            return Expiry::Unread;
        };
        let scope = FailureScope::Turn(session, turn);
        let (committed, retried) =
            commit_expiry(&self.store, &slot.head, (session, turn), &queueing, true).await;
        let error = match committed {
            Ok(None) => {
                self.expired(slot, session, turn);
                None
            }
            Ok(Some(stop)) => {
                match stop_cause(stop) {
                    Some(cause) => slot.gated(turn, cause),
                    // Store names a stop, never the deadline.
                    None => slot.cancel_failed(turn, QueuedOutcome::NotCommitted),
                }
                None
            }
            Err(error) => Some(error),
        };
        let Some(error) = error else {
            if retried {
                // The retry settled it: the first attempt's failure is
                // scoped to the turn.
                self.store_failure(FailureSite::QueuedCancel, WriteOutcome::NotCommitted, scope)
                    .finish()
                    .await;
            }
            return Expiry::Done;
        };
        let outcome = error.outcome();
        let site = if retried {
            FailureSite::Resolution
        } else {
            FailureSite::QueuedCancel
        };
        let latching = self.store_failure(site, outcome, scope);
        let latched = latching.latches();
        if latched {
            self.unresolved.fail(session, turn, TurnState::Queued);
        }
        slot.cancel_failed(
            turn,
            if outcome == WriteOutcome::NotCommitted {
                QueuedOutcome::NotCommitted
            } else {
                QueuedOutcome::Uncertain
            },
        );
        latching.finish().await;
        if latched {
            Expiry::Latched
        } else {
            Expiry::Done
        }
    }

    /// An expired turn left the queue durably terminal.
    fn expired(&self, slot: &Slot, session: &SessionId, turn: TurnNumber) {
        slot.pop(turn);
        self.unresolved.resolve(session, turn);
        self.queued.fetch_sub(1, Ordering::AcqRel);
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    /// The restart handoff's expiry of a queued turn whose tree's deadline
    /// has passed (ownership §8.2 step 3), before admission: committed
    /// `failed(deadline_tree)` with its notice, never handed to dispatch.
    /// Any failure, a stop intent included, fails startup: the handoff
    /// gives a closing session's turns to its close first.
    pub(super) async fn expire_at_start(
        &self,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Result<(), String> {
        let queueing = match self.store.queued_turn(session, turn).await {
            Ok(Some(queued)) => Queueing::from(&queued),
            _ => self
                .queueing(session, turn)
                .await
                .map_err(|_| format!("store_error: {}", crate::ApiError::STORE.kind))?,
        };
        let slot = self.slot_for(session);
        match commit_expiry(&self.store, &slot.head, (session, turn), &queueing, false)
            .await
            .0
        {
            Ok(None) => Ok(()),
            Ok(Some(stop)) => Err(format!(
                "store_error: queued turn {session}/{} could not expire: a stop holds it ({stop:?})",
                turn.get()
            )),
            Err(error) => Err(format!(
                "store_error: queued turn {session}/{} could not expire: {error}",
                turn.get()
            )),
        }
    }

    /// A session's tree root and deadline, for the restart handoff; `None`
    /// outside every tree.
    pub(super) async fn tree_of(
        &self,
        session: &SessionId,
    ) -> Result<Option<(RootId, Option<i64>)>, StoreError> {
        let Some(SessionTree::Member(edge)) = self.store.session_tree(session).await? else {
            return Ok(None);
        };
        let deadline = self
            .store
            .root(&edge.root)
            .await?
            .and_then(|root| root.deadline_ms);
        Ok(Some((edge.root, deadline)))
    }
}

/// A turn its tree's deadline clamped ends as a Core deadline does, with
/// class `deadline_tree` in place of `deadline_wall` (ownership §6.3).
pub(super) fn clamped(mut terminal: Terminal, clamped: bool) -> Terminal {
    if let Some(failure) = terminal
        .failure
        .as_mut()
        .filter(|failure| clamped && failure.class == FailureClass::DeadlineWall)
    {
        failure.class = FailureClass::DeadlineTree;
        CLAMPED.clone_into(&mut failure.message);
    }
    terminal
}

/// The turn a timer's sweep has taken `Cancelling{expiry}`, with its slot.
type Held = (Arc<Slot>, SessionId, TurnNumber);

/// A live timer's registration in `timers` (ownership §6.3), held by its
/// task as a dispatcher holds its `Dispatching` claim: whichever way the
/// task ends, by its return, a drop or a panic, a registration still its
/// own leaves `timers`, so no stale entry absorbs later receipts. A panic
/// is an internal fault, never retried (runtime §2): it is counted as a
/// failed task for final shutdown's report, and it latches, as an
/// uncertain resolution write does (design §7.2): a dead timer's expiry
/// may or may not have committed, and its session head is no longer known.
/// Phase one runs here, as Store's read-corruption observer's does, so
/// admission and dispatch stop at once; final shutdown's entry finishes
/// it. Then a turn the timer held goes back to `Waiting`, its joined
/// callers answered `store_error`, so nothing is left owned by the dead
/// timer: the latch's force path settles it with the rest of the queue,
/// and restart recovery reads what Store has.
struct Armed {
    engine: Weak<Engine>,
    root: RootId,
    /// The entry in `timers` is still this timer's.
    registered: bool,
    /// The turn the sweep holds, if any.
    claim: Option<Held>,
}

impl Drop for Armed {
    fn drop(&mut self) {
        let Some(engine) = self.engine.upgrade() else {
            return;
        };
        if self.registered {
            lock(&engine.trees.timers).remove(&self.root);
        }
        if std::thread::panicking() {
            engine.trees.failed.fetch_add(1, Ordering::AcqRel);
            let claim = self.claim.take();
            let scope = claim
                .as_ref()
                .map_or(FailureScope::Daemon, |(_, session, turn)| {
                    FailureScope::Turn(session, *turn)
                });
            engine
                .signal
                .report(FailureSite::Resolution, WriteOutcome::Uncertain, scope);
            if let Some((slot, _, turn)) = claim {
                slot.cancel_failed(turn, QueuedOutcome::ReadFailed);
            }
        }
    }
}

/// The timer of the tree of `armed.root` (ownership §6.3). It holds no
/// sessions: at `at`, the tree's deadline, it sweeps the tree's queued
/// turns from Store. Before that, after its start and each resolution, it
/// reads whether the tree is settled, and is disarmed when it is and no
/// receipt touched it since the read began; a receipt after the disarm
/// arms a new one. A failed read is retried after a capped backoff, not
/// left for the next resolution. It ends at final shutdown, which a sweep
/// honours between its operations. Its registration is [`Armed`]'s.
async fn tree_timer(
    mut armed: Armed,
    at: tokio::time::Instant,
    (cancel, mut resolved): (
        via_adapters::CancellationToken,
        tokio::sync::watch::Receiver<u64>,
    ),
) {
    let root = armed.root.clone();
    let mut backoff = Backoff::new();
    loop {
        let unread = {
            let Some(engine) = armed.engine.upgrade() else {
                return;
            };
            if let Some(touched) = lock(&engine.trees.timers).get_mut(&root) {
                *touched = false;
            }
            #[cfg(test)]
            if engine
                .faults
                .timer_panics
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |left| {
                    left.checked_sub(1)
                })
                .is_ok()
            {
                panic!("an injected tree timer failure");
            }
            match engine.tree_settled(&root).await {
                Ok(settled) => {
                    #[cfg(test)]
                    if settled {
                        engine.hold(&engine.faults.hold_settled).await;
                    }
                    let mut timers = lock(&engine.trees.timers);
                    if settled && timers.get(&root) == Some(&false) {
                        timers.remove(&root);
                        armed.registered = false;
                        return;
                    }
                    backoff.reset();
                    None
                }
                Err(_) => Some(backoff.next()),
            }
        };
        let reread = async {
            match unread {
                Some(delay) => tokio::time::sleep(delay).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(at) => {
                if let Some(engine) = armed.engine.upgrade() {
                    engine.sweep(&root, &cancel, &mut armed.claim).await;
                }
                break;
            }
            changed = resolved.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = reread => {}
        }
    }
}

/// Commits `turn` of `session` `failed(deadline_tree)`, `cancel: null`,
/// with its notice and no submission (ownership §6.3), holding the session
/// head: it advances by one on a commit and is re-read after an uncertain
/// one. With `retry`, a first attempt known not committed is retried once
/// with the same record and sequence, the head held across both attempts
/// so no other writer takes the sequence in between (design §7.2 row 9, as
/// [`journal::commit_terminal_with`]); test builds can pause before the
/// retry at `core.retry.before`. Returns the outcome and whether it
/// retried.
async fn commit_expiry(
    store: &StoreClient,
    head: &Head,
    (session, turn): (&SessionId, TurnNumber),
    queueing: &Queueing,
    retry: bool,
) -> (Result<Option<SubmissionGate>, SubmitFailed>, bool) {
    let head = match head.lock(store, session).await {
        Ok(head) => head,
        Err(error) => return (Err(SubmitFailed::Head(error)), false),
    };
    let ended_seq = head.next();
    let at = rfc3339(SystemTime::now());
    let terminal = Terminal {
        state: "failed",
        failure: Some(failure(
            FailureClass::DeadlineTree,
            EXPIRED.to_owned(),
            None,
        )),
        stop_reason: "deadline",
        vendor_stop_reason: None,
        final_text: Some(String::new()),
        final_text_file: None,
        exit: None,
        warnings: Vec::new(),
        cancel: None,
        quiescent: false,
    };
    let event = Event {
        seq: ended_seq,
        session_id: session,
        turn: Some(turn.get()),
        late: false,
        at: &at,
        body: EventBody::TurnEnded {
            state: terminal.state,
            failure: terminal.failure.clone(),
            stop_reason: terminal.stop_reason,
            cancel: None,
        },
    }
    .to_value();
    let Ok(event) = event else {
        return (Err(SubmitFailed::Encode), false);
    };
    let timestamps = Timestamps {
        queued_at: queueing.queued_at.clone(),
        submitted_at: None,
        accepted_at: None,
        ended_at: at,
    };
    let envelope = terminal_envelope(
        session,
        turn,
        terminal,
        None,
        // Never submitted: no evidence folder (design §7.1).
        (queueing.cwd.clone(), None),
        timestamps,
        None,
        (queueing.queued_seq, ended_seq),
        Usage::UNAVAILABLE,
        (None, None, &queueing.plan),
    );
    let Ok(envelope) = serde_json::to_value(&envelope) else {
        return (Err(SubmitFailed::Encode), false);
    };
    let notice = tree::notice(&queueing.plan.frozen, &envelope);
    let record = TerminalRecord {
        session_id: session.clone(),
        turn,
        envelope,
        event,
        steps: Vec::new(),
        link_released: false,
        notice,
    };
    let again = retry.then(|| journal::duplicate(&record));
    let mut committed = store.commit_tree_expiry(record).await;
    let mut retried = false;
    if let (Err(error), Some(record)) = (&committed, again)
        && !journal::may_have_committed(error)
        && !matches!(error, StoreError::Corrupt(_))
    {
        // The first attempt rolled back; the retry holds the same head.
        #[cfg(feature = "test-failpoints")]
        let _ = via_store::failpoint::hit_async("core.retry.before").await;
        retried = true;
        committed = store.commit_tree_expiry(record).await;
    }
    match committed {
        Ok(TreeExpiry::Committed) => {
            head.committed(1);
            (Ok(None), retried)
        }
        Ok(TreeExpiry::Stopped(stop)) => (Ok(Some(stop)), retried),
        Err(error) => {
            if WriteOutcome::of(&error).head_unknown() {
                head.lost();
            }
            (Err(SubmitFailed::Commit(error)), retried)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Trees, clamped, deadline_at};
    use crate::Deadline;
    use crate::api::FailureClass;

    /// Ownership §6.3: a running turn runs under the earlier of its own wall
    /// deadline and its tree's, the wall one on a tie or with no tree
    /// deadline.
    #[tokio::test(start_paused = true)]
    async fn the_running_clamp_takes_the_earlier_deadline() {
        let trees = Trees::new();
        let now = trees.now_ms();
        let wall = || {
            (
                Deadline::at(tokio::time::Instant::now() + Duration::from_secs(60)),
                "wall".to_owned(),
            )
        };
        let (deadline, at, tree) = trees.clamp(wall(), Some(now + 10_000));
        assert!(tree);
        assert_eq!(at, deadline_at(now + 10_000));
        assert_eq!(
            deadline.instant(),
            tokio::time::Instant::now() + Duration::from_secs(10)
        );
        let (deadline, at, tree) = trees.clamp(wall(), Some(now + 120_000));
        assert_eq!((at.as_str(), tree), ("wall", false));
        assert_eq!(
            deadline.instant(),
            tokio::time::Instant::now() + Duration::from_secs(60)
        );
        let (_, at, tree) = trees.clamp(wall(), Some(now + 60_000));
        assert_eq!((at.as_str(), tree), ("wall", false), "a tie is the wall's");
        let (_, at, tree) = trees.clamp(wall(), None);
        assert_eq!((at.as_str(), tree), ("wall", false));
        // The clock Store reads is the same, paused, clock.
        tokio::time::advance(Duration::from_secs(5)).await;
        assert_eq!(trees.clock().now_ms(), now + 5_000);
        let clock = trees.clock();
        let off_runtime = std::thread::spawn(move || clock.now_ms()).join();
        assert_eq!(off_runtime.ok(), Some(now + 5_000));
    }

    /// Ownership §6.3: only a wall failure under the tree's deadline becomes
    /// `deadline_tree`.
    #[test]
    fn only_a_clamped_wall_failure_is_the_trees() {
        let terminal = super::super::Terminal {
            state: "failed",
            failure: Some(super::failure(FailureClass::DeadlineWall, "w".into(), None)),
            stop_reason: "deadline",
            vendor_stop_reason: None,
            final_text: None,
            final_text_file: None,
            exit: None,
            warnings: Vec::new(),
            cancel: None,
            quiescent: false,
        };
        let terminal = clamped(terminal, false);
        assert_eq!(
            terminal.failure.as_ref().map(|failure| failure.class),
            Some(FailureClass::DeadlineWall)
        );
        let terminal = clamped(terminal, true);
        assert_eq!(
            terminal.failure.as_ref().map(|failure| failure.class),
            Some(FailureClass::DeadlineTree)
        );
        let mut idle = terminal;
        idle.failure = Some(super::failure(FailureClass::DeadlineIdle, "i".into(), None));
        let idle = clamped(idle, true);
        assert_eq!(
            idle.failure.map(|failure| failure.class),
            Some(FailureClass::DeadlineIdle)
        );
    }
}
