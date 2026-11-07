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

use std::sync::Arc;

use tokio::sync::{mpsc, oneshot};
use via_wire::{PendingWrite, WireError};

use crate::SendOutcome;
use crate::steer::{ControlPermit, SteerProgress, SteerRefused, SteerRequest};

/// Where VIA's steer stands in Pi's queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stage {
    /// Written, or being written; no `queue_update` listed it yet.
    Sent,
    /// A `queue_update` listed it.
    Queued,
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
    reply: oneshot::Sender<Result<(), SteerRefused>>,
    progress: Arc<SteerProgress>,
    /// Its share of the control budget, returned with it.
    _permit: ControlPermit,
    stage: Stage,
    /// Its write, until that answers.
    write: Option<PendingWrite>,
    /// Pi injected it into the run (its report is on the hop); it is
    /// answered once its write is confirmed too.
    injected: bool,
}

/// An event of the steer lane.
pub(crate) enum SteerEvent {
    /// A steer request, or `None` once the driver's lane closed.
    Request(Option<SteerRequest>),
    /// The pending steer write answered.
    Written(Result<SendOutcome, WireError>),
}

/// The turn's steer lane on Route's side. Dropped with the turn, it
/// answers nothing: an open steer's reply is dropped, so the driver tells
/// one Pi may have from one never written (C2 `SteerError`).
pub(crate) struct Steering {
    requests: Option<mpsc::Receiver<SteerRequest>>,
    flight: Option<Flight>,
}

/// Why a steer request is refused before anything is written: `NotActive`
/// unless the run is on and steerable (`steerable`: the prompt's `started`
/// reply was read, no `agent_settled`, no abort sent, no stall); else
/// `TurnMismatch` when it names a vendor turn other than `running`.
pub(crate) fn refusal(
    steerable: bool,
    expected: Option<&str>,
    running: &str,
) -> Option<SteerRefused> {
    if !steerable {
        Some(SteerRefused::NotActive)
    } else if expected.is_some_and(|expected| expected != running) {
        Some(SteerRefused::TurnMismatch)
    } else {
        None
    }
}

impl Steering {
    /// The lane over the driver's `requests`.
    pub(crate) fn new(requests: mpsc::Receiver<SteerRequest>) -> Self {
        Self {
            requests: Some(requests),
            flight: None,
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
            ) => SteerEvent::Written(write.await),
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

    /// `request`, admitted, whose write `write` started under `id`.
    pub(crate) fn sent(&mut self, request: SteerRequest, id: String, write: PendingWrite) {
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
            reply,
            progress,
            _permit: permit,
            stage: Stage::Sent,
            write: Some(write),
            injected: false,
        });
    }

    /// The open steer's write answered: one not written whole is answered
    /// at once; one Pi already injected is delivered now.
    pub(crate) fn written(&mut self, outcome: &Result<SendOutcome, WireError>) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        flight.write = None;
        if !matches!(outcome, Ok(SendOutcome::Written)) {
            self.resolve(Err(SteerRefused::NotWritten));
        } else if flight.injected {
            self.resolve(Ok(()));
        }
    }

    /// The steer command `id`'s reply: `queued` waits for the injection;
    /// any other (refused, or `handled` by an input handler) never reached
    /// the run as VIA knows it, so the steer is answered undelivered. A
    /// reply after the injection changes nothing.
    pub(crate) fn replied(&mut self, id: &str, queued: bool) {
        let open = self
            .flight
            .as_ref()
            .is_some_and(|flight| flight.id == id && !flight.injected);
        if open && !queued {
            self.resolve(Err(SteerRefused::NotWritten));
        }
    }

    /// Pi's steering queue changed to `steering`.
    pub(crate) fn queue(&mut self, steering: &[String]) {
        let Some(flight) = self.flight.as_mut() else {
            return;
        };
        let listed = steering.contains(&flight.text);
        flight.stage = match (flight.stage, listed) {
            (Stage::Sent, true) => Stage::Queued,
            (Stage::Queued, false) => Stage::Dequeued,
            (stage, _) => stage,
        };
    }

    /// A user message of `text` was read; `closed` when the turn no longer
    /// takes input (the terminal read, an abort sent, a stall). Once Pi
    /// dropped the open steer from its queue, this message decides it: its
    /// exact text in an open run is the steer's delivery, whose token is
    /// returned, marked acknowledged before its report goes on the hop.
    /// Otherwise (an aborting run dequeues it into history but never
    /// answers it, E19; or Pi injected other text, such as an expanded
    /// skill) it is answered undelivered.
    pub(crate) fn user_message(&mut self, text: &[String], closed: bool) -> Option<u64> {
        let flight = self
            .flight
            .as_mut()
            .filter(|flight| flight.stage == Stage::Dequeued && !flight.injected)?;
        if closed || text != std::slice::from_ref(&flight.text) {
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

    /// Answers the open steer and returns its control budget.
    fn resolve(&mut self, answer: Result<(), SteerRefused>) {
        if let Some(flight) = self.flight.take() {
            // The steer caller went away: nobody waits for the answer.
            let _ = flight.reply.send(answer);
        }
    }

    /// Test builds: the open steer of `request`, its write already
    /// answered `Written`.
    #[cfg(test)]
    fn sent_whole(&mut self, request: SteerRequest, id: String) {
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
            reply,
            progress,
            _permit: permit,
            stage: Stage::Sent,
            write: None,
            injected: false,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steer::{SteerAnswer, steer_lane};

    /// One admitted steer of `text` with `token`, as the route takes it,
    /// and the caller's answer.
    fn request(text: &str, token: u64) -> (SteerRequest, SteerAnswer, Steering) {
        let (sender, mut receiver) = steer_lane(str::len);
        let answer = sender.send(text.to_owned(), None, token).unwrap();
        let request = receiver.try_recv().unwrap();
        (request, answer, Steering::new(receiver))
    }

    fn texts(texts: &[&str]) -> Vec<String> {
        texts.iter().map(|text| (*text).to_owned()).collect()
    }

    /// Packet §2.3 (E20): the queue listing the steer, then dropping it,
    /// then its user message is delivery; a user message of the same text
    /// read while it is still queued (the prompt's echo) is not.
    #[test]
    fn delivery_is_the_injection_after_the_queue_dropped_it() {
        let (request, mut answer, mut lane) = request("SAME", 7);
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

    /// E19: a steer an aborting run dequeues is never delivered; nor is one
    /// whose injection carries other text, nor one Pi did not queue.
    #[test]
    fn a_closed_run_or_other_text_is_not_delivery() {
        for (text, closed) in [
            (&["S"][..], true),
            (&["other"][..], false),
            (&[][..], false),
        ] {
            let (request, mut answer, mut lane) = request("S", 1);
            lane.sent_whole(request, "via-1-steer-1".to_owned());
            lane.queue(&texts(&["S"]));
            lane.queue(&texts(&[]));
            assert_eq!(lane.user_message(&texts(text), closed), None);
            assert!(!answer.acknowledged());
            assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
        }
        // A refused or `handled` reply: never queued as VIA knows it.
        let (request, mut answer, mut lane) = request("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.replied("via-1-steer-2", false);
        assert!(answer.reply.try_recv().is_err(), "another command's reply");
        lane.replied("via-1-steer-1", false);
        assert_eq!(answer.reply.try_recv(), Ok(Err(SteerRefused::NotWritten)));
    }

    /// C2 `SteerInput`: a request is refused unless the run is on and
    /// steerable, and when it names another vendor turn.
    #[test]
    fn refusals_before_anything_is_written() {
        let running = "via-1-prompt";
        assert_eq!(refusal(false, None, running), Some(SteerRefused::NotActive));
        assert_eq!(
            refusal(false, Some("via-2-prompt"), running),
            Some(SteerRefused::NotActive)
        );
        assert_eq!(
            refusal(true, Some("via-2-prompt"), running),
            Some(SteerRefused::TurnMismatch)
        );
        assert_eq!(refusal(true, Some(running), running), None);
        assert_eq!(refusal(true, None, running), None);
    }

    /// The turn's end drops an open steer unanswered: the caller learns it
    /// was written but not acknowledged.
    #[test]
    fn an_open_steer_dropped_with_the_turn_is_unanswered() {
        let (request, mut answer, mut lane) = request("S", 1);
        lane.sent_whole(request, "via-1-steer-1".to_owned());
        lane.queue(&texts(&["S"]));
        drop(lane);
        assert!(answer.reply.try_recv().is_err());
        assert!(!answer.acknowledged());
    }
}
