//! The Claude route's steer fence (C2 §2: a steer write not yet started
//! when its turn ends, by any path, is withdrawn, so no byte of it reaches
//! Claude; a started line is finished whole). The same guarantee as the Pi
//! route's, over the same Wire primitive: each steer line is a `StartBy`
//! data write, which [`via_wire::WireSender::withdraw`] takes back before
//! its first byte.
//!
//! The turn's `run_turn` owns the fence ([`SteerFenceOwner`]): dropped, it
//! withdraws the registered write at once, under the lock Route registers
//! the write with, whatever Route's own task is doing. Route withdraws an
//! unstarted write itself at the interrupt, at the result, when the turn
//! fails, and when its lane is dropped ([`SteerWrite`]).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use via_wire::{PendingWrite, WriteState, WriteTicket};

use crate::SendOutcome;
use crate::steer::SteerProgress;

/// What withdraws a steer write before its first byte: the connection's
/// sender (`WireSender::withdraw`), returning the write's state after.
pub(crate) type Withdraw = Arc<dyn Fn(WriteTicket) -> WriteState + Send + Sync>;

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

/// The turn's steer fence. Route registers each steer write with it;
/// [`SteerFenceOwner`], held by the turn's `run_turn`, closes it when
/// dropped, withdrawing the registered write unless its first byte was
/// written. A write registered once the fence closed is withdrawn by Route
/// before it is ever queued. Opened by [`steer_fence`].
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
        // `Withdrawn`, the writer never starts the write. Its caller,
        // answered when the turn's steer callers are, learns that nothing
        // was written (`no_active_turn`).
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

    /// Registers `write` and marks its request's write started, both under
    /// the fence's lock: false once the fence closed, the request then left
    /// unmarked and the caller withdrawing the write, which was never
    /// queued.
    pub(crate) fn hold(&self, write: &SteerWrite) -> bool {
        let mut fenced = self.lock();
        if fenced.closed {
            return false;
        }
        write.progress.mark_write_started();
        fenced.write = Some((
            Arc::clone(&write.withdraw),
            write.ticket.clone(),
            Arc::clone(&write.progress),
        ));
        true
    }
}

/// One steer line's write, until it answers: polled through `pending`,
/// withdrawn through its ticket. Dropped, it withdraws the write unless
/// its first byte was written, so an unstarted steer never outlives the
/// lane that made it.
pub(crate) struct SteerWrite {
    pub(crate) pending: PendingWrite,
    ticket: WriteTicket,
    withdraw: Withdraw,
    progress: Arc<SteerProgress>,
}

impl SteerWrite {
    /// The write `pending`, made for the request of `progress`, not yet
    /// polled, so not yet queued.
    pub(crate) fn new(
        pending: PendingWrite,
        withdraw: Withdraw,
        progress: Arc<SteerProgress>,
    ) -> Self {
        Self {
            ticket: pending.ticket(),
            pending,
            withdraw,
            progress,
        }
    }

    /// Withdraws the write unless its first byte was written: true when
    /// nothing of it was written, its request then marked unwritten.
    pub(crate) fn withdraw(&self) -> bool {
        let none = unwritten((self.withdraw)(self.ticket.clone()));
        if none {
            self.progress.mark_unwritten();
        }
        none
    }
}

impl Drop for SteerWrite {
    fn drop(&mut self) {
        self.withdraw();
    }
}
