//! A tree's aggregate deadline in Core (ownership §6.3, §8.2 step 3): the
//! clock it is measured on, one timer per tree with unfinished work, the
//! expiry of queued turns at the deadline, the submission gate's refusal
//! and the running turn's clamp.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Mutex as StdMutex, Weak};
use std::time::{Duration, SystemTime};

use tokio::sync::OwnedSemaphorePermit;
use via_store::{
    EXPIRY_STOPPED, RootId, SessionTree, StoreClient, StoreError, SubmissionGate, TerminalRecord,
};

use super::drive::Step;
use super::journal::Head;
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{QueuedOutcome, Slot};
use super::resolve::{Queueing, SubmitFailed};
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
    /// One timer per tree with a deadline and unfinished work.
    timers: StdMutex<HashMap<RootId, Timer>>,
}

/// A live timer: the sessions whose queued turns it expires, and whether a
/// receipt registered work since its last settled read began.
struct Timer {
    sessions: HashSet<SessionId>,
    touched: bool,
}

impl Trees {
    pub(super) fn new() -> Self {
        let wall = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()
            .and_then(|since| i64::try_from(since.as_millis()).ok())
            .unwrap_or(0);
        Self {
            epoch: (wall, tokio::time::Instant::now()),
            timers: StdMutex::new(HashMap::new()),
        }
    }

    /// Now on the tree clock, Unix ms.
    pub(super) fn now_ms(&self) -> i64 {
        let elapsed = self.epoch.1.elapsed().as_millis();
        self.epoch
            .0
            .saturating_add(i64::try_from(elapsed).unwrap_or(i64::MAX))
    }

    /// The monotonic instant of the wall time `at_ms`; one already past is
    /// the epoch's.
    fn instant(&self, at_ms: i64) -> tokio::time::Instant {
        let ahead = u64::try_from(at_ms.saturating_sub(self.epoch.0)).unwrap_or(0);
        let far = Duration::from_hours(24 * 365 * 30);
        self.epoch
            .1
            .checked_add(Duration::from_millis(ahead))
            .unwrap_or_else(|| self.epoch.1 + far)
    }

    /// Whether `deadline` (Unix ms) has passed on the tree clock.
    pub(super) fn passed(&self, deadline: Option<i64>) -> bool {
        deadline.is_some_and(|deadline| self.now_ms() >= deadline)
    }

    /// Live timers (ownership §6.3: bounded by the trees with unfinished
    /// work).
    #[cfg(test)]
    pub(super) fn live(&self) -> usize {
        lock(&self.timers).len()
    }
}

/// The restart handoff's trees (ownership §8.2 steps 3 and 5): each
/// session's tree, read once, and the turns handed to dispatch whose trees
/// get timers once the handoff is done.
#[derive(Default)]
pub(super) struct StartTrees {
    trees: HashMap<SessionId, Option<(RootId, Option<i64>)>>,
    armed: Vec<(RootId, Option<i64>, SessionId)>,
}

impl StartTrees {
    /// Expires `turn` of `session` when its tree's deadline has passed:
    /// whether it did. The caller has found no stop for it.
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
        if !engine.trees.passed(tree.and_then(|(_, deadline)| deadline)) {
            return Ok(false);
        }
        engine.expire_at_start(session, turn).await?;
        Ok(true)
    }

    /// `session`'s turn was handed to dispatch.
    pub(super) fn enqueued(&mut self, session: &SessionId) {
        if let Some(Some((root, deadline))) = self.trees.get(session) {
            self.armed.push((root.clone(), *deadline, session.clone()));
        }
    }

    /// Arms the timers of the trees given work.
    pub(super) fn arm(self, engine: &Engine) {
        for (root, deadline, session) in self.armed {
            engine.arm_tree(&root, deadline, &session);
        }
    }
}

/// The C1 time of a tree deadline.
pub(super) fn deadline_at(ms: i64) -> String {
    rfc3339(SystemTime::UNIX_EPOCH + Duration::from_millis(u64::try_from(ms).unwrap_or(0)))
}

impl Engine {
    /// A receipt (or the restart handoff) gave `session`, in the tree of
    /// `root`, a queued turn: the tree's timer is armed when the tree has a
    /// deadline and none is live (ownership §6.3). A live one adds the
    /// session and is marked touched, so its settled read cannot disarm it
    /// over this work. The caller has committed the turn.
    pub(super) fn arm_tree(&self, root: &RootId, deadline: Option<i64>, session: &SessionId) {
        let Some(deadline) = deadline else {
            return;
        };
        {
            let mut timers = lock(&self.trees.timers);
            if let Some(timer) = timers.get_mut(root) {
                timer.sessions.insert(session.clone());
                timer.touched = true;
                return;
            }
            timers.insert(
                root.clone(),
                Timer {
                    sessions: HashSet::from([session.clone()]),
                    touched: false,
                },
            );
        }
        let at = self.trees.instant(deadline);
        self.tracker.spawn(tree_timer(
            Weak::clone(&self.me),
            root.clone(),
            at,
            self.cancel.clone(),
        ));
    }

    /// Whether the tree of `root` has no queued or running turn: a read
    /// that fails says it has.
    async fn tree_settled(&self, root: &RootId) -> bool {
        match self.store.public().root_status(root).await {
            Ok(Some(status)) => status.queued_turns == 0 && status.running_turns == 0,
            Ok(None) => true,
            Err(_) => false,
        }
    }

    /// The timer of `root` expires the queued turns of its sessions
    /// (ownership §6.3): each `Waiting` one is taken and committed
    /// `failed(deadline_tree)`, whatever permit its dispatcher waits for.
    /// A session with a close order, or durably `closing`, is left to its
    /// close: the stop wins. Under force or the latch nothing is written:
    /// their paths settle the queue.
    async fn expire_tree(&self, sessions: Vec<SessionId>) {
        for session in sessions {
            if !self.grant() {
                return;
            }
            let Some(slot) = self.slot(&session) else {
                continue;
            };
            if lock(&self.closing).contains(&session) {
                continue;
            }
            for turn in slot.take_expiring() {
                self.expire_owned(&slot, &session, turn).await;
            }
        }
    }

    /// Commits `turn`, taken `Cancelling{expiry}`, `failed(deadline_tree)`.
    /// A failed read or commit, or a stop intent the Store found, rolls the
    /// claim back to `Waiting`: a stop's owner then settles the turn, or its
    /// dispatcher meets the submission gate. An uncertain commit latches.
    async fn expire_owned(&self, slot: &Slot, session: &SessionId, turn: TurnNumber) {
        let Some(queueing) = self.cancel_reads(slot, session, turn).await else {
            slot.cancel_failed(turn, QueuedOutcome::ReadFailed);
            return;
        };
        match commit_expiry(&self.store, &slot.head, (session, turn), queueing).await {
            Ok(()) => self.expired(slot, session, turn),
            Err(error) if error.stopped() => slot.cancel_failed(turn, QueuedOutcome::NotCommitted),
            Err(error) => {
                let outcome = error.outcome();
                slot.cancel_failed(
                    turn,
                    if outcome == WriteOutcome::NotCommitted {
                        QueuedOutcome::NotCommitted
                    } else {
                        QueuedOutcome::Uncertain
                    },
                );
                self.expiry_failed(session, turn, outcome).await;
            }
        }
    }

    /// The dispatcher's claimed head `turn` met the submission gate
    /// (ownership §3.8, §6.3): nothing was submitted, so it is resolved here
    /// once, `failed(deadline_tree)`, after `connection` was released. A
    /// stop intent the Store found, or a failed write, rolls the claim back;
    /// an uncertain write latches.
    pub(super) async fn gated(
        &self,
        slot: &Slot,
        (session, turn): (&SessionId, TurnNumber),
        (gate, queueing): (SubmissionGate, Queueing),
        connection: Option<OwnedSemaphorePermit>,
    ) -> Step {
        drop(connection);
        match gate {
            SubmissionGate::TreeDeadline => {}
        }
        match commit_expiry(&self.store, &slot.head, (session, turn), queueing).await {
            Ok(()) => self.expired(slot, session, turn),
            Err(error) => {
                slot.rollback(turn);
                if !error.stopped() {
                    self.expiry_failed(session, turn, error.outcome()).await;
                }
            }
        }
        Step::Next
    }

    /// An expired turn left the queue durably terminal.
    fn expired(&self, slot: &Slot, session: &SessionId, turn: TurnNumber) {
        slot.pop(turn);
        self.unresolved.resolve(session, turn);
        self.queued.fetch_sub(1, Ordering::AcqRel);
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    /// An expiry write that failed (design §7.2): scoped to the turn when
    /// not committed, which stays queued for a later attempt; otherwise it
    /// latches, and the turn is unresolved.
    async fn expiry_failed(&self, session: &SessionId, turn: TurnNumber, outcome: WriteOutcome) {
        let latching = self.store_failure(
            FailureSite::QueuedCancel,
            outcome,
            FailureScope::Turn(session, turn),
        );
        if latching.latches() {
            self.unresolved.fail(session, turn, TurnState::Queued);
        }
        latching.finish().await;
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
        commit_expiry(&self.store, &slot.head, (session, turn), queueing)
            .await
            .map_err(|error| {
                format!(
                    "store_error: queued turn {session}/{} could not expire: {error}",
                    turn.get()
                )
            })
    }

    /// A receipt's deadline check (ownership §6.3), on the tree clock,
    /// which the timers keep; Store checks it again at the receipt's time.
    /// The tree's root when it has a deadline, for its timer.
    pub(super) async fn receipt_tree(
        &self,
        session: &SessionId,
        deadline: Option<i64>,
    ) -> Result<Option<RootId>, crate::ApiError> {
        if self.trees.passed(deadline) {
            return Err(tree::deadline_passed(deadline));
        }
        match deadline {
            Some(_) => self.tree_root(session).await,
            None => Ok(None),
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

    /// A running turn's Core deadline (ownership §6.3): its own wall
    /// deadline, or its tree's (`frozen` names it) when that is earlier,
    /// with the chosen deadline's wall time and whether it is the tree's.
    pub(super) fn tree_clamp(
        &self,
        (wall, wall_at): (Deadline, String),
        frozen: &crate::intake::Frozen,
    ) -> (Deadline, String, bool) {
        match frozen.tree_deadline_ms {
            Some(tree) if self.trees.instant(tree) < wall.instant() => (
                Deadline::at(self.trees.instant(tree)),
                deadline_at(tree),
                true,
            ),
            _ => (wall, wall_at, false),
        }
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

/// The timer of the tree of `root` (ownership §6.3): at `at`, the tree's
/// deadline, it expires the queued turns of its sessions; before that it
/// is disarmed once a read after a turn's resolution finds the tree
/// settled and no receipt touched it meanwhile. It ends at final shutdown.
async fn tree_timer(
    engine: Weak<Engine>,
    root: RootId,
    at: tokio::time::Instant,
    cancel: via_adapters::CancellationToken,
) {
    let Some(mut resolved) = engine
        .upgrade()
        .map(|engine| engine.unresolved.subscribe_resolved())
    else {
        return;
    };
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            () = tokio::time::sleep_until(at) => {
                if let Some(engine) = engine.upgrade() {
                    let sessions = lock(&engine.trees.timers)
                        .get(&root)
                        .map(|timer| timer.sessions.iter().cloned().collect())
                        .unwrap_or_default();
                    engine.expire_tree(sessions).await;
                }
                break;
            }
            changed = resolved.changed() => {
                let Some(engine) = engine.upgrade().filter(|_| changed.is_ok()) else {
                    break;
                };
                if let Some(timer) = lock(&engine.trees.timers).get_mut(&root) {
                    timer.touched = false;
                }
                if engine.tree_settled(&root).await {
                    let mut timers = lock(&engine.trees.timers);
                    if timers.get(&root).is_some_and(|timer| !timer.touched) {
                        timers.remove(&root);
                        return;
                    }
                }
            }
        }
    }
    if let Some(engine) = engine.upgrade() {
        lock(&engine.trees.timers).remove(&root);
    }
}

/// Commits `turn` of `session` `failed(deadline_tree)`, `cancel: null`,
/// with its notice and no submission (ownership §6.3), holding the session
/// head: it advances by one on a commit and is re-read after an uncertain
/// one.
async fn commit_expiry(
    store: &StoreClient,
    head: &Head,
    (session, turn): (&SessionId, TurnNumber),
    queueing: Queueing,
) -> Result<(), SubmitFailed> {
    let head = head
        .lock(store, session)
        .await
        .map_err(SubmitFailed::Head)?;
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
    .to_value()
    .map_err(|_| SubmitFailed::Encode)?;
    let timestamps = Timestamps {
        queued_at: queueing.queued_at,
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
        (queueing.cwd, None),
        timestamps,
        None,
        (queueing.queued_seq, ended_seq),
        Usage::UNAVAILABLE,
        (None, None, &queueing.plan),
    );
    let envelope = serde_json::to_value(&envelope).map_err(|_| SubmitFailed::Encode)?;
    let notice = tree::notice(&queueing.plan.frozen, &envelope);
    let committed = store
        .commit_tree_expiry(TerminalRecord {
            session_id: session.clone(),
            turn,
            envelope,
            event,
            steps: Vec::new(),
            link_released: false,
            notice,
        })
        .await;
    match committed {
        Ok(()) => {
            head.committed(1);
            Ok(())
        }
        Err(error) => {
            if WriteOutcome::of(&error).head_unknown() {
                head.lost();
            }
            Err(SubmitFailed::Commit(error))
        }
    }
}

impl SubmitFailed {
    /// A durable stop intent holds the turn: nothing was written and it is
    /// not a Store failure (ownership §6.3).
    fn stopped(&self) -> bool {
        matches!(self, Self::Commit(StoreError::Refused(reason)) if *reason == EXPIRY_STOPPED)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{Trees, clamped};
    use crate::Deadline;
    use crate::api::FailureClass;

    /// Ownership §6.3: a running turn runs under the earlier of its own wall
    /// deadline and its tree's; only a wall failure under the tree's
    /// deadline becomes `deadline_tree`.
    #[test]
    fn the_running_clamp_takes_the_earlier_deadline() {
        let trees = Trees::new();
        let now = trees.now_ms();
        let wall = Deadline::at(tokio::time::Instant::now() + Duration::from_secs(60));
        assert!(trees.instant(now + 10_000) < wall.instant());
        assert!(trees.instant(now + 120_000) > wall.instant());
        assert!(!trees.passed(Some(now + 10_000)));
        assert!(trees.passed(Some(now)));
        assert!(!trees.passed(None));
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
