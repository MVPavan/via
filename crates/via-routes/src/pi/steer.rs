//! The Pi route's steer lane (packet §2.3; C2 §2 `SteerInput`): Core's
//! steer goes to Pi as one RPC `steer` command, written only while the
//! run is on and no abort was sent. Pi's `queued` reply is not delivery.
//! Delivery is Pi's injection of that input into the run: a `queue_update`
//! that drops it, then the user message with its exact text, before the
//! next model call (E20, E55).
//!
//! VIA keeps at most one steer in Pi's queue: the next request is taken
//! only once the last one was answered. Pi's default one-at-a-time mode
//! injects one steer per step anyway, so this costs no step, and it makes
//! every queue change and injection name that one steer: two steers of one
//! text, or a steer of the prompt's text, are never confused.
//!
//! A steer's write not yet started when the turn settles, aborts, fails or
//! is dropped is withdrawn, so no byte of it reaches Pi (C2 §2); a started
//! line is finished whole. The turn's `run_turn` owns the [`SteerFence`]:
//! dropped, it withdraws the write at once, under the lock the route
//! registers the write with, before Route's own task runs again. An injection read after the abort was queued is
//! not delivery unless Pi wrote it before: Wire's count of the messages it
//! had read then ([`via_wire::WireSender::received`]) is the cut.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::{mpsc, oneshot};
use via_wire::{PendingWrite, WireError, WriteState, WriteTicket};

use super::messages::{STEER_LINE_MAX, steer_line_len};
use crate::SendOutcome;
use crate::steer::{ControlPermit, SteerProgress, SteerRefused, SteerRequest};

/// Packet §2.3: Pi expands a skill command in a steer before it queues it
/// (Pi's RPC docs), so what it injects is not the caller's text. Prompt
/// templates expand too, but `-np` removes them; extension commands need
/// extensions, which `-ne` removes.
const EXPANDED: &str = "/skill:";

/// Where VIA's steer stands in Pi's queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// Written, or being written; no `queue_update` listed it yet.
    Sent,
    /// A `queue_update` listed it: as its text, or, `altered`, as other
    /// text (Pi's queue holds no input but VIA's one steer, so the entry
    /// is it, changed by Pi).
    Queued { altered: bool },
    /// A later `queue_update` dropped it: Pi took it out of the queue, and
    /// the next user message is what it injected.
    Dequeued,
}

/// The one steer VIA wrote whose answer is still open.
struct Flight {
    /// Its command's request ID.
    id: String,
    text: String,
    token: u64,
    /// The caller's answer, until it is given.
    reply: Option<oneshot::Sender<Result<(), SteerRefused>>>,
    progress: Arc<SteerProgress>,
    /// Its share of the control budget, returned with it.
    _permit: ControlPermit,
    stage: Stage,
    /// Its write, until that answers.
    write: Option<Write>,
    /// Pi injected it into the run (its report is on the hop); it is
    /// answered once its write is confirmed too.
    injected: bool,
    /// Its answer was given while its write was still pending (review r4):
    /// the caller has it at once, whatever ends the turn after, and the
    /// flight stays until the write answered, so its share of Wire's
    /// control budget is back before the next steer is written (review r3
    /// #4).
    answered: bool,
}

/// What withdraws a steer write before its first byte: the connection's
/// sender (`WireSender::withdraw`), returning the write's state after.
pub(crate) type Withdraw = Arc<dyn Fn(WriteTicket) -> WriteState + Send + Sync>;

/// A steer write not yet answered, and what withdraws it, so the lane can
/// withdraw it even when dropped.
struct Write {
    pending: PendingWrite,
    ticket: WriteTicket,
    withdraw: Withdraw,
}

/// Whether a write in `state` is answered with nothing of it written.
fn unwritten(state: WriteState) -> bool {
    match state {
        WriteState::Withdrawn | WriteState::Expired | WriteState::Done(SendOutcome::NotWritten) => {
            true
        }
        WriteState::Queued
        | WriteState::Claimed
        | WriteState::Started
        | WriteState::Done(SendOutcome::Written | SendOutcome::Indeterminate) => false,
    }
}

/// The turn's steer fence (C2 §2: an unstarted write never outlives its
/// turn, `run_turn`'s drop included). Route registers each steer write
/// with it; [`SteerFenceOwner`], held by the turn's `run_turn`, closes it
/// when dropped, withdrawing the registered write unless its first byte
/// was written, synchronously and whatever Route's task is doing. A write
/// registered once the fence closed is withdrawn by Route before it is
/// ever queued. Opened by [`steer_fence`].
#[derive(Clone, Default)]
pub struct SteerFence(Arc<Mutex<Fenced>>);

#[derive(Default)]
struct Fenced {
    closed: bool,
    /// The last steer write registered, with its request's progress;
    /// withdrawing one already answered leaves it as it is.
    write: Option<(Withdraw, WriteTicket, Arc<SteerProgress>)>,
}

/// The `run_turn` side of a [`SteerFence`]: dropped, it closes the fence.
pub struct SteerFenceOwner(SteerFence);

impl Drop for SteerFenceOwner {
    fn drop(&mut self) {
        let write = {
            let mut fenced = self.0.lock();
            fenced.closed = true;
            fenced.write.take()
        };
        // Withdrawal is decided under Wire's queue lock: once it returns
        // `Withdrawn`, the writer never starts the write. That, or a write
        // already answered with nothing written (expired, or refused at
        // the writer's end) before Route took its answer, tells its caller,
        // answered when the turn's steer callers are, that nothing was
        // written (`no_active_turn`; review r3 B).
        if let Some((withdraw, ticket, progress)) = write
            && unwritten(withdraw(ticket))
        {
            progress.mark_unwritten();
        }
    }
}

/// A turn's steer fence: the owner for its `run_turn`, and Route's end.
#[must_use]
pub fn steer_fence() -> (SteerFenceOwner, SteerFence) {
    let fence = SteerFence::default();
    (SteerFenceOwner(fence.clone()), fence)
}

impl SteerFence {
    /// Never held across an await; a poisoned fence is still consistent.
    fn lock(&self) -> MutexGuard<'_, Fenced> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registers the write of `ticket` for the request of `progress` and
    /// marks its write started, both under the fence's lock (review r3 A):
    /// false once the fence closed, the request then left unmarked and the
    /// caller withdrawing the write, which was never queued.
    fn hold(
        &self,
        withdraw: &Withdraw,
        ticket: &WriteTicket,
        progress: &Arc<SteerProgress>,
    ) -> bool {
        let mut fenced = self.lock();
        if fenced.closed {
            return false;
        }
        progress.mark_write_started();
        fenced.write = Some((Arc::clone(withdraw), ticket.clone(), Arc::clone(progress)));
        true
    }
}

/// An event of the steer lane.
pub(crate) enum SteerEvent {
    /// A steer request, or `None` once the driver's lane closed.
    Request(Option<SteerRequest>),
    /// The pending steer write answered.
    Written(Result<SendOutcome, WireError>),
}

/// The turn's steer lane on Route's side. Dropped with the turn, it
/// withdraws an unstarted write (that steer is answered `NotActive`) and
/// otherwise answers nothing: an open steer's reply is dropped, so the
/// driver tells one Pi may have from one never written (C2 `SteerError`).
pub(crate) struct Steering {
    requests: Option<mpsc::Receiver<SteerRequest>>,
    /// The turn's fence, which `run_turn` closes when it ends.
    fence: SteerFence,
    flight: Option<Flight>,
    /// The vendor messages Route decoded this turn, in Wire's order.
    seen: u64,
    /// The abort's cut: Wire's count when VIA queued the abort. A message
    /// past it may follow Pi's taking the abort.
    cut: Option<u64>,
}

/// The open steer's answer once its write answered `outcome`, `injected`
/// if Pi already injected it; `None` while it waits for its injection
/// ([`Steering::written`]).
fn write_answer(
    outcome: &Result<SendOutcome, WireError>,
    injected: bool,
) -> Option<Result<(), SteerRefused>> {
    match outcome {
        Ok(SendOutcome::Written) if injected => Some(Ok(())),
        Ok(SendOutcome::Written) => None,
        Ok(SendOutcome::NotWritten) => Some(Err(SteerRefused::NotActive)),
        Ok(SendOutcome::Indeterminate) | Err(_) => Some(Err(SteerRefused::NotWritten)),
    }
}

/// Why a steer request is refused before anything is written: `NotActive`
/// unless the run is on and steerable (`steerable`: the prompt's `started`
/// reply was read, no `agent_settled`, no abort sent, no stall); else
/// `TurnMismatch` when it names a vendor turn other than `running`; else
/// `NotSteerable` for `text` Pi would expand ([`EXPANDED`]); else
/// `OverCapacity` for a line past [`STEER_LINE_MAX`].
pub(crate) fn refusal(
    steerable: bool,
    expected: Option<&str>,
    running: &str,
    text: &str,
) -> Option<SteerRefused> {
    if !steerable {
        Some(SteerRefused::NotActive)
    } else if expected.is_some_and(|expected| expected != running) {
        Some(SteerRefused::TurnMismatch)
    } else if text.trim_start().starts_with(EXPANDED) {
        Some(SteerRefused::NotSteerable)
    } else if steer_line_len(text) > STEER_LINE_MAX {
        Some(SteerRefused::OverCapacity)
    } else {
        None
    }
}

impl Steering {
    /// The lane over the driver's `requests`, fenced by `fence`.
    pub(crate) fn new(requests: mpsc::Receiver<SteerRequest>, fence: SteerFence) -> Self {
        Self {
            requests: Some(requests),
            fence,
            flight: None,
            seen: 0,
            cut: None,
        }
    }

    /// Whether [`Self::event`] may resolve now: the open steer's write, or
    /// the next request once no steer is open.
    pub(crate) fn has_event(&self) -> bool {
        match &self.flight {
            Some(flight) => flight.write.is_some(),
            None => self.requests.is_some(),
        }
    }

    /// The lane's next event; never resolves without one. Cancel-safe: the
    /// write stays pinned in its flight, and a request is never lost by
    /// `recv`.
    pub(crate) async fn event(&mut self) -> SteerEvent {
        match (&mut self.flight, &mut self.requests) {
            (
                Some(Flight {
                    write: Some(write), ..
                }),
                _,
            ) => SteerEvent::Written((&mut write.pending).await),
            (None, Some(requests)) => SteerEvent::Request(requests.recv().await),
            _ => std::future::pending().await,
        }
    }

    /// The driver's lane closed: no request comes.
    pub(crate) fn closed(&mut self) {
        self.requests = None;
    }

    /// The command ID the steer of `token` is written under in `turn`.
    pub(crate) fn id(turn: crate::TurnNumber, token: u64) -> String {
        format!("via-{}-steer-{token}", turn.get())
    }

    /// `request`, admitted, whose write `pending` was made under `id` and
    /// is not yet polled, so not yet queued; `withdraw` takes it back.
    /// Registered with the fence, which marks its write started; once the
    /// fence closed, it is withdrawn at once (`NotActive`), never queued.
    pub(crate) fn sent(
        &mut self,
        request: SteerRequest,
        id: String,
        (pending, withdraw): (PendingWrite, Withdraw),
    ) {
        let ticket = pending.ticket();
        let held = self.fence.hold(&withdraw, &ticket, &request.progress);
        self.open(
            request,
            id,
            Some(Write {
                pending,
                ticket,
                withdraw,
            }),
        );
        if !held {
            self.withdraw();
        }
    }

    fn open(&mut self, request: SteerRequest, id: String, write: Option<Write>) {
        let SteerRequest {
            text,
            token,
            reply,
            progress,
            permit,
            ..
        } = request;
        self.flight = Some(Flight {
            id,
            text,
            token,
            reply: Some(reply),
            progress,
            _permit: permit,
            stage: Stage::Sent,
            write,
            injected: false,
            answered: false,
        });
    }

    /// One more vendor message was decoded.
    pub(crate) fn record(&mut self) {
        self.seen = self.seen.saturating_add(1);
    }

    /// The abort is queued, with Wire's message count `received` at that
    /// instant: the open steer's write is withdrawn unless it started, and
    /// a later injection counts only from a message read by then.
    pub(crate) fn stopping(&mut self, received: u64) {
        self.cut.get_or_insert(received);
        self.withdraw();
    }

    /// The run settled (`agent_settled`): no steer is injected any more.
    /// An unstarted write is withdrawn (`NotActive`); one Pi injected is
    /// delivered; any other open steer is undelivered, its line finished
    /// whole if it started.
    pub(crate) fn settled(&mut self) {
        if self.withdraw() {
            return;
        }
        match self.open_flight().map(|flight| flight.injected) {
            Some(true) => self.resolve(Ok(())),
            Some(false) => self.resolve(Err(SteerRefused::NotWritten)),
            None => {}
        }
    }

    /// The turn failed and its connection closes: an unstarted write is
    /// withdrawn (`NotActive`).
    pub(crate) fn abandon(&mut self) {
        self.withdraw();
    }

    /// Withdraws the open steer's write; true when it was withdrawn before
    /// its first byte, which answers it `NotActive`. A started or answered
    /// write is left as it is.
    fn withdraw(&mut self) -> bool {
        let Some(flight) = self.flight.as_mut() else {
            return false;
        };
        let withdrawn = flight
            .write
            .as_ref()
            .is_some_and(|write| (write.withdraw)(write.ticket.clone()) == WriteState::Withdrawn);
        if withdrawn {
            // A queued write's share of Wire's budget is back at once, a
            // claimed one's once the writer processes the withdrawal. The
            // flight goes now all the same: every withdrawal is at the
            // turn's stop, settlement, failure or drop, or at a closed
            // fence, after which no steer is written.
            flight.write = None;
            self.resolve(Err(SteerRefused::NotActive));
        }
        withdrawn
    }

    /// The open steer, unless its answer was already given.
    fn open_flight(&mut self) -> Option<&mut Flight> {
        self.flight.as_mut().filter(|flight| !flight.answered)
    }

    /// The open steer's write answered. A flight answered meanwhile goes
    /// now. Nothing written is a definite outcome, and the turn is
    /// ending: the write was withdrawn, its first byte's deadline passed,
    /// or the writer closed, stopped or refused its queue at its end
    /// (`NotActive`). Wire's control budget never refuses it (review r3
    /// #4): Route writes the next steer only once the last one's write
    /// answered, and Wire returns a write's share before its answer, so at
    /// most one steer of at most [`STEER_LINE_MAX`] is in Wire beside at
    /// most one dialog cancellation, which together fit the budget (packet
    /// §2.3); capacity is refused before the write, at admission or by
    /// size (`OverCapacity`). A write that may have reached Pi in part is
    /// undelivered; one written whole waits for its injection, or is
    /// delivered now if Pi already injected it.
    pub(crate) fn written(&mut self, outcome: &Result<SendOutcome, WireError>) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        if flight.write.take().is_none() {
            return;
        }
        if flight.answered {
            self.flight = None;
        } else if let Some(answer) = write_answer(outcome, flight.injected) {
            self.resolve(answer);
        }
    }

    /// The steer command `id`'s reply: `queued` waits for the injection.
    /// Any other (refused, or `handled` by an input handler) before Pi
    /// listed it means Pi did not queue it: nothing was applied
    /// (`NotSteerable`). After Pi listed it, the steer is undelivered. A
    /// reply after the injection changes nothing.
    pub(crate) fn replied(&mut self, id: &str, queued: bool) {
        let Some(stage) = self
            .open_flight()
            .filter(|flight| flight.id == id && !flight.injected)
            .map(|flight| flight.stage)
        else {
            return;
        };
        match (queued, stage) {
            (true, _) => {}
            (false, Stage::Sent) => self.resolve(Err(SteerRefused::NotSteerable)),
            (false, Stage::Queued { .. } | Stage::Dequeued) => {
                self.resolve(Err(SteerRefused::NotWritten));
            }
        }
    }

    /// Pi's steering queue changed to `steering`. An entry Pi changed is
    /// answered undelivered once Pi took it out of the queue, so the lane
    /// goes on: what Pi injected is not the caller's text.
    pub(crate) fn queue(&mut self, steering: &[String]) {
        let Some(flight) = self.open_flight() else {
            return;
        };
        let listed = steering.contains(&flight.text);
        flight.stage = match flight.stage {
            Stage::Sent if listed => Stage::Queued { altered: false },
            Stage::Sent if !steering.is_empty() => Stage::Queued { altered: true },
            Stage::Queued { altered: false } if !listed => Stage::Dequeued,
            Stage::Queued { altered: true } if steering.is_empty() => {
                return self.resolve(Err(SteerRefused::NotWritten));
            }
            stage @ (Stage::Sent | Stage::Queued { .. } | Stage::Dequeued) => stage,
        };
    }

    /// A user message of `text` was read; `terminated` once the run's
    /// terminal was read. Once Pi dropped the open steer from its queue,
    /// this message decides it: its exact text, read before the terminal
    /// and from a message Pi wrote before VIA's abort was queued, is the
    /// steer's delivery, whose token is returned, marked acknowledged
    /// before its report goes on the hop. Otherwise (an aborting run
    /// dequeues it into history but never answers it, E19; or Pi injected
    /// other text) it is answered undelivered.
    pub(crate) fn user_message(&mut self, text: &[String], terminated: bool) -> Option<u64> {
        let after_cut = self.cut.is_some_and(|cut| self.seen > cut);
        let flight = self
            .open_flight()
            .filter(|flight| flight.stage == Stage::Dequeued && !flight.injected)?;
        if terminated || after_cut || text != std::slice::from_ref(&flight.text) {
            self.resolve(Err(SteerRefused::NotWritten));
            return None;
        }
        // Critical r5 #1: established before the report is handed over.
        flight.progress.mark_acknowledged();
        flight.injected = true;
        let token = flight.token;
        if flight.write.is_none() {
            self.resolve(Ok(()));
        }
        Some(token)
    }

    /// Answers the open steer, once: its caller has the answer now. The
    /// flight, with its control budget, goes now unless its write is
    /// pending; then it stays until the write answered ([`Self::written`]),
    /// and the lane takes no next request meanwhile.
    fn resolve(&mut self, answer: Result<(), SteerRefused>) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        if let Some(reply) = flight.reply.take() {
            // The steer caller went away: nobody waits for the answer.
            let _ = reply.send(answer);
        }
        flight.answered = true;
        if flight.write.is_none() {
            self.flight = None;
        }
    }

    /// Test builds: the open steer of `request`, its write already
    /// answered `Written`.
    #[cfg(test)]
    fn sent_whole(&mut self, request: SteerRequest, id: String) {
        self.open(request, id, None);
    }
}

/// C2 §2: an unstarted steer write never outlives its turn, whichever way
/// the turn's future ends.
impl Drop for Steering {
    fn drop(&mut self) {
        self.withdraw();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steer::{SteerAnswer, steer_lane};

    /// One admitted steer of `text` with `token`, as the route takes it,
    /// and the caller's answer.
    fn admitted(text: &str, token: u64) -> (SteerRequest, SteerAnswer, Steering) {
        let (sender, mut receiver) = steer_lane(str::len);
        let answer = sender.send(text.to_owned(), None, token).unwrap();
        let request = receiver.try_recv().unwrap();
        (
            request,
            answer,
            Steering::new(receiver, SteerFence::default()),
        )
    }

    fn texts(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_owned()).collect()
    }

    /// Packet §2.3 (E20): the queue listing the steer, then dropping it,
    /// then its user message is delivery; a user message of the same text
    /// read while it is still queued (the prompt's echo) is not.
    #[test]
    fn delivery_is_the_injection_after_the_queue_dropped_it() {
        let (request, mut answer, mut lane) = admitted("SAME", 7);
        lane.sent_whole(request, "via-1-steer-7".to_owned());
        assert!(!lane.has_event(), "no next request while one is open");
        assert_eq!(
            lane.user_message(&texts(&["SAME"]), false),
            None,
            "unqueued"
        );
        lane.queue(&texts(&["SAME"]));
        assert_eq!(
            lane.user_message(&texts(&["SAME"]), false),
            None,
            "the echo"
        );
        lane.replied("via-1-steer-7", true);
        lane.queue(&texts(&[]));
        assert!(
            answer.reply.try_recv().is_err(),
            "dequeued is not delivered"
        );
        assert_eq!(lane.user_message(&texts(&["SAME"]), false), Some(7));
        assert!(answer.acknowledged());
        assert_eq!(answer.reply.try_recv(), Ok(Ok(())));
        assert!(lane.has_event(), "the next request is taken");
    }

    /// A settled run, or other text, is not delivery.
    #[test]
    fn a_settled_run_or_other_text_is_not_delivery() {
        for (text, terminated) in [
            (&["S"][..], true),
            (&["other"][..], false),
            (&[][..], false),
        ] {
            let (request, mut answer, mut lane) = admitted("S", 1);
            lane.sent_whole(request, "via-1-steer-1".to_owned());
            lane.queue(&texts(&["S"]));
            lane.queue(&texts(&[]));
            assert_eq!(lane.user_message(&texts(text), terminated), None);
            assert!(!answer.acknowledged());
            assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
        }
    }

    /// Review r1 #2: messages Wire had read when the abort was queued were
    /// written by Pi before it, so their injection is delivery (the
    /// evidence before the cancel); one past the cut may follow Pi's
    /// taking the abort (E19), so it is not.
    #[test]
    fn the_abort_cut_parts_evidence_before_it_from_evidence_after() {
        for (received, delivered) in [(3, true), (2, false)] {
            let (request, mut answer, mut lane) = admitted("S", 1);
            lane.sent_whole(request, "via-1-steer-1".to_owned());
            // Wire had read `received` messages when the abort was queued;
            // Route had decoded none of them.
            lane.stopping(received);
            for queue in [&["S"][..], &[][..]] {
                lane.record();
                lane.queue(&texts(queue));
            }
            lane.record();
            let token = lane.user_message(&texts(&["S"]), false);
            assert_eq!(token.is_some(), delivered, "cut at {received}");
            assert_eq!(answer.acknowledged(), delivered);
            let expected = if delivered {
                Ok(())
            } else {
                Err(SteerRefused::NotWritten)
            };
            assert_eq!(answer.reply.try_recv(), Ok(expected));
        }
    }

    /// Review r1 #5: a reply other than `queued` before Pi listed the steer
    /// means Pi did not queue it (`NotSteerable`); after Pi listed it, the
    /// steer is undelivered; another command's reply changes nothing.
    #[test]
    fn a_refused_reply_is_not_steerable_unless_pi_listed_it() {
        let (request, mut answer, mut lane) = admitted("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.replied("via-1-steer-2", false);
        assert!(answer.reply.try_recv().is_err(), "another command's reply");
        lane.replied("via-1-steer-1", false);
        assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotSteerable)));
        let (request, mut answer, mut lane) = admitted("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.queue(&texts(&["S"]));
        lane.replied("via-1-steer-1", false);
        assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
    }

    /// Review r1 #3: an entry Pi changed never leaves the steer open: it
    /// is undelivered once Pi took it out of its queue, and the next
    /// request is taken.
    #[test]
    fn an_entry_pi_changed_is_undelivered_once_dequeued() {
        let (request, mut answer, mut lane) = admitted("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.queue(&texts(&["S, expanded"]));
        assert!(answer.reply.try_recv().is_err(), "still queued");
        lane.queue(&texts(&[]));
        assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
        assert!(lane.has_event(), "the next request is taken");
        assert_eq!(lane.user_message(&texts(&["S, expanded"]), false), None);
    }

    /// The run settling answers an open steer: delivered once Pi injected
    /// it, else undelivered.
    #[test]
    fn settlement_answers_the_open_steer() {
        let (request, mut answer, mut lane) = admitted("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.queue(&texts(&["S"]));
        lane.settled();
        assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
        assert!(!lane.has_event() || lane.flight.is_none());
    }

    /// Review r2 #4: a write Wire answered with nothing written means the
    /// turn is ending (withdrawn, expired, or the writer closed or stopped):
    /// `no_active_turn`, never capacity. Capacity is refused before any
    /// write: by the lane's admission, or by size.
    #[test]
    fn nothing_written_is_the_turn_ending_and_capacity_is_refused_first() {
        for injected in [false, true] {
            assert_eq!(
                write_answer(&Ok(SendOutcome::NotWritten), injected),
                Some(Err(SteerRefused::NotActive))
            );
            assert_eq!(
                write_answer(&Ok(SendOutcome::Indeterminate), injected),
                Some(Err(SteerRefused::NotWritten))
            );
        }
        assert_eq!(write_answer(&Ok(SendOutcome::Written), false), None);
        assert_eq!(write_answer(&Ok(SendOutcome::Written), true), Some(Ok(())));
        let long = "x".repeat(STEER_LINE_MAX);
        assert_eq!(
            refusal(true, None, "via-1-prompt", &long),
            Some(SteerRefused::OverCapacity)
        );
        let (sender, _receiver) = crate::steer::steer_lane(str::len);
        let commands = u64::try_from(crate::steer::CONTROL_COMMANDS).unwrap();
        let answers: Vec<_> = (0..commands)
            .map(|token| sender.send("x".to_owned(), None, token).unwrap())
            .collect();
        assert_eq!(
            sender.send("x".to_owned(), None, 99).err(),
            Some(SteerRefused::OverCapacity)
        );
        drop(answers);
    }

    /// C2 `SteerInput`: a request is refused unless the run is on and
    /// steerable, and when it names another vendor turn; review r1 #3, #4:
    /// text Pi expands is not steerable, and a line past the room a dialog
    /// cancellation needs is over capacity, nothing written.
    #[test]
    fn refusals_before_anything_is_written() {
        let running = "via-1-prompt";
        assert_eq!(
            refusal(false, None, running, "S"),
            Some(SteerRefused::NotActive)
        );
        assert_eq!(
            refusal(false, Some("via-2-prompt"), running, "S"),
            Some(SteerRefused::NotActive)
        );
        assert_eq!(
            refusal(true, Some("via-2-prompt"), running, "S"),
            Some(SteerRefused::TurnMismatch)
        );
        assert_eq!(refusal(true, Some(running), running, "S"), None);
        assert_eq!(refusal(true, None, running, "S"), None);
        for expanded in ["/skill:review", "  /skill:review the docs"] {
            assert_eq!(
                refusal(true, None, running, expanded),
                Some(SteerRefused::NotSteerable),
                "{expanded}"
            );
        }
        assert_eq!(refusal(true, None, running, "use /skill:review"), None);
        let fits = "x".repeat(STEER_LINE_MAX - steer_line_len(""));
        assert_eq!(refusal(true, None, running, &fits), None);
        assert_eq!(
            refusal(true, None, running, &format!("{fits}x")),
            Some(SteerRefused::OverCapacity)
        );
    }

    /// The turn's end drops an open steer unanswered: the caller learns it
    /// was written but not acknowledged.
    #[test]
    fn an_open_steer_dropped_with_the_turn_is_unanswered() {
        let (request, mut answer, mut lane) = admitted("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.queue(&texts(&["S"]));
        drop(lane);
        assert!(answer.reply.try_recv().is_err());
        assert!(!answer.acknowledged());
    }

    /// Review r3 #4, A, B over real Wire writes (Wire's test pipes): the
    /// fence's and the held answer's edges.
    #[cfg(any(feature = "test-support", feature = "test-failpoints"))]
    mod wire {
        use std::time::Duration;

        use tokio::io::DuplexStream;
        use via_wire::testing::{TestInput, pipes};
        use via_wire::{Deadline, OutboundMessage, WireMessages};

        use super::super::super::messages::steer;
        use super::*;
        use crate::codex::testing::Scratch;

        /// A connection whose stdin holds `stdin_buffer` bytes the vendor
        /// never reads, with the vendor's ends kept open.
        struct Pipes {
            input: Arc<TestInput>,
            _messages: WireMessages,
            _ends: (DuplexStream, DuplexStream),
            _scratch: Scratch,
        }

        fn open(stdin_buffer: usize) -> Pipes {
            let (vendor_out, stdout) = tokio::io::duplex(1 << 16);
            let (stdin, vendor_in) = tokio::io::duplex(stdin_buffer);
            let scratch = Scratch::new();
            let pipes = pipes(stdout, stdin, scratch.path().to_path_buf());
            Pipes {
                input: Arc::new(pipes.input),
                _messages: pipes.messages,
                _ends: (vendor_out, vendor_in),
                _scratch: scratch,
            }
        }

        /// Steer request `token`'s write on `pipes`, by `deadline`, with
        /// its withdrawal.
        fn write(pipes: &Pipes, token: u64, deadline: Deadline) -> (PendingWrite, Withdraw) {
            let line = steer(&format!("via-1-steer-{token}"), "S");
            let pending = pipes.input.write(OutboundMessage::Control(line), deadline);
            let input = Arc::clone(&pipes.input);
            (pending, Arc::new(move |ticket| input.withdraw(ticket)))
        }

        fn far() -> Deadline {
            Deadline::at(tokio::time::Instant::now() + Duration::from_secs(60))
        }

        /// A steer of `token` admitted on a lane fenced by `fence`.
        fn admitted_on(fence: SteerFence, token: u64) -> (SteerRequest, SteerAnswer, Steering) {
            let (sender, mut receiver) = steer_lane(str::len);
            let answer = sender.send("S".to_owned(), None, token).unwrap();
            let request = receiver.try_recv().unwrap();
            (request, answer, Steering::new(receiver, fence))
        }

        /// The lane's pending write answers; Route does not process it.
        async fn answered(lane: &mut Steering) -> Result<SendOutcome, WireError> {
            let event = tokio::time::timeout(Duration::from_secs(5), lane.event())
                .await
                .expect("the write answers");
            match event {
                SteerEvent::Written(outcome) => outcome,
                SteerEvent::Request(_) => panic!("a request, not the write"),
            }
        }

        /// Review r3 A: the parent's drop before the write is registered.
        /// The request is never marked written, the write is never queued,
        /// and the caller learns nothing was written. Registered first,
        /// the drop withdraws it and clears the mark.
        #[tokio::test]
        async fn a_drop_before_registration_leaves_nothing_written() {
            let pipes = open(1 << 16);
            let (owner, fence) = steer_fence();
            let (request, mut answer, mut lane) = admitted_on(fence, 1);
            drop(owner);
            let (pending, withdraw) = write(&pipes, 1, far());
            let ticket = pending.ticket();
            lane.sent(request, "via-1-steer-1".to_owned(), (pending, withdraw));
            assert!(!answer.write_started());
            assert_eq!(ticket.state(), WriteState::Withdrawn);
            assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotActive)));

            let (owner, fence) = steer_fence();
            let (request, answer, mut lane) = admitted_on(fence, 2);
            let (pending, withdraw) = write(&pipes, 2, far());
            let ticket = pending.ticket();
            lane.sent(request, "via-1-steer-2".to_owned(), (pending, withdraw));
            assert!(answer.write_started());
            drop(owner);
            assert_eq!(ticket.state(), WriteState::Withdrawn);
            assert!(!answer.write_started());
        }

        /// Review r3 B: a write answered with nothing written (its first
        /// byte's deadline passed, or the writer ended) whose answer Route
        /// has not taken when the parent drops: the caller learns nothing
        /// was written.
        #[tokio::test]
        async fn a_drop_after_an_unwritten_answer_clears_the_mark() {
            // Expired: its deadline passed before the writer claimed it.
            let pipes = open(1 << 16);
            let (owner, fence) = steer_fence();
            let (request, answer, mut lane) = admitted_on(fence, 1);
            let past = Deadline::at(tokio::time::Instant::now());
            let (pending, withdraw) = write(&pipes, 1, past);
            let ticket = pending.ticket();
            lane.sent(request, "via-1-steer-1".to_owned(), (pending, withdraw));
            let outcome = answered(&mut lane).await;
            assert!(
                matches!(outcome, Ok(SendOutcome::NotWritten)),
                "{outcome:?}"
            );
            assert_eq!(ticket.state(), WriteState::Expired);
            assert!(answer.write_started());
            drop(owner);
            assert!(!answer.write_started());

            // The writer ended: its input was closed first.
            let pipes = open(1 << 16);
            pipes.input.close_input(far()).await.unwrap();
            let (owner, fence) = steer_fence();
            let (request, answer, mut lane) = admitted_on(fence, 2);
            let (pending, withdraw) = write(&pipes, 2, far());
            let ticket = pending.ticket();
            lane.sent(request, "via-1-steer-2".to_owned(), (pending, withdraw));
            let outcome = answered(&mut lane).await;
            assert!(
                matches!(outcome, Ok(SendOutcome::NotWritten)),
                "{outcome:?}"
            );
            assert_eq!(ticket.state(), WriteState::Done(SendOutcome::NotWritten));
            assert!(answer.write_started());
            drop(owner);
            assert!(!answer.write_started());
        }

        /// Review r3 #4, r4: a steer refused while its write is pending is
        /// answered at once, but keeps its flight, so the lane takes no
        /// next request, until the write answered and its share of Wire's
        /// budget is back.
        #[tokio::test]
        async fn a_refused_steer_holds_the_lane_until_its_write_answered() {
            let pipes = open(1 << 16);
            let (_owner, fence) = steer_fence();
            let (sender, mut receiver) = steer_lane(str::len);
            let mut answer = sender.send("S".to_owned(), None, 1).unwrap();
            let request = receiver.try_recv().unwrap();
            let _next = sender.send("S".to_owned(), None, 2).unwrap();
            let mut lane = Steering::new(receiver, fence);
            let (pending, withdraw) = write(&pipes, 1, far());
            lane.sent(request, "via-1-steer-1".to_owned(), (pending, withdraw));
            lane.replied("via-1-steer-1", false);
            assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotSteerable)));
            // The write answers first, not the next request.
            let outcome = answered(&mut lane).await;
            assert!(matches!(outcome, Ok(SendOutcome::Written)), "{outcome:?}");
            lane.written(&outcome);
            assert!(lane.flight.is_none(), "retired once its write answered");
            assert!(matches!(lane.event().await, SteerEvent::Request(Some(_))));
        }

        /// Review r4: Wire wrote the steer and Route decoded Pi's refusal,
        /// but the turn ends (force, failure or `run_turn`'s drop) before
        /// Route processes the write's answer: the caller still learns
        /// `not_steerable`, whatever ends the turn.
        #[tokio::test]
        async fn a_refusal_decoded_before_the_turn_ends_reaches_the_caller() {
            for parent_drop in [false, true] {
                let pipes = open(1 << 16);
                let (owner, fence) = steer_fence();
                let (request, mut answer, mut lane) = admitted_on(fence, 1);
                let (pending, withdraw) = write(&pipes, 1, far());
                lane.sent(request, "via-1-steer-1".to_owned(), (pending, withdraw));
                // Written whole; Route has not taken the answer.
                let outcome = answered(&mut lane).await;
                assert!(matches!(outcome, Ok(SendOutcome::Written)), "{outcome:?}");
                lane.replied("via-1-steer-1", false);
                if parent_drop {
                    drop(owner);
                    lane.abandon();
                } else {
                    lane.abandon();
                    drop(lane);
                    drop(owner);
                }
                assert!(answer.write_started(), "it was written");
                assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotSteerable)));
            }
        }
    }
}
