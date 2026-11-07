//! A Codex turn's steers (packet §3 Steer, via-gaz; C2 §2 `SteerInput`).
//!
//! The vendor's `turn/steer` reply only says the input was queued into the
//! running turn; Codex takes it at the turn's next step and records it then
//! as a `userMessage` item whose `clientId` is the steer's client message
//! ID. An input is delivered only with both facts in hand, whichever comes
//! first: a reply naming the running turn, and that item. The driver's
//! wait writes each admitted input among the turn's writes (withdrawn with
//! them when the turn ends) and reads its write and reply; the consumer
//! reads the item in its turn's decode order and, once the valid reply is
//! in too, marks the input acknowledged and emits its `steer.delivered`
//! under the turn's seal. A reply that is no valid one (another turn's,
//! malformed, an error, or none) never delivers the input, item or not.
//! Whatever is unanswered when the turn ends is answered by the driver's
//! generic steer path from the input's marks, so a steer never outlives
//! its turn.

use std::collections::HashMap;
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use serde_json::value::RawValue;
use tokio::sync::{Notify, mpsc, oneshot};
use via_routes::codex::{
    Connection, RequestId, Response, SteerAck, SteerFlight, TurnSteerResult, TurnWrites,
    WriteBounds, WriteCanceller, result, steer_refusal,
};
use via_routes::{SendOutcome, SteerRefused, SteerRequest};

use crate::driver::SteerEmissions;

/// One turn's booked steer inputs, shared by its driver and its consumer:
/// by client message ID, each input's token, its acknowledgement, whether
/// the vendor recorded it and what its reply said.
pub(crate) struct Steers {
    emissions: Arc<SteerEmissions>,
    book: Mutex<HashMap<String, Booked>>,
    /// Wakes the driver's wait once an input was recorded.
    recorded: Notify,
    /// Wakes a consumer waiting for a recorded input's reply: a reply was
    /// judged, or an input was answered and forgotten.
    changed: Notify,
}

struct Booked {
    token: u64,
    ack: SteerAck,
    recorded: bool,
    /// The reply: `None` until read, then whether it validly queued the
    /// input into the running turn.
    reply: Option<bool>,
    /// The driver answered the input delivered.
    settled: bool,
    /// The consumer said whether its `steer.delivered` went out.
    emitted: bool,
}

/// What the consumer read of a recorded input's reply (via-gaz two-fact
/// rule).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Replied {
    /// Not read yet.
    Pending,
    /// A valid reply: the input is delivered.
    Valid,
    /// No valid reply will deliver it: an invalid one, or the input was
    /// answered or its turn ended.
    Never,
}

impl Replied {
    fn of(reply: Option<bool>) -> Self {
        match reply {
            None => Self::Pending,
            Some(true) => Self::Valid,
            Some(false) => Self::Never,
        }
    }
}

impl Steers {
    /// The steers of a turn whose callers wait on `emissions`.
    pub(crate) fn new(emissions: Arc<SteerEmissions>) -> Arc<Self> {
        let steers = Arc::new(Self {
            emissions,
            book: Mutex::new(HashMap::new()),
            recorded: Notify::new(),
            changed: Notify::new(),
        });
        #[cfg(test)]
        LATEST.with(|latest| *latest.borrow_mut() = Arc::downgrade(&steers));
        steers
    }

    /// Never held across an await; a poisoned book is still consistent.
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Booked>> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The consumer: the vendor recorded the input `client` in the turn.
    /// Its first record gives its token and what is known of its reply,
    /// and acknowledges it if the valid reply is already in; an input no
    /// longer booked (refused, or its turn ended) or recorded before gives
    /// nothing.
    pub(crate) fn recorded(&self, client: &str) -> Option<(u64, Replied)> {
        let recorded = {
            let mut book = self.lock();
            let booked = book.get_mut(client).filter(|booked| !booked.recorded)?;
            booked.recorded = true;
            if booked.reply == Some(true) {
                booked.ack.acknowledged();
            }
            (booked.token, Replied::of(booked.reply))
        };
        self.recorded.notify_one();
        Some(recorded)
    }

    /// The consumer: what is known of recorded input `client`'s reply.
    pub(crate) fn replied(&self, client: &str) -> Replied {
        self.lock()
            .get(client)
            .map_or(Replied::Never, |booked| Replied::of(booked.reply))
    }

    /// Completes once [`Self::replied`] may have changed; taken before
    /// the read it follows, so no change is missed.
    pub(crate) fn changed(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    /// The consumer: whether the `steer.delivered` of input `client`
    /// (`token`) is on the session channel. Called in the turn's seal
    /// section, so the turn's end answers the caller only after it.
    pub(crate) fn emitted(&self, client: &str, token: u64, emitted: bool) {
        self.retire(client, |booked| booked.emitted = true);
        self.emissions.answer(token, emitted);
    }

    /// Marks one half of input `client`'s end with `half`; once both the
    /// driver's answer and the consumer's emission are done, its booking
    /// is retired (via-gaz r2 #9), so a turn keeps only its open steers.
    fn retire(&self, client: &str, half: impl FnOnce(&mut Booked)) {
        let mut book = self.lock();
        if let Some(booked) = book.get_mut(client) {
            half(booked);
            if booked.settled && booked.emitted {
                book.remove(client);
            }
        }
    }

    fn book(&self, client: &str, token: u64, ack: SteerAck) {
        self.lock().insert(
            client.to_owned(),
            Booked {
                token,
                ack,
                recorded: false,
                reply: None,
                settled: false,
                emitted: false,
            },
        );
    }

    /// The driver read input `client`'s reply: whether it validly queued
    /// it. With the record already in, a valid reply acknowledges the
    /// input (both facts in, under the book's lock, before its
    /// `steer.delivered` can go out). Whether the vendor recorded it.
    fn judge(&self, client: &str, valid: bool) -> bool {
        let recorded = {
            let mut book = self.lock();
            book.get_mut(client).is_some_and(|booked| {
                booked.reply = Some(valid);
                if valid && booked.recorded {
                    booked.ack.acknowledged();
                }
                booked.recorded
            })
        };
        self.changed.notify_waiters();
        recorded
    }

    fn is_recorded(&self, client: &str) -> bool {
        self.lock()
            .get(client)
            .is_some_and(|booked| booked.recorded)
    }

    /// The input `client` is answered or its turn ended: a later record
    /// delivers nothing, and a consumer waiting for its reply stops.
    fn forget(&self, client: &str) {
        self.lock().remove(client);
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
thread_local! {
    /// Test builds: the steers of the turn last activated on this thread.
    static LATEST: std::cell::RefCell<std::sync::Weak<Steers>> =
        const { std::cell::RefCell::new(std::sync::Weak::new()) };
}

/// Test builds: how many inputs the turn last activated on this thread
/// (a current-thread test runtime's) still books, if it still runs.
#[cfg(test)]
pub(super) fn latest_booked() -> Option<usize> {
    LATEST.with(|latest| latest.borrow().upgrade().map(|steers| steers.lock().len()))
}

/// A `turn/steer` reply that fails the generation `protocol`: its fixed
/// detail and, for a malformed one, its evidence (via-gaz r3 #10): the
/// reply as decoded, with its correlation, and what it is.
pub(super) struct Failed {
    pub(super) detail: &'static str,
    pub(super) evidence: Option<(Vec<u8>, String)>,
}

/// The generation's `protocol` failure a `turn/steer` reply naming
/// another turn than the accepted one is (packet §3 Steer).
pub(super) const STEER_CONTRADICTED: &str = "the turn/steer reply names another turn";

/// The generation's `protocol` failure a `turn/steer` success reply that
/// is no `{turnId}` is (C2 §1 rule 6: a malformed known message).
pub(super) const STEER_MALFORMED: &str = "the turn/steer reply is malformed";

/// One written input and what its wait has read of it.
struct Flight {
    steer: SteerFlight,
    /// Wire answered its write.
    written: bool,
    /// Its reply was read: whether it validly queued the input.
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
    /// The turn's write canceller, from its first written input.
    canceller: Option<WriteCanceller>,
}

impl Steering {
    /// The lane of a turn: `receiver` takes what the driver admits.
    pub(super) fn new(steers: Arc<Steers>, receiver: mpsc::Receiver<SteerRequest>) -> Self {
        Self {
            steers,
            receiver: Some(receiver),
            flights: Vec::new(),
            canceller: None,
        }
    }

    /// Writes `request` as `turn/steer` into `turn` of `thread` on
    /// `connection` under `client` and `bounds`, among the turn's
    /// `writes`, booked first under `client`, so the vendor's record of it
    /// always finds it.
    pub(super) fn write(
        &mut self,
        request: SteerRequest,
        (connection, thread, turn): (&Connection, &str, &str),
        (client, bounds, writes): (String, WriteBounds, &mut TurnWrites),
    ) {
        let token = request.token;
        if self.canceller.is_none() {
            self.canceller = Some(writes.canceller());
        }
        let steers = Arc::clone(&self.steers);
        let written = connection.turn_steer(
            request,
            (thread, turn),
            (client.clone(), bounds, writes),
            |ack| {
                steers.book(&client, token, ack);
            },
        );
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
    /// one never written, withdrawn with its turn's writes included, is
    /// `NotActive` (nothing reached the vendor); one that may have been
    /// written in part, or whose answer was lost, is uncertain. Once a
    /// valid reply is in, the write's answer adds nothing.
    pub(super) fn written(&mut self, index: usize, outcome: Option<SendOutcome>) {
        if self
            .flights
            .get(index)
            .is_none_or(|flight| flight.queued == Some(true))
        {
            return;
        }
        match outcome {
            Some(SendOutcome::Written) => {}
            Some(SendOutcome::NotWritten) => self.resolve(index, Err(SteerRefused::NotActive)),
            Some(SendOutcome::Indeterminate) | None => {
                let refused = self.unanswered(index);
                self.resolve(index, Err(refused));
            }
        }
    }

    /// Flight `index`'s reply, the turn `accepted`: a reply naming the
    /// turn queued the input, which is delivered once recorded too. A
    /// reply naming another turn, or a success reply that is no
    /// `{turnId}`, is the generation's `protocol` failure, and the input is
    /// uncertain either way. A vendor refusal answers it as mapped, unless
    /// the vendor recorded it (then it is uncertain); a reply lost with the
    /// connection leaves it uncertain. The generation's `protocol` failure,
    /// if the reply is one.
    #[must_use]
    pub(super) fn replied(
        &mut self,
        index: usize,
        reply: Result<Response, oneshot::error::RecvError>,
        accepted: &str,
    ) -> Option<Failed> {
        let Ok(response) = reply else {
            let refused = self.unanswered(index);
            self.resolve(index, Err(refused));
            return None;
        };
        let flight = self.flights.get_mut(index)?;
        let client = flight.steer.client.clone();
        match response.outcome {
            Ok(raw) => match result::<TurnSteerResult>(&raw) {
                Ok(steered) if steered.turn_id == accepted => {
                    flight.queued = Some(true);
                    if self.steers.judge(&client, true) {
                        self.resolve(index, Ok(()));
                    }
                    None
                }
                invalid => {
                    self.steers.judge(&client, false);
                    self.resolve(index, Err(SteerRefused::NotWritten));
                    Some(if invalid.is_ok() {
                        Failed {
                            detail: STEER_CONTRADICTED,
                            evidence: None,
                        }
                    } else {
                        Failed {
                            detail: STEER_MALFORMED,
                            evidence: Some(malformed(&response.id, &raw)),
                        }
                    })
                }
            },
            Err(error) => {
                let refused = if self.steers.judge(&client, false) {
                    SteerRefused::NotWritten
                } else {
                    steer_refusal(&error)
                };
                self.resolve(index, Err(refused));
                None
            }
        }
    }

    /// What flight `index` is when its write's or reply's answer was lost
    /// with the connection (via-gaz r3 #11): the turn's writes are
    /// cancelled first, as the turn cannot go on, so its ticket is
    /// definite. One no byte of which was or can be written is `NotActive`
    /// (nothing applied); any other is uncertain (`NotWritten`).
    fn unanswered(&self, index: usize) -> SteerRefused {
        if let Some(canceller) = &self.canceller {
            canceller.cancel();
        }
        if self
            .flights
            .get(index)
            .is_some_and(|flight| flight.steer.handed.never_written())
        {
            SteerRefused::NotActive
        } else {
            SteerRefused::NotWritten
        }
    }

    /// An input was recorded: each one validly queued and recorded is
    /// answered; its emission decides its caller's success.
    pub(super) fn on_recorded(&mut self) {
        while let Some(index) = self.flights.iter().position(|flight| {
            flight.queued == Some(true) && self.steers.is_recorded(&flight.steer.client)
        }) {
            self.resolve(index, Ok(()));
        }
    }

    /// Answers flight `index` and drops it. A refused one is forgotten
    /// first, so a later record of it delivers nothing; a delivered one
    /// stays booked with its valid reply until its consumer emitted too.
    fn resolve(&mut self, index: usize, answer: Result<(), SteerRefused>) {
        if index >= self.flights.len() {
            return;
        }
        let mut flight = self.flights.swap_remove(index);
        if answer.is_err() {
            self.steers.forget(&flight.steer.client);
        } else {
            self.steers
                .retire(&flight.steer.client, |booked| booked.settled = true);
        }
        flight.steer.answer(answer);
    }
}

/// A malformed `turn/steer` success reply's evidence: the reply as
/// decoded, its request ID and its result, and what it is, naming that
/// correlation.
fn malformed(id: &RequestId, raw: &RawValue) -> (Vec<u8>, String) {
    let id = serde_json::to_string(id).unwrap_or_default();
    let bytes = format!("{{\"id\":{id},\"result\":{}}}", raw.get()).into_bytes();
    (bytes, format!("the turn/steer reply to request {id}"))
}

impl Drop for Steering {
    /// The turn's wait ended, or its future was dropped: the turn's writes
    /// are cancelled first (C2 §2), so what never reached Wire's first
    /// byte never will. Each input still unanswered is then forgotten; one
    /// none of whose bytes was or can be written is answered `NotActive`
    /// (via-gaz r2 #11: nothing reached the vendor, and its turn ended),
    /// and any other's answer drops, so its caller reads its marks as they
    /// stand (acknowledged with both facts in, or uncertain).
    fn drop(&mut self) {
        if let Some(canceller) = &self.canceller {
            canceller.cancel();
        }
        for mut flight in self.flights.drain(..) {
            self.steers.forget(&flight.steer.client);
            if flight.steer.handed.never_written() {
                flight.steer.answer(Err(SteerRefused::NotActive));
            }
        }
    }
}
