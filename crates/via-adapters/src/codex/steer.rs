//! A Codex turn's steers (packet §3 Steer, via-gaz; C2 §2 `SteerInput`).
//!
//! The vendor's `turn/steer` reply only says the input was queued into the
//! running turn; Codex takes it at the turn's next step and records it then
//! as a `userMessage` item whose `clientId` is the steer's client message
//! ID. That item is the delivery: the consumer, which reads it in its
//! turn's decode order, marks the input acknowledged and emits its
//! `steer.delivered` under the turn's seal. The driver's wait writes each
//! admitted input and reads its write and reply; it answers the caller
//! once the reply and the record are both in, or with the vendor's
//! refusal. Whatever is unanswered when the turn ends is answered by the
//! driver's generic steer path from the input's marks, so a steer never
//! outlives its turn.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use tokio::sync::{Notify, mpsc, oneshot};
use via_routes::codex::{
    Connection, Response, SteerAck, SteerFlight, TurnSteerResult, WriteBounds, result,
    steer_refusal,
};
use via_routes::{SendOutcome, SteerRefused, SteerRequest};

use crate::driver::SteerEmissions;

/// One turn's booked steer inputs, shared by its driver and its consumer:
/// by client message ID, each input's token, its acknowledgement and
/// whether the vendor recorded it.
pub(crate) struct Steers {
    emissions: Arc<SteerEmissions>,
    book: Mutex<HashMap<String, Booked>>,
    /// Wakes the driver's wait once an input was recorded.
    recorded: Notify,
}

struct Booked {
    token: u64,
    ack: SteerAck,
    recorded: bool,
}

impl Steers {
    /// The steers of a turn whose callers wait on `emissions`.
    pub(crate) fn new(emissions: Arc<SteerEmissions>) -> Arc<Self> {
        Arc::new(Self {
            emissions,
            book: Mutex::new(HashMap::new()),
            recorded: Notify::new(),
        })
    }

    /// Never held across an await; a poisoned book is still consistent.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Booked>> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The consumer: the vendor recorded the input `client` in the turn.
    /// Its first record marks it acknowledged and gives its token, for its
    /// `steer.delivered`; an input no longer booked (answered, or its turn
    /// ended) gives nothing.
    pub(crate) fn recorded(&self, client: &str) -> Option<u64> {
        let token = {
            let mut book = self.lock();
            let booked = book.get_mut(client).filter(|booked| !booked.recorded)?;
            booked.recorded = true;
            booked.ack.acknowledged();
            booked.token
        };
        self.recorded.notify_one();
        Some(token)
    }

    /// The consumer: whether the `steer.delivered` of `token` is on the
    /// session channel. Called in the turn's seal section, so the turn's
    /// end answers the caller only after it.
    pub(crate) fn emitted(&self, token: u64, emitted: bool) {
        self.emissions.answer(token, emitted);
    }

    fn book(&self, client: &str, token: u64, ack: SteerAck) {
        self.lock().insert(
            client.to_owned(),
            Booked {
                token,
                ack,
                recorded: false,
            },
        );
    }

    fn is_recorded(&self, client: &str) -> bool {
        self.lock()
            .get(client)
            .is_some_and(|booked| booked.recorded)
    }

    /// The input `client` is answered or its turn ended: a later record
    /// delivers nothing.
    fn forget(&self, client: &str) {
        self.lock().remove(client);
    }
}

/// One written input and what its wait has read of it.
struct Flight {
    steer: SteerFlight,
    /// Wire answered its write.
    written: bool,
    /// Its reply was read: whether it queued the input into the turn.
    queued: Option<bool>,
}

/// One event of a turn's steer lane.
pub(super) enum SteerEvent {
    /// An admitted input, to write or refuse.
    Request(SteerRequest),
    /// What the wait of the written input at this index read.
    Read(usize, Read),
    /// The vendor recorded an input.
    Recorded,
}

/// What a flight's wait read.
pub(super) enum Read {
    /// Wire's answer to its write; closed when the connection ended first.
    Written(Result<SendOutcome, oneshot::error::RecvError>),
    /// Its paired reply; closed when the connection ended first or the
    /// write was never made.
    Replied(Result<Response, oneshot::error::RecvError>),
}

/// The running turn's steer lane on the driver's side: the receiver of
/// its admitted inputs and the inputs written, until each is answered or
/// the turn's wait ends.
pub(super) struct Steering {
    pub(super) steers: Arc<Steers>,
    receiver: Option<mpsc::Receiver<SteerRequest>>,
    flights: Vec<Flight>,
}

impl Steering {
    /// The lane of a turn: `receiver` takes what the driver admits.
    pub(super) fn new(steers: Arc<Steers>, receiver: mpsc::Receiver<SteerRequest>) -> Self {
        Self {
            steers,
            receiver: Some(receiver),
            flights: Vec::new(),
        }
    }

    /// Writes `request` as `turn/steer` into `turn` of `thread` on
    /// `connection` under `client` and `bounds`, booked first under
    /// `client`, so the vendor's record of it always finds it.
    pub(super) fn write(
        &mut self,
        request: SteerRequest,
        (connection, thread, turn): (&Connection, &str, &str),
        (client, bounds): (String, WriteBounds),
    ) {
        let token = request.token;
        let steers = Arc::clone(&self.steers);
        let written =
            connection.turn_steer(request, (thread, turn), (client.clone(), bounds), |ack| {
                steers.book(&client, token, ack);
            });
        match written {
            Some(steer) => self.flights.push(Flight {
                steer,
                written: false,
                queued: None,
            }),
            None => self.steers.forget(&client),
        }
    }

    /// The lane's next event: an input was recorded, an input was
    /// admitted, or a written input's wait read something. Pending while
    /// none comes; cancel-safe (nothing is taken until it is returned).
    pub(super) async fn next(&mut self) -> SteerEvent {
        let steers = Arc::clone(&self.steers);
        let recorded = steers.recorded.notified();
        tokio::pin!(recorded);
        poll_fn(|cx| {
            if recorded.as_mut().poll(cx).is_ready() {
                return Poll::Ready(SteerEvent::Recorded);
            }
            if let Some(receiver) = self.receiver.as_mut() {
                match receiver.poll_recv(cx) {
                    Poll::Ready(Some(request)) => return Poll::Ready(SteerEvent::Request(request)),
                    // Its sender went with the turn's driver-side lanes.
                    Poll::Ready(None) => self.receiver = None,
                    Poll::Pending => {}
                }
            }
            for (index, flight) in self.flights.iter_mut().enumerate() {
                if !flight.written
                    && let Poll::Ready(outcome) = Pin::new(&mut flight.steer.written).poll(cx)
                {
                    flight.written = true;
                    return Poll::Ready(SteerEvent::Read(index, Read::Written(outcome)));
                }
                if flight.queued.is_none()
                    && let Poll::Ready(reply) = Pin::new(&mut flight.steer.reply).poll(cx)
                {
                    flight.queued = Some(false);
                    return Poll::Ready(SteerEvent::Read(index, Read::Replied(reply)));
                }
            }
            Poll::Pending
        })
        .await
    }

    /// Wire answered flight `index`'s write (`None`: its answer was lost):
    /// one never written is
    /// `NotActive` (nothing reached the vendor; the turn is past its
    /// start bound or its connection closing); one that may have been
    /// written in part, or whose answer was lost, is uncertain unless the
    /// vendor already recorded it.
    pub(super) fn written(&mut self, index: usize, outcome: Option<SendOutcome>) {
        match outcome {
            Some(SendOutcome::Written) => {}
            Some(SendOutcome::NotWritten) => self.resolve(index, Err(SteerRefused::NotActive)),
            Some(SendOutcome::Indeterminate) | None => self.unknown(index),
        }
    }

    /// Flight `index`'s reply, the turn `accepted`: a reply naming the
    /// turn queued the input, which is delivered once recorded too; a
    /// vendor refusal answers it unless it was recorded (then it is
    /// delivered); a reply naming another turn is the generation's
    /// `protocol` failure (`contradicted`), the input uncertain. Whether
    /// the reply contradicted the precondition.
    #[must_use]
    pub(super) fn replied(
        &mut self,
        index: usize,
        reply: Result<Response, oneshot::error::RecvError>,
        accepted: &str,
    ) -> bool {
        let Some(flight) = self.flights.get_mut(index) else {
            return false;
        };
        let recorded = self.steers.is_recorded(&flight.steer.client);
        let Ok(response) = reply else {
            self.unknown(index);
            return false;
        };
        match response.outcome {
            Ok(raw) => match result::<TurnSteerResult>(&raw) {
                Ok(steered) if steered.turn_id == accepted => {
                    flight.queued = Some(true);
                    if recorded {
                        self.resolve(index, Ok(()));
                    }
                    false
                }
                Ok(_) | Err(_) => {
                    self.resolve(index, Err(SteerRefused::NotWritten));
                    true
                }
            },
            Err(_) if recorded => {
                self.resolve(index, Ok(()));
                false
            }
            Err(error) => {
                self.resolve(index, Err(steer_refusal(&error)));
                false
            }
        }
    }

    /// An input was recorded: each one queued and recorded is delivered.
    pub(super) fn on_recorded(&mut self) {
        while let Some(index) = self.flights.iter().position(|flight| {
            flight.queued == Some(true) && self.steers.is_recorded(&flight.steer.client)
        }) {
            self.resolve(index, Ok(()));
        }
    }

    /// The input's outcome is unknown: delivered if the vendor recorded it,
    /// else uncertain.
    fn unknown(&mut self, index: usize) {
        let recorded = self
            .flights
            .get(index)
            .is_some_and(|flight| self.steers.is_recorded(&flight.steer.client));
        let answer = if recorded {
            Ok(())
        } else {
            Err(SteerRefused::NotWritten)
        };
        self.resolve(index, answer);
    }

    /// Answers flight `index` and drops it: it is forgotten first, so a
    /// later record of it delivers nothing.
    fn resolve(&mut self, index: usize, answer: Result<(), SteerRefused>) {
        if index >= self.flights.len() {
            return;
        }
        let mut flight = self.flights.swap_remove(index);
        self.steers.forget(&flight.steer.client);
        flight.steer.answer(answer);
    }
}

impl Drop for Steering {
    /// The turn's wait ended: each input still unanswered is forgotten
    /// before its caller's answer drops, so the caller reads the input's
    /// marks as they stand (acknowledged by a record or not).
    fn drop(&mut self) {
        for flight in self.flights.drain(..) {
            self.steers.forget(&flight.steer.client);
            drop(flight);
        }
    }
}
