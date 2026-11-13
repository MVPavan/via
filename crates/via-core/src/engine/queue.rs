//! Per-session dispatch state (C1 §7.3): the session's queue of receipted,
//! unsubmitted turns with their claims (design §3.1), the running turn's
//! phase and stop-order sender (§2), the close order (§4) and whether its one
//! dispatcher task exists. Whether the queue head may run is decided from
//! durable state (`Engine::decide`), never remembered here.
//!
//! Slot state is a `std` mutex: never held across an `.await`, taken under
//! `admission` and `sessions`, never the reverse (design §1).

use std::{
    collections::VecDeque,
    num::NonZeroU32,
    sync::{Arc, Mutex as StdMutex, Weak},
    time::Duration,
};

use serde_json::Value;
use tokio::sync::{Notify, watch};
use via_adapters::{StopCause, StopOrder};
use via_store::{CancelCause, CloseIntent};

use super::journal::Head;
use super::progress::{Progress, ProgressDelta};
use super::{Engine, lock};
use crate::api::{CloseMode, rfc3339};
use crate::{ApiError, Deadline, TurnNumber};
/// Most queued turns one session holds (C1 P6), also enforced by Store.
pub(super) const SESSION_QUEUE_LIMIT: u32 = via_store::SESSION_QUEUE_LIMIT;

/// Most queued turns the daemon holds across sessions (runtime §8); also the
/// dispatcher-start channel's capacity.
pub(super) const DAEMON_QUEUE_LIMIT: usize = 128;

/// Running harness processes daemon-wide unless daemon config's
/// `harness_processes.limit` sets another count (runtime §8, design §11; owner,
/// 2026-10-04, bead via-oq3).
pub(super) const DEFAULT_HARNESS_PROCESSES: NonZeroU32 = match NonZeroU32::new(8) {
    Some(slots) => slots,
    None => NonZeroU32::MIN,
};

/// First delay after a failed Store read or while waiting on an unowned predecessor.
const RETRY_MIN: Duration = Duration::from_millis(250);

/// Longest delay between retries.
const RETRY_MAX: Duration = Duration::from_secs(5);

/// The cleanup allowance after a stop's work deadline (runtime §5.2).
pub(super) const CLOSE_ALLOWANCE: Duration = Duration::from_secs(3);

/// Grace an idle-deadline stop gives the vendor before force (design §2).
const IDLE_GRACE: Duration = Duration::from_secs(10);

/// Whether the session's dispatcher task exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Dispatcher {
    None,
    /// Requested from daemon main, not yet running.
    Starting,
    Live,
}

/// Who owns a queued turn's cancellation (design §3.1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Owner {
    /// One `cancel` request, from `Waiting` only.
    Request,
    /// The dispatcher: a rollback with an order, the close pass or force.
    Dispatcher,
    /// The tree's deadline timer, from `Waiting` only (ownership §6.3).
    Expiry,
}

/// A queue entry's claim (design §3.1). Claims move only under slot state,
/// and only the claim owner writes the turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Claim {
    Waiting,
    /// The dispatcher reserved a harness-process slot and grants and submits it.
    Claimed,
    Cancelling(Owner),
}

/// How a queued turn's cancellation ended, published to every caller that
/// joined it (design §3.1 "one owner per cancellation").
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum QueuedOutcome {
    /// Durably cancelled.
    Committed,
    /// A read before the commit failed: nothing was written.
    ReadFailed,
    /// The commit did not happen.
    NotCommitted,
    /// The commit may have happened: the daemon latches.
    Uncertain,
}

/// A stop order's acknowledgement by the run loop (design §2 durability).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Ack {
    /// `cancel.requested` committed with this `requested_at`.
    Requested(String),
    /// `cancel.requested` could not be recorded.
    Failed,
    /// Vendor evidence acknowledged the stop of the order committed with
    /// this `requested_at`, while the turn still runs (x.3.2 X4 D7; C1
    /// §3.5 P7): its cleanup is pending.
    Acknowledged(String),
}

/// A submitted-or-claimed turn's stop channels. Dropping it closes both
/// watches, which waiters observe as the turn leaving the run loop.
pub(super) struct TurnStop {
    order: watch::Sender<Option<StopOrder>>,
    ack: watch::Sender<Option<Ack>>,
}

impl TurnStop {
    fn new() -> Self {
        Self {
            order: watch::Sender::new(None),
            ack: watch::Sender::new(None),
        }
    }

    /// Attaches `spec`'s order, or coalesces it into the one already
    /// attached: the first `requested_at`, `attached` and cause stay, a
    /// `store` cause overrides, a `protocol` cause overrides any but
    /// `store`, and the earlier `force_at` and `close_by` win (design §2).
    /// The order is dated inside its publication, under the watch's write
    /// lock: `attached` and its times come from one instant no value read
    /// can fall before (x.3.2 X4 D4.2, I11).
    fn attach(&self, spec: StopSpec, requested_at: String, wall: Option<tokio::time::Instant>) {
        self.order.send_modify(|current| {
            let now = tokio::time::Instant::now();
            let order = spec.order(requested_at, now, wall);
            match current {
                Some(existing) => {
                    if order.cause == StopCause::Store
                        || (order.cause == StopCause::Protocol
                            && existing.cause != StopCause::Store)
                    {
                        existing.cause = order.cause;
                    }
                    if order.force_at.instant() < existing.force_at.instant() {
                        existing.force_at = order.force_at;
                    }
                    if order.close_by.instant() < existing.close_by.instant() {
                        existing.close_by = order.close_by;
                    }
                }
                None => *current = Some(order),
            }
        });
    }
}

/// What a stop order asks for, before the turn's wall deadline caps it
/// (design §2's table).
#[derive(Clone, Copy, Debug)]
pub(super) enum StopSpec {
    /// A caller `cancel` with its grace.
    Cancel { force_after: Duration },
    /// A tree cancel's order (ownership §3.9): the operation's absolute
    /// `force_at`, shared by every target, never re-sampled at attach.
    CancelAt { force_at: tokio::time::Instant },
    /// A session `close`.
    Close {
        mode: CloseMode,
        deadline: tokio::time::Instant,
    },
    /// Core's idle deadline.
    Idle,
    /// The turn's own write did not commit (design §7.2 row 5).
    Store,
    /// Core refused the vendor's evidence (review r1): stops as `Store`.
    Protocol,
}

impl StopSpec {
    /// The order at `now`, capped by the turn's wall deadline once it is
    /// known (a claimed turn has none yet: it never launches under an order).
    pub(super) fn order(
        self,
        requested_at: String,
        now: tokio::time::Instant,
        wall: Option<tokio::time::Instant>,
    ) -> StopOrder {
        let cap = |at: tokio::time::Instant| wall.map_or(at, |wall| at.min(wall));
        let (cause, force_at, close_by) = match self {
            Self::Cancel { force_after } => {
                let force_at = cap(now + force_after);
                (StopCause::Cancel, force_at, force_at + CLOSE_ALLOWANCE)
            }
            Self::CancelAt { force_at } => {
                let force_at = cap(force_at.max(now));
                (StopCause::Cancel, force_at, force_at + CLOSE_ALLOWANCE)
            }
            Self::Idle => {
                let force_at = cap(now + IDLE_GRACE);
                (
                    StopCause::IdleDeadline,
                    force_at,
                    force_at + CLOSE_ALLOWANCE,
                )
            }
            Self::Store | Self::Protocol => {
                let close_by = now + CLOSE_ALLOWANCE;
                let close_by = wall.map_or(close_by, |wall| close_by.min(wall + CLOSE_ALLOWANCE));
                let cause = if matches!(self, Self::Store) {
                    StopCause::Store
                } else {
                    StopCause::Protocol
                };
                (cause, now, close_by.max(now))
            }
            Self::Close { mode, deadline } => {
                let force_at = match mode {
                    CloseMode::Graceful => cap(deadline
                        .checked_sub(CLOSE_ALLOWANCE)
                        .unwrap_or(now)
                        .max(now)),
                    CloseMode::Force => now,
                };
                let close_by = wall.map_or(deadline, |wall| deadline.min(wall + CLOSE_ALLOWANCE));
                (StopCause::Close, force_at, close_by.max(force_at))
            }
        };
        StopOrder {
            cause,
            requested_at,
            attached: now,
            force_at: Deadline::at(force_at),
            close_by: Deadline::at(close_by),
        }
    }
}

/// The reply every waiter of one close attempt gets (design §1 close watch).
pub(super) type CloseReply = Result<Value, ApiError>;

/// One close attempt's watch: `None` until the dispatcher publishes. It is
/// retained by every handle, so a caller that subscribes after the
/// publication still reads the outcome [r5.8].
pub(super) type CloseWatch = watch::Sender<Option<CloseReply>>;

/// A session's close order (design §4 step 7).
pub(super) struct CloseOrder {
    pub(super) mode: CloseMode,
    pub(super) deadline: tokio::time::Instant,
    /// Wall time of the close's acceptance: its cancellations' `requested_at`.
    pub(super) requested_at: String,
    /// A keyed close's intent, recorded with `Closed`.
    pub(super) operation: Option<CloseIntent>,
    watch: CloseWatch,
}

impl CloseOrder {
    pub(super) fn new(
        mode: CloseMode,
        deadline: tokio::time::Instant,
        operation: Option<CloseIntent>,
    ) -> Self {
        Self {
            mode,
            deadline,
            requested_at: rfc3339(std::time::SystemTime::now()),
            operation,
            watch: watch::Sender::new(None),
        }
    }

    fn spec(&self) -> StopSpec {
        StopSpec::Close {
            mode: self.mode,
            deadline: self.deadline,
        }
    }
}

/// The close pass's view of the close order.
pub(super) struct CloseTask {
    pub(super) mode: CloseMode,
    pub(super) deadline: tokio::time::Instant,
    pub(super) requested_at: String,
    pub(super) operation: Option<CloseIntent>,
}

/// One queued turn and its claim.
struct Entry {
    turn: TurnNumber,
    claim: Claim,
    /// While `Claimed`: the turn's stop channels (design §2 delivery).
    stop: Option<TurnStop>,
    /// A dispatcher-owned cancellation's cause and `requested_at`.
    cause: Option<(CancelCause, String)>,
    /// The current cancellation's outcome; replaced when it rolls back.
    outcome: watch::Sender<Option<QueuedOutcome>>,
}

impl Entry {
    fn new(turn: TurnNumber) -> Self {
        Self {
            turn,
            claim: Claim::Waiting,
            stop: None,
            cause: None,
            outcome: watch::Sender::new(None),
        }
    }
}

/// The submitted turn the dispatcher runs inline.
struct Running {
    turn: TurnNumber,
    /// Adapter's `execute` returned: no order is sent any more [r1.4].
    settling: bool,
    stop: TurnStop,
    /// The turn's wall deadline, from the submission clock [r1.11].
    wall: tokio::time::Instant,
    /// The published progress (Task 4 design §2.4).
    progress: Progress,
    /// Where the turn's acceptance stands, for `steer` (C1 §3.4).
    steering: watch::Sender<Steering>,
}

/// A running turn's acceptance as `steer` waits for it (C1 §3.4): a steer
/// that arrives while the turn is submitting waits for its acceptance,
/// and fails `no_active_turn` once the turn ends first.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Steering {
    /// Submitted, not yet accepted.
    Submitting,
    /// Accepted, with the vendor turn ID the acceptance named.
    Accepted(Option<String>),
    /// The turn's execution returned: nothing more reaches it.
    Ended,
}

/// Mutable dispatch state of one session.
struct State {
    /// Receipted turns without a confirmed submission, in number order.
    queue: VecDeque<Entry>,
    dispatcher: Dispatcher,
    running: Option<Running>,
    /// Sol r1 #7 (C1 §3.4): a turn whose submission committed and that
    /// does not run yet (its lane opening, its actor starting), with the
    /// acceptance watch `Running` takes over.
    submitting: Option<(TurnNumber, watch::Sender<Steering>)>,
    close: Option<CloseOrder>,
}

impl State {
    fn entry(&mut self, turn: TurnNumber) -> Option<&mut Entry> {
        self.queue.iter_mut().find(|entry| entry.turn == turn)
    }

    /// Requests the dispatcher when none exists; true when one must start.
    fn start(&mut self) -> bool {
        let start = self.dispatcher == Dispatcher::None;
        if start {
            self.dispatcher = Dispatcher::Starting;
        }
        start
    }
}

/// What a `cancel` found for its turn, under slot state (design §3).
pub(super) enum CancelStep {
    /// The turn was `Waiting`: the caller now owns its cancellation.
    Queued,
    /// An order was attached to the `Claimed` or running turn, or coalesced;
    /// the receiver reports its acknowledgement, and closes on the drop.
    Ordered(watch::Receiver<Option<Ack>>),
    /// The turn is settling: no order; the receiver closes on the drop.
    Settling(watch::Receiver<Option<Ack>>),
    /// Another owner is cancelling the queued turn: its outcome.
    Joined(watch::Receiver<Option<QueuedOutcome>>),
    /// Not queued, claimed or running here.
    Absent,
}

/// What the dispatcher found at the queue head.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Front {
    Empty,
    /// A close order is set; the close pass runs first (design §4).
    Closing,
    Turn(TurnNumber, Claim),
}

/// What the close pass or force does next with the queue.
pub(super) enum Sweep {
    /// Cancel this dispatcher-owned turn, with its cause.
    Cancel(TurnNumber, Option<(CancelCause, String)>),
    /// Only request-owned cancellations are left: wait for a wake.
    Wait,
    /// The queue is empty.
    Done,
}

/// One session's queue, dispatcher wake and the event head every writer of
/// it shares. A clone of `head` is a writer lease: the slot is not retired
/// while anyone else holds one.
pub(super) struct Slot {
    pub(super) head: Arc<Head>,
    /// Sol r2 #5 (C1 §3.4): a submission holds it from before its commit
    /// through its publication ([`Self::submitted`]), and a `steer` while
    /// it selects its turn ([`Self::steering`]), so no steer reads a
    /// committed submission that is not yet published. The steer releases
    /// it before it waits for the acceptance.
    pub(super) selection: tokio::sync::Mutex<()>,
    state: StdMutex<State>,
    wake: Notify,
    /// The engine whose idle-lane bound the slot's emptying enforces
    /// ([`Self::emptied`]); none for a write-only slot.
    engine: Weak<Engine>,
}

impl Slot {
    pub(super) fn new(head: Arc<Head>, engine: Weak<Engine>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            head,
            selection: tokio::sync::Mutex::new(()),
            state: StdMutex::new(State {
                queue: VecDeque::new(),
                dispatcher: Dispatcher::None,
                running: None,
                submitting: None,
                close: None,
            }),
            wake: Notify::new(),
        })
    }

    /// Adds a receipted turn `Waiting`, in number order, and wakes the
    /// dispatcher; true when no dispatcher exists and one must be started.
    pub(super) fn enqueue(&self, turn: TurnNumber) -> bool {
        let start = {
            let mut state = lock(&self.state);
            let at = state.queue.partition_point(|queued| queued.turn < turn);
            if state.queue.get(at).is_none_or(|entry| entry.turn != turn) {
                state.queue.insert(at, Entry::new(turn));
            }
            state.start()
        };
        self.wake();
        start
    }

    /// Wakes the dispatcher and every slot waiter; wakes before a wait
    /// coalesce into one.
    pub(super) fn wake(&self) {
        self.wake.notify_one();
    }

    /// Waits for the next wake.
    pub(super) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// The dispatcher task is running.
    pub(super) fn live(&self) {
        lock(&self.state).dispatcher = Dispatcher::Live;
    }

    /// The dispatcher's next concern: the close order first, else the head.
    pub(super) fn front(&self) -> Front {
        let state = lock(&self.state);
        if state.close.is_some() {
            return Front::Closing;
        }
        state
            .queue
            .front()
            .map_or(Front::Empty, |entry| Front::Turn(entry.turn, entry.claim))
    }

    /// Whether `turn` is still the `Waiting` head with no close order: the
    /// capacity wait's re-check (design §3.1).
    pub(super) fn waiting_head(&self, turn: TurnNumber) -> bool {
        let state = lock(&self.state);
        state.close.is_none()
            && state
                .queue
                .front()
                .is_some_and(|entry| entry.turn == turn && entry.claim == Claim::Waiting)
    }

    /// Claims the `Waiting` head for dispatch, unless a close order is set.
    /// Wakes: a claim change.
    pub(super) fn claim(&self, turn: TurnNumber) -> bool {
        let claimed = {
            let mut state = lock(&self.state);
            let open = state.close.is_none();
            match state.queue.front_mut() {
                Some(entry) if open && entry.turn == turn && entry.claim == Claim::Waiting => {
                    entry.claim = Claim::Claimed;
                    entry.stop = Some(TurnStop::new());
                    true
                }
                _ => false,
            }
        };
        if claimed {
            self.wake();
        }
        claimed
    }

    /// Whether a close order is set: the claim step's close check.
    pub(super) fn closing(&self) -> bool {
        lock(&self.state).close.is_some()
    }

    /// Rolls a `Claimed` turn back (design §3.1): to `Cancelling{dispatcher}`
    /// when a cancel order is attached, else to `Waiting`, where a close
    /// order's pass cancels it. Dropping its stop channels releases any
    /// waiter, which re-reads the claim. Wakes: a claim change.
    pub(super) fn rollback(&self, turn: TurnNumber) {
        {
            let mut state = lock(&self.state);
            if let Some(entry) = state.entry(turn)
                && entry.claim == Claim::Claimed
            {
                let order = entry
                    .stop
                    .take()
                    .and_then(|stop| stop.order.borrow().clone());
                match order {
                    Some(order) if order.cause == StopCause::Cancel => {
                        entry.claim = Claim::Cancelling(Owner::Dispatcher);
                        entry.cause = Some((CancelCause::Cancel, order.requested_at));
                    }
                    _ => entry.claim = Claim::Waiting,
                }
            }
        }
        self.wake();
    }

    /// A turn a stop holds (ownership §3.8, §6.3): `Claimed`, its
    /// submission refused by the gate, `Cancelling{expiry}`, its expiry
    /// refused by Store, or `Cancelling{request}`, a tree cancel owner's
    /// cancellation known not committed. It is still durably `queued`, and becomes
    /// `Cancelling{dispatcher}` with `cause`, dated by its attached order if
    /// any, else now; the dispatcher cancels it with no harness-process
    /// slot. Dropping its stop channels releases any waiter, which re-reads
    /// the claim; callers joined on an expiry or a request keep waiting for
    /// this cancellation's outcome. Wakes: a claim change.
    pub(super) fn gated(&self, turn: TurnNumber, cause: CancelCause) {
        {
            let mut state = lock(&self.state);
            if let Some(entry) = state.entry(turn)
                && matches!(
                    entry.claim,
                    Claim::Claimed | Claim::Cancelling(Owner::Expiry | Owner::Request)
                )
            {
                let requested_at = entry
                    .stop
                    .take()
                    .and_then(|stop| stop.order.borrow().clone())
                    .map_or_else(
                        || rfc3339(std::time::SystemTime::now()),
                        |order| order.requested_at,
                    );
                entry.claim = Claim::Cancelling(Owner::Dispatcher);
                entry.cause = Some((cause, requested_at));
            }
        }
        self.wake();
    }

    /// The `Claimed → running` transition (design §2): the turn leaves the
    /// queue and its stop channels, with any attached order, move to the run
    /// loop. Returns Route's order receiver and the run loop's own.
    pub(super) fn start_running(
        &self,
        turn: TurnNumber,
        wall: tokio::time::Instant,
        progress: Progress,
    ) -> (
        watch::Receiver<Option<StopOrder>>,
        watch::Receiver<Option<StopOrder>>,
    ) {
        let mut state = lock(&self.state);
        let position = state.queue.iter().position(|entry| entry.turn == turn);
        let stop = position
            .and_then(|at| state.queue.remove(at))
            .and_then(|mut entry| entry.stop.take())
            .unwrap_or_else(TurnStop::new);
        let receivers = (stop.order.subscribe(), stop.order.subscribe());
        let steering = state
            .submitting
            .take_if(|(submitting, _)| *submitting == turn)
            .map_or_else(
                || watch::Sender::new(Steering::Submitting),
                |(_, steering)| steering,
            );
        state.running = Some(Running {
            turn,
            settling: false,
            stop,
            wall,
            progress,
            steering,
        });
        receivers
    }

    /// `turn`'s submission committed (Sol r1 #7): from here a `steer`
    /// addresses it and waits for its acceptance, through its lane's
    /// opening and its actor's start, until it runs.
    pub(super) fn submitted(&self, turn: TurnNumber) {
        lock(&self.state).submitting = Some((turn, watch::Sender::new(Steering::Submitting)));
    }

    /// Applies one step-tracker delta to the running turn's published
    /// progress (Task 4 design §2.4), under the slot state mutex.
    pub(super) fn publish_progress(&self, turn: TurnNumber, delta: &ProgressDelta) {
        let mut state = lock(&self.state);
        if let Some(running) = state
            .running
            .as_mut()
            .filter(|running| running.turn == turn)
        {
            running.progress.apply(delta);
        }
    }

    /// A copy of the running turn's published progress when it is `turn`'s
    /// (Task 4 design §4.2), taken under the slot state mutex without a wait.
    pub(super) fn progress(&self, turn: u32) -> Option<Progress> {
        lock(&self.state)
            .running
            .as_ref()
            .filter(|running| running.progress.turn() == turn)
            .map(|running| running.progress.clone())
    }

    /// Issues the idle deadline's order (design §5) unless the turn is
    /// settling or already has an order: the timer disarms once any order
    /// exists, so it never shortens a cancel's or a close's `force_at`. The
    /// check and the attach are one transition under the slot state, which
    /// every other order's attach also takes [s2-r1.1]. Wakes: an order
    /// attached.
    pub(super) fn idle_order(&self, turn: TurnNumber) {
        let issued = {
            let state = lock(&self.state);
            match state
                .running
                .as_ref()
                .filter(|running| running.turn == turn && !running.settling)
            {
                Some(running) if running.stop.order.borrow().is_none() => {
                    let requested_at = rfc3339(std::time::SystemTime::now());
                    running
                        .stop
                        .attach(StopSpec::Idle, requested_at, Some(running.wall));
                    true
                }
                _ => false,
            }
        };
        if issued {
            self.wake();
        }
    }

    /// Sends the running turn an order with cause `store`, or upgrades its
    /// order to it (design §7.2 row 5): force at once, closing by
    /// `min(now + 3 s, wall + 3 s)`. A settling turn gets none: its
    /// disposition reads the turn's first failure. One transition under the
    /// slot state, like every other attach [s2-r1.1]. Wakes: an order
    /// attached.
    pub(super) fn store_order(&self, turn: TurnNumber) {
        self.failure_order(turn, StopSpec::Store);
    }

    /// As [`Self::store_order`], with cause `protocol`: Core refused the
    /// turn's vendor evidence (review r1).
    pub(super) fn protocol_order(&self, turn: TurnNumber) {
        self.failure_order(turn, StopSpec::Protocol);
    }

    fn failure_order(&self, turn: TurnNumber, spec: StopSpec) {
        let issued = {
            let state = lock(&self.state);
            match state
                .running
                .as_ref()
                .filter(|running| running.turn == turn && !running.settling)
            {
                Some(running) => {
                    let requested_at = rfc3339(std::time::SystemTime::now());
                    running.stop.attach(spec, requested_at, Some(running.wall));
                    true
                }
                None => false,
            }
        };
        if issued {
            self.wake();
        }
    }

    /// Publishes the run loop's acknowledgement of the turn's order.
    pub(super) fn acknowledge(&self, turn: TurnNumber, ack: Ack) {
        let state = lock(&self.state);
        if let Some(running) = state
            .running
            .as_ref()
            .filter(|running| running.turn == turn)
        {
            running.stop.ack.send_replace(Some(ack));
        }
    }

    /// x.3.2 X4 D7: the driver reported vendor acknowledgement of the
    /// running turn's stop. Shown only over a committed order's
    /// `Requested`; a `Failed` acknowledgement, or none, stands.
    pub(super) fn acknowledged(&self, turn: TurnNumber) {
        let state = lock(&self.state);
        if let Some(running) = state
            .running
            .as_ref()
            .filter(|running| running.turn == turn)
        {
            running.stop.ack.send_if_modified(|ack| match ack {
                Some(Ack::Requested(requested_at)) => {
                    *ack = Some(Ack::Acknowledged(std::mem::take(requested_at)));
                    true
                }
                Some(Ack::Failed | Ack::Acknowledged(_)) | None => false,
            });
        }
    }

    /// The running turn's acknowledgement as `status` shows it (x.3.2 X4
    /// D7), if any.
    pub(super) fn cancel_shown(&self, turn: TurnNumber) -> Option<Ack> {
        let state = lock(&self.state);
        state
            .running
            .as_ref()
            .filter(|running| running.turn == turn)
            .and_then(|running| running.stop.ack.borrow().clone())
    }

    /// Marks the running turn `settling` once `execute` returned, and returns
    /// its order, if any [r1.4].
    pub(super) fn settle(&self, turn: TurnNumber) -> Option<StopOrder> {
        let mut state = lock(&self.state);
        let running = state
            .running
            .as_mut()
            .filter(|running| running.turn == turn)?;
        running.settling = true;
        running.steering.send_replace(Steering::Ended);
        running.stop.order.borrow().clone()
    }

    /// The running turn, not yet settling, else the submitted turn that
    /// does not run yet, and its acceptance watch: the turn a `steer`
    /// addresses (C1 §3.4).
    pub(super) fn steering(&self) -> Option<(TurnNumber, watch::Receiver<Steering>)> {
        let state = lock(&self.state);
        if let Some(running) = state.running.as_ref() {
            return (!running.settling).then(|| (running.turn, running.steering.subscribe()));
        }
        let (turn, steering) = state.submitting.as_ref()?;
        Some((*turn, steering.subscribe()))
    }

    /// The running turn's acceptance committed, naming `vendor_turn`.
    pub(super) fn accepted(&self, turn: TurnNumber, vendor_turn: Option<String>) {
        let state = lock(&self.state);
        if let Some(running) = state
            .running
            .as_ref()
            .filter(|running| running.turn == turn)
        {
            running
                .steering
                .send_replace(Steering::Accepted(vendor_turn));
        }
    }

    /// The run loop is done with the turn: its stop channels drop, which
    /// waiters observe. Wakes: the drop.
    pub(super) fn finish_running(&self, turn: TurnNumber) {
        {
            let mut state = lock(&self.state);
            if state
                .running
                .as_ref()
                .is_some_and(|running| running.turn == turn)
            {
                state.running = None;
            }
            // A submitted turn that never ran ends its steer waits too.
            if let Some((_, steering)) = state
                .submitting
                .take_if(|(submitting, _)| *submitting == turn)
            {
                steering.send_replace(Steering::Ended);
            }
        }
        self.wake();
        self.emptied();
    }

    /// Whether the session has a queue entry (`Waiting`, `Claimed` or
    /// `Cancelling`) or a running or settling turn, read under one slot
    /// state lock, so no queue-to-running move falls between two reads
    /// (the force set, design §6.3 [O3]).
    pub(super) fn unfinished(&self) -> bool {
        let state = lock(&self.state);
        !state.queue.is_empty() || state.running.is_some()
    }

    /// The session's running turn, if any.
    pub(super) fn running_turn(&self) -> Option<TurnNumber> {
        lock(&self.state)
            .running
            .as_ref()
            .map(|running| running.turn)
    }

    /// A `cancel`'s step for `turn` under slot state (design §3.1, §3.3):
    /// takes a `Waiting` turn, attaches `spec`'s order to a claimed or running
    /// one, and joins any other cancellation. Wakes: a claim change or an
    /// order attached.
    pub(super) fn cancel_step(&self, turn: TurnNumber, spec: StopSpec) -> CancelStep {
        let step = {
            let mut state = lock(&self.state);
            if let Some(running) = state
                .running
                .as_ref()
                .filter(|running| running.turn == turn)
            {
                if running.settling {
                    CancelStep::Settling(running.stop.ack.subscribe())
                } else {
                    let requested_at = rfc3339(std::time::SystemTime::now());
                    running.stop.attach(spec, requested_at, Some(running.wall));
                    CancelStep::Ordered(running.stop.ack.subscribe())
                }
            } else {
                match state.entry(turn) {
                    None => CancelStep::Absent,
                    Some(entry) => match entry.claim {
                        Claim::Waiting => {
                            entry.claim = Claim::Cancelling(Owner::Request);
                            entry.outcome = watch::Sender::new(None);
                            CancelStep::Queued
                        }
                        Claim::Claimed => match &entry.stop {
                            Some(stop) => {
                                let requested_at = rfc3339(std::time::SystemTime::now());
                                stop.attach(spec, requested_at, None);
                                CancelStep::Ordered(stop.ack.subscribe())
                            }
                            None => CancelStep::Absent,
                        },
                        Claim::Cancelling(_) => CancelStep::Joined(entry.outcome.subscribe()),
                    },
                }
            }
        };
        if !matches!(step, CancelStep::Absent | CancelStep::Joined(_)) {
            self.wake();
        }
        step
    }

    /// Ends a cancellation that did not commit (design §3.2): a request's
    /// read failure or not-committed commit rolls back to `Waiting`; an
    /// uncertain one stays `Cancelling`, as does any dispatcher-owned one.
    /// Publishes `outcome` to every joined caller. Wakes: a claim change.
    pub(super) fn cancel_failed(&self, turn: TurnNumber, outcome: QueuedOutcome) {
        {
            let mut state = lock(&self.state);
            if let Some(entry) = state.entry(turn) {
                entry.outcome.send_replace(Some(outcome));
                let rollback = matches!(
                    entry.claim,
                    Claim::Cancelling(Owner::Request | Owner::Expiry)
                ) && outcome != QueuedOutcome::Uncertain;
                if rollback {
                    entry.claim = Claim::Waiting;
                    entry.outcome = watch::Sender::new(None);
                }
            }
        }
        self.wake();
    }

    /// A dispatcher-owned cancellation's read failed (design §7.3
    /// [r1.13]): every caller joined so far gets a plain `store_error`. The
    /// claim is kept, and a caller joining later waits for the retry. The
    /// slot mutex alone. No wake: the claim is unchanged.
    pub(super) fn read_failed(&self, turn: TurnNumber) {
        let mut state = lock(&self.state);
        if let Some(entry) = state.entry(turn)
            && entry.claim == Claim::Cancelling(Owner::Dispatcher)
        {
            entry.outcome.send_replace(Some(QueuedOutcome::ReadFailed));
            entry.outcome = watch::Sender::new(None);
        }
    }

    /// Takes the dispatcher's next cancellation for the close pass or force
    /// (design §3.1, §4 step 1): the first `Waiting` turn becomes
    /// `Cancelling{dispatcher}` with `cause`; one already dispatcher-owned is
    /// retried. Request-owned cancellations are waited for. Wakes: a claim
    /// change.
    pub(super) fn sweep(&self, cause: Option<&(CancelCause, String)>) -> Sweep {
        let sweep = {
            let mut state = lock(&self.state);
            let mut waiting = false;
            let mut next = Sweep::Done;
            for entry in &mut state.queue {
                match entry.claim {
                    Claim::Waiting => {
                        entry.claim = Claim::Cancelling(Owner::Dispatcher);
                        entry.cause = cause.cloned();
                        entry.outcome = watch::Sender::new(None);
                        next = Sweep::Cancel(entry.turn, entry.cause.clone());
                        break;
                    }
                    Claim::Cancelling(Owner::Dispatcher) => {
                        next = Sweep::Cancel(entry.turn, entry.cause.clone());
                        break;
                    }
                    Claim::Cancelling(Owner::Request | Owner::Expiry) | Claim::Claimed => {
                        waiting = true;
                    }
                }
            }
            if waiting && matches!(next, Sweep::Done) {
                Sweep::Wait
            } else {
                next
            }
        };
        if matches!(sweep, Sweep::Cancel(..)) {
            self.wake();
        }
        sweep
    }

    /// Takes `turn` for the tree deadline's expiry (ownership §6.3): from
    /// `Waiting`, for the timer's sweep, whatever permit its dispatcher
    /// waits for, or from `Claimed`, for the dispatcher whose submission
    /// the gate refused. Not while a close order is set, or a stop order is
    /// attached to the claim: the stop's owner settles the turn, and its
    /// stop wins over expiry. Wakes: a claim change.
    pub(super) fn take_expiring(&self, turn: TurnNumber, from: Claim) -> bool {
        {
            let mut state = lock(&self.state);
            if state.close.is_some() {
                return false;
            }
            let Some(entry) = state.entry(turn) else {
                return false;
            };
            if entry.claim != from
                || entry
                    .stop
                    .as_ref()
                    .is_some_and(|stop| stop.order.borrow().is_some())
            {
                return false;
            }
            entry.stop = None;
            entry.claim = Claim::Cancelling(Owner::Expiry);
            entry.outcome = watch::Sender::new(None);
        }
        self.wake();
        true
    }

    /// Whether the dispatcher owns a cancellation of `turn`
    /// (`Cancelling{dispatcher}`): its read streak resolves it (design §7.3).
    pub(super) fn dispatcher_cancelling(&self, turn: TurnNumber) -> bool {
        lock(&self.state)
            .entry(turn)
            .is_some_and(|entry| entry.claim == Claim::Cancelling(Owner::Dispatcher))
    }

    /// Makes a `Waiting` head dispatcher-owned for a P6 cancellation.
    pub(super) fn own(&self, turn: TurnNumber) -> bool {
        let mut state = lock(&self.state);
        match state.entry(turn) {
            Some(entry) if entry.claim == Claim::Waiting => {
                entry.claim = Claim::Cancelling(Owner::Dispatcher);
                entry.outcome = watch::Sender::new(None);
                true
            }
            Some(entry) => entry.claim == Claim::Cancelling(Owner::Dispatcher),
            None => false,
        }
    }

    /// Test-only: callers waiting on `turn`'s stop acknowledgement while it
    /// is claimed, and on its current cancellation's outcome.
    #[cfg(test)]
    pub(super) fn watchers(&self, turn: TurnNumber) -> (usize, usize) {
        lock(&self.state).entry(turn).map_or((0, 0), |entry| {
            (
                entry
                    .stop
                    .as_ref()
                    .map_or(0, |stop| stop.ack.receiver_count()),
                entry.outcome.receiver_count(),
            )
        })
    }

    /// The cause of a dispatcher-owned cancellation.
    pub(super) fn cause(&self, turn: TurnNumber) -> Option<(CancelCause, String)> {
        lock(&self.state)
            .entry(turn)
            .and_then(|entry| entry.cause.clone())
    }

    /// Every queued turn, oldest first.
    pub(super) fn queued(&self) -> Vec<TurnNumber> {
        lock(&self.state)
            .queue
            .iter()
            .map(|entry| entry.turn)
            .collect()
    }

    /// Removes a turn that left the queue durably terminal (cancelled, or
    /// failed without agent I/O, design §7.2 row 2), publishing `committed`
    /// to its joined callers. Wakes: the pop.
    pub(super) fn pop(&self, turn: TurnNumber) {
        {
            let mut state = lock(&self.state);
            if let Some(at) = state.queue.iter().position(|entry| entry.turn == turn)
                && let Some(entry) = state.queue.remove(at)
            {
                entry.outcome.send_replace(Some(QueuedOutcome::Committed));
            }
        }
        self.wake();
        self.emptied();
    }

    /// Sets the close order (design §4 step 7) and attaches a `close` stop
    /// order to a claimed or running turn [r1.1]. Returns the attempt's
    /// watch and whether a dispatcher must be started (amendment A2).
    /// Wakes: a close order set.
    pub(super) fn set_close(&self, order: CloseOrder) -> (CloseWatch, bool) {
        let result = {
            let mut state = lock(&self.state);
            let spec = order.spec();
            let requested_at = order.requested_at.clone();
            if let Some(running) = state.running.as_ref().filter(|running| !running.settling) {
                running
                    .stop
                    .attach(spec, requested_at.clone(), Some(running.wall));
            }
            for entry in &state.queue {
                if let (Claim::Claimed, Some(stop)) = (entry.claim, &entry.stop) {
                    stop.attach(spec, requested_at.clone(), None);
                }
            }
            let watch = order.watch.clone();
            state.close = Some(order);
            (watch, state.start())
        };
        self.wake();
        result
    }

    /// The close attempt in progress, if any: its watch (design §4 steps 2
    /// and 5).
    pub(super) fn close_watch(&self) -> Option<CloseWatch> {
        lock(&self.state)
            .close
            .as_ref()
            .map(|close| close.watch.clone())
    }

    /// A second close with `mode: force` escalates the attempt to force now
    /// (design §4 step 5). Wakes: an order attached.
    pub(super) fn escalate_close(&self) {
        self.escalate_close_to(CloseMode::Force, None);
    }

    /// Escalates the close attempt monotonically (ownership §3.8, a joining
    /// tree close): `force` replaces `graceful`, and an earlier `deadline`
    /// replaces a later one, never the reverse; the stop orders are
    /// re-attached, so each keeps its earlier times. Wakes: an order
    /// attached.
    pub(super) fn escalate_close_to(
        &self,
        mode: CloseMode,
        deadline: Option<tokio::time::Instant>,
    ) {
        {
            let mut state = lock(&self.state);
            let Some(close) = state.close.as_mut() else {
                return;
            };
            if mode == CloseMode::Force {
                close.mode = CloseMode::Force;
            }
            if let Some(deadline) = deadline {
                close.deadline = close.deadline.min(deadline);
            }
            let spec = close.spec();
            let requested_at = close.requested_at.clone();
            if let Some(running) = state.running.as_ref().filter(|running| !running.settling) {
                running
                    .stop
                    .attach(spec, requested_at.clone(), Some(running.wall));
            }
            for entry in &state.queue {
                if let (Claim::Claimed, Some(stop)) = (entry.claim, &entry.stop) {
                    stop.attach(spec, requested_at.clone(), None);
                }
            }
        }
        self.wake();
    }

    /// The close pass's copy of the close order.
    pub(super) fn close_task(&self) -> Option<CloseTask> {
        lock(&self.state).close.as_ref().map(|close| CloseTask {
            mode: close.mode,
            deadline: close.deadline,
            requested_at: close.requested_at.clone(),
            operation: close.operation.clone(),
        })
    }

    /// Publishes the close attempt's reply and clears the order, under slot
    /// state (design §1 close watch): a later caller finds no attempt in
    /// progress. Wakes: the order cleared.
    pub(super) fn finish_close(&self, reply: CloseReply) {
        {
            let mut state = lock(&self.state);
            if let Some(close) = state.close.take() {
                close.watch.send_replace(Some(reply));
            }
        }
        self.wake();
        self.emptied();
    }

    /// After a change that may have left the slot unoccupied: its session's
    /// lane may now count as idle, so the idle-lane bound is enforced
    /// (runtime §8, [`Engine::evict_idle`]). Called with no slot state,
    /// `sessions` or `lanes` lock held.
    fn emptied(&self) {
        if self.unoccupied()
            && let Some(engine) = self.engine.upgrade()
        {
            engine.evict_idle();
        }
    }

    /// Marks the dispatcher gone if nothing is queued, running or closing;
    /// the caller holds `admission`. Returns whether it exited.
    pub(super) fn exit(&self) -> bool {
        let mut state = lock(&self.state);
        if !state.queue.is_empty() || state.running.is_some() || state.close.is_some() {
            return false;
        }
        state.dispatcher = Dispatcher::None;
        true
    }

    /// No turn queued or running and no close order: the session has no
    /// work for its lane (C2 §3 idle lanes).
    pub(super) fn unoccupied(&self) -> bool {
        let state = lock(&self.state);
        state.queue.is_empty() && state.running.is_none() && state.close.is_none()
    }

    /// No queued turn, close order or dispatcher: the slot may be retired.
    pub(super) fn idle(&self) -> bool {
        let state = lock(&self.state);
        state.queue.is_empty() && state.close.is_none() && state.dispatcher == Dispatcher::None
    }

    /// Marks the dispatcher gone after a force stop or a Store failure,
    /// whatever it leaves queued: nothing restarts it, since receipts are refused.
    pub(super) fn stop(&self) {
        lock(&self.state).dispatcher = Dispatcher::None;
    }

    /// A dispatcher was requested but has not run.
    pub(super) fn starting(&self) -> bool {
        lock(&self.state).dispatcher == Dispatcher::Starting
    }

    /// Whether only the slot itself holds its head: no writer lease is out.
    pub(super) fn unleased(&self) -> bool {
        Arc::strong_count(&self.head) == 1
    }
}

/// Exponential retry delay for Store reads: 250 ms doubling to 5 s, reset
/// by a successful step.
pub(super) struct Backoff(Duration);

impl Backoff {
    pub(super) fn new() -> Self {
        Self(RETRY_MIN)
    }

    /// The delay to wait now; the next one doubles up to the cap.
    pub(super) fn next(&mut self) -> Duration {
        let delay = self.0;
        self.0 = (self.0 * 2).min(RETRY_MAX);
        delay
    }

    pub(super) fn reset(&mut self) {
        self.0 = RETRY_MIN;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Weak};
    use std::time::Duration;

    use tokio::time::Instant;
    use via_adapters::{StopOrder, TurnActivity};

    use super::{CancelStep, CloseOrder, Slot, StopSpec};
    use crate::TurnNumber;
    use crate::api::CloseMode;
    use crate::engine::journal::Head;
    use crate::engine::lock;
    use crate::engine::progress::{Clock, Progress};

    const FORCE_AFTER: Duration = Duration::from_secs(60);
    const CANCEL: StopSpec = StopSpec::Cancel {
        force_after: FORCE_AFTER,
    };

    fn turn() -> TurnNumber {
        TurnNumber::try_from(1).unwrap()
    }

    /// A slot whose turn 1 is claimed and, when `running`, runs under
    /// `wall`.
    fn slot(running: bool, wall: Instant) -> Arc<Slot> {
        let slot = Slot::new(Head::new(None), Weak::new());
        slot.enqueue(turn());
        assert!(slot.claim(turn()));
        if running {
            let clock = Clock::now();
            let progress = Progress::new(1, clock, TurnActivity::new(clock.base()));
            drop(slot.start_running(turn(), wall, progress));
        }
        slot
    }

    /// The turn's order, running or claimed.
    fn order(slot: &Slot) -> StopOrder {
        let state = lock(&slot.state);
        let stop = match state.running.as_ref() {
            Some(running) => &running.stop,
            None => state.queue[0].stop.as_ref().unwrap(),
        };
        stop.order.borrow().clone().expect("an order is attached")
    }

    /// The order is dated at its publication's instant `at`, with its
    /// times derived from that same instant.
    fn dated(order: &StopOrder, spec: StopSpec, at: Instant, wall: Option<Instant>) {
        let expected = spec.order(String::new(), at, wall);
        assert_eq!(order.attached, at, "{spec:?}");
        assert_eq!(
            order.force_at.instant(),
            expected.force_at.instant(),
            "{spec:?}"
        );
        assert_eq!(
            order.close_by.instant(),
            expected.close_by.instant(),
            "{spec:?}"
        );
    }

    /// x.3.2 X4 D4.2 (`stop_order_attached_at_publication`, d3): every
    /// attach path dates its order at the publication's instant, the
    /// order's times derived from it; a second publication merged into the
    /// order keeps the first's `attached`, which is not after its own.
    #[tokio::test(start_paused = true)]
    async fn stop_order_attached_at_publication() {
        type Publish = fn(&Slot);
        let close = |mode| {
            move |slot: &Slot| {
                let order = CloseOrder::new(mode, Instant::now() + Duration::from_secs(30), None);
                drop(slot.set_close(order));
            }
        };
        let deadline = |slot: &Slot| {
            let state = lock(&slot.state);
            state.close.as_ref().map(|close| close.deadline)
        };
        let paths: [(&str, bool, Publish); 5] = [
            ("cancel_step running", true, |slot| {
                assert!(matches!(
                    slot.cancel_step(turn(), CANCEL),
                    CancelStep::Ordered(_)
                ));
            }),
            ("cancel_step claimed", false, |slot| {
                assert!(matches!(
                    slot.cancel_step(turn(), CANCEL),
                    CancelStep::Ordered(_)
                ));
            }),
            ("idle_order", true, |slot| slot.idle_order(turn())),
            ("store_order", true, |slot| slot.store_order(turn())),
            ("protocol_order", true, |slot| slot.protocol_order(turn())),
        ];
        let start = Instant::now();
        let wall = start + Duration::from_secs(600);
        for (path, running, publish) in paths {
            let slot = slot(running, wall);
            tokio::time::advance(Duration::from_secs(7)).await;
            let at = Instant::now();
            publish(&slot);
            let spec = match path {
                "idle_order" => StopSpec::Idle,
                "store_order" => StopSpec::Store,
                "protocol_order" => StopSpec::Protocol,
                _ => CANCEL,
            };
            let cap = running.then_some(wall);
            dated(&order(&slot), spec, at, cap);
            if spec_is_cancel(spec) {
                assert_eq!(
                    order(&slot).force_at.instant(),
                    (at + FORCE_AFTER).min(wall)
                );
            }
            // A later publication merges: the first instant stays.
            tokio::time::advance(Duration::from_secs(5)).await;
            let later = Instant::now();
            assert!(matches!(
                slot.cancel_step(turn(), CANCEL),
                CancelStep::Ordered(_)
            ));
            let merged = order(&slot);
            assert_eq!(merged.attached, at, "{path}: the merge keeps the first");
            assert!(merged.attached <= later, "{path}");
        }
        for (path, running) in [("set_close running", true), ("set_close claimed", false)] {
            for mode in [CloseMode::Graceful, CloseMode::Force] {
                let slot = slot(running, wall);
                tokio::time::advance(Duration::from_secs(3)).await;
                let at = Instant::now();
                close(mode)(&slot);
                let spec = StopSpec::Close {
                    mode,
                    deadline: deadline(&slot).unwrap(),
                };
                dated(&order(&slot), spec, at, running.then_some(wall));
                // `escalate_close` merges into it: the first instant stays.
                tokio::time::advance(Duration::from_secs(2)).await;
                slot.escalate_close();
                assert_eq!(order(&slot).attached, at, "{path} {mode:?}");
            }
        }
        // `escalate_close` publishing first: dated at its own instant.
        let slot = slot(true, wall);
        let order_deadline = Instant::now() + Duration::from_secs(30);
        {
            let mut state = lock(&slot.state);
            state.close = Some(CloseOrder::new(CloseMode::Graceful, order_deadline, None));
        }
        tokio::time::advance(Duration::from_secs(4)).await;
        let at = Instant::now();
        slot.escalate_close();
        let spec = StopSpec::Close {
            mode: CloseMode::Force,
            deadline: order_deadline,
        };
        dated(&order(&slot), spec, at, Some(wall));
    }

    fn spec_is_cancel(spec: StopSpec) -> bool {
        matches!(spec, StopSpec::Cancel { .. })
    }
}
