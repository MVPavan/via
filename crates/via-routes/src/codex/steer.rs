//! A Codex turn's steer writes (packet §3 Steer, via-gaz): the typed
//! `turn/steer` the route writes for one admitted steer input, and the
//! vendor's refusals as the steer lane reports them. The request is a
//! plain control request: its record outlives a waiter that went away,
//! until its reply or the connection's end, so a late reply always pairs
//! (item 9.1). It carries the turn's write token (C2 §2: a turn's queued
//! steer is withdrawn when the turn ends by any path), so an input not
//! started when its turn ends never reaches Wire; one that started is
//! finished whole and keeps its correlation.

use std::sync::Arc;

use tokio::sync::oneshot;
use via_wire::{SendOutcome, WriteBounds};

use super::{Connection, Handed, Purpose, Response, RpcError, TurnWrites, turn_steer};
use crate::OutboundMessage;
use crate::steer::{ControlPermit, SteerProgress, SteerRefused, SteerRequest};

/// JSON-RPC "invalid request": every steer refusal the re-probe saw.
const INVALID_REQUEST: i64 = -32600;

/// One steer input written as `turn/steer`, until its caller is answered.
/// Dropped unanswered, its caller learns from the input's marks whether
/// the vendor acknowledged it (C2 `SteerError::NotDelivered`,
/// `NotRecorded`).
pub struct SteerFlight {
    /// The client message ID the vendor echoes as the `clientId` of the
    /// `userMessage` item that records the input in the turn.
    pub client: String,
    /// How Wire answered the write; closed when the connection ended
    /// before it did.
    pub written: oneshot::Receiver<SendOutcome>,
    /// The paired reply; closed when the connection ends first, or the
    /// write was never made.
    pub reply: oneshot::Receiver<Response>,
    /// Its write as handed to Wire: once the turn's writes are cancelled,
    /// whether it can never have reached the vendor.
    pub handed: Handed,
    answer: Option<oneshot::Sender<Result<(), SteerRefused>>>,
    /// The input's share of the control budget, returned with the flight.
    _permit: ControlPermit,
}

impl SteerFlight {
    /// Answers the input's caller, once; the control budget returns when
    /// the flight drops.
    pub fn answer(&mut self, answer: Result<(), SteerRefused>) {
        if let Some(sender) = self.answer.take() {
            // The steer caller went away: nobody waits for the answer.
            let _ = sender.send(answer);
        }
    }
}

/// The acknowledgement of one written steer input: its turn's consumer
/// marks it once the vendor recorded the input in the turn, before the
/// input's `steer.delivered` observation is handed over.
pub struct SteerAck(Arc<SteerProgress>);

impl SteerAck {
    /// The vendor recorded the input in the running turn.
    pub fn acknowledged(&self) {
        self.0.mark_acknowledged();
    }
}

/// Answers `request` with `refused`, writing nothing.
pub fn refuse(request: SteerRequest, refused: SteerRefused) {
    // The steer caller went away: nobody waits for the answer.
    let _ = request.reply.send(Err(refused));
}

/// The steer lane's reading of a `turn/steer` error reply (packet §3):
/// every refusal is `-32600` with free text, so only the vendor's own texts
/// for an input it never applied are refusals: `no active turn to steer`,
/// `expected active turn id … but found …` and `cannot steer a … turn`
/// (Codex 0.166.0). Any other error may follow an applied input: its
/// outcome is unknown (`NotWritten`, which the driver reports as not
/// delivered).
pub fn steer_refusal(error: &RpcError) -> SteerRefused {
    let message = error.message.as_str();
    if error.code != INVALID_REQUEST {
        SteerRefused::NotWritten
    } else if message == "no active turn to steer" {
        SteerRefused::NotActive
    } else if message.starts_with("expected active turn id `") {
        SteerRefused::TurnMismatch
    } else if message.starts_with("cannot steer a ") {
        SteerRefused::NotSteerable
    } else {
        SteerRefused::NotWritten
    }
}

impl Connection {
    /// Writes `request` as `turn/steer` into `turn` of `thread` under
    /// `client`, on the control path under `bounds`, among the turn's
    /// `writes` (withdrawn with them before its first byte). `book` receives the
    /// input's acknowledgement before anything is queued, so the vendor's
    /// record of it always finds it. A request the connection no longer
    /// admits is answered `NotActive` at once, nothing written.
    pub fn turn_steer(
        &self,
        request: SteerRequest,
        (thread, turn): (&str, &str),
        (client, bounds, writes): (String, WriteBounds, &mut TurnWrites),
        book: impl FnOnce(SteerAck),
    ) -> Option<SteerFlight> {
        let SteerRequest {
            text,
            reply,
            progress,
            permit,
            ..
        } = request;
        book(SteerAck(Arc::clone(&progress)));
        // Marked before the request is queued: its first byte may go at
        // once. A request refused below is answered explicitly.
        progress.mark_write_started();
        let requested = self.request(
            |id| turn_steer(id, (thread, turn), &client, &text).map(OutboundMessage::Control),
            bounds,
            Purpose::Steers,
            Some(writes),
        );
        let Ok(requested) = requested else {
            // An error means the steer caller went away: nobody waits.
            let _ = reply.send(Err(SteerRefused::NotActive));
            return None;
        };
        Some(SteerFlight {
            client,
            written: requested.written,
            reply: requested.reply,
            handed: requested.handed,
            answer: Some(reply),
            _permit: permit,
        })
    }
}
