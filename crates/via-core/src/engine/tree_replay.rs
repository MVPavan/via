//! Restart replay of open tree operations (ownership §8.2 step 2): after
//! turn recovery (step 1) and before deadline expiry (step 3) and the
//! generic queued pass and `closing` completion (step 4).

use std::collections::HashSet;
use std::time::SystemTime;

use via_store::{CancelCause, Node, RootId, TreeOpRow, TreeTargets};

use super::Engine;
use super::queue::CLOSE_ALLOWANCE;
use super::tree_op::LiveOp;
use super::tree_owner::Ended;
use crate::api::rfc3339;
use crate::{SessionId, TurnNumber};

/// Open tree operations read per page.
const OPS_PAGE: u32 = 256;

/// Queued turns read per page.
const QUEUED_PAGE: u32 = 256;

/// What the replay did and left (ownership §8.2).
#[derive(Default)]
pub(super) struct Replayed {
    /// Every session a tree close targets or selects, open or completed
    /// here: the generic `closing` completion leaves them out.
    pub(super) excluded: HashSet<SessionId>,
    /// Operations left open, whose owner tasks start once admission opens.
    pub(super) owners: Vec<TreeOpRow>,
    /// Queued turns cancelled.
    pub(super) cancelled: usize,
    /// Sessions closed.
    pub(super) closed: usize,
}

impl Engine {
    /// Ownership §8.2 step 2. Every open operation is read; then, in one
    /// pass over the queued turns, each captured cancel target still
    /// queued is cancelled (cause `cancel`) and every queued turn of a tree
    /// close's target sessions and selected session is cancelled (cause
    /// `close`), each with its notice. A cancel's targets are then all
    /// terminal (step 1 ended the submitted ones): its result is rebuilt
    /// from their rows and committed with `done` and `recovered: true`. A
    /// close's targets not yet closed are closed deepest first through the
    /// restart close helper with the operation's remaining deadline, bounded
    /// by the restart allowance, then a session node only while it is
    /// open; once all are closed the operation is finalized (a root's
    /// closure in one transaction). A close whose session did not close in
    /// time stays open for its owner task. A metadata write that fails
    /// twice errors the operation in this daemon; any other Store failure
    /// fails startup.
    pub(super) async fn replay_tree_ops(&self) -> Result<Replayed, String> {
        let store_error = |error| format!("store_error: {error}");
        let mut ops = Vec::new();
        let mut after: Option<RootId> = None;
        loop {
            let page = self
                .store
                .open_tree_ops_page(after.clone(), OPS_PAGE)
                .await
                .map_err(store_error)?;
            let full = page.len() == OPS_PAGE as usize;
            after = page.last().map(|row| row.root.clone());
            ops.extend(page);
            if !full {
                break;
            }
        }
        let mut replayed = Replayed::default();
        if ops.is_empty() {
            return Ok(replayed);
        }
        let mut cancel_turns: HashSet<(SessionId, TurnNumber)> = HashSet::new();
        for row in &ops {
            match &row.targets {
                TreeTargets::Turns(turns) => cancel_turns.extend(turns.iter().cloned()),
                TreeTargets::Sessions(sessions) => {
                    replayed.excluded.extend(sessions.iter().cloned());
                    if let Node::Session(node) = &row.node {
                        replayed.excluded.insert(node.clone());
                    }
                }
            }
        }
        replayed.cancelled = self
            .cancel_replayed_queued(&replayed.excluded, &cancel_turns)
            .await?;
        for row in ops {
            match &row.targets {
                TreeTargets::Turns(turns) => {
                    let result = self
                        .cancel_result(row.id, &row.node, turns, true)
                        .await
                        .map_err(store_error)?;
                    let done = self
                        .metadata_write(|| {
                            self.store.commit_tree_op_done(
                                row.id,
                                result.clone(),
                                super::tree::unix_ms(SystemTime::now()),
                            )
                        })
                        .await;
                    self.replay_ended(&row, &done)?;
                }
                TreeTargets::Sessions(sessions) => {
                    let Some(closed) = self.replay_close(&row, sessions).await? else {
                        replayed.owners.push(row);
                        continue;
                    };
                    replayed.closed += closed;
                    let result = self
                        .close_result(row.id, &row.node, sessions, true)
                        .await
                        .map_err(store_error)?;
                    let done = self.finish_close_op(row.id, &row.node, &result).await;
                    self.replay_ended(&row, &done)?;
                }
            }
        }
        Ok(replayed)
    }

    /// One pass over every queued turn: those of `sessions` are cancelled
    /// with cause `close`, the captured cancel targets in `turns` with
    /// cause `cancel`. Returns how many.
    async fn cancel_replayed_queued(
        &self,
        sessions: &HashSet<SessionId>,
        turns: &HashSet<(SessionId, TurnNumber)>,
    ) -> Result<usize, String> {
        let mut cancelled = 0;
        let mut after = None;
        loop {
            let page = self
                .store
                .queued_turns_page(after.clone(), QUEUED_PAGE)
                .await
                .map_err(|error| format!("store_error: {error}"))?;
            let full = page.len() == QUEUED_PAGE as usize;
            after = page.last().cloned();
            for (session, turn) in page {
                let cause = if sessions.contains(&session) {
                    CancelCause::Close
                } else if turns.contains(&(session.clone(), turn)) {
                    CancelCause::Cancel
                } else {
                    continue;
                };
                let cause = Some((cause, rfc3339(SystemTime::now())));
                self.restart_cancel(&session, turn, cause).await?;
                cancelled += 1;
            }
            if !full {
                return Ok(cancelled);
            }
        }
    }

    /// A tree close's restart completion: the target sessions not yet
    /// closed, deepest first, then a session node only while it is open,
    /// each through [`Engine::finish_restart_close`] by the operation's
    /// remaining deadline within the restart allowance. `Some` with how
    /// many it closed once all are closed; `None` when one did not close in
    /// time, which leaves the operation to its owner task.
    async fn replay_close(
        &self,
        row: &TreeOpRow,
        targets: &[SessionId],
    ) -> Result<Option<usize>, String> {
        let node = match &row.node {
            Node::Session(session) => Some(session),
            Node::Root(_) => None,
        };
        let mut closed = 0;
        for session in targets.iter().chain(node) {
            let snapshot = self
                .store
                .session_snapshot(session)
                .await
                .map_err(|error| format!("store_error: {error}"))?
                .ok_or_else(|| format!("store_error: session {session} is gone"))?;
            if snapshot.closed {
                continue;
            }
            let bound = self
                .op_instant(row.deadline_ms)
                .min(tokio::time::Instant::now() + CLOSE_ALLOWANCE);
            if !self.finish_restart_close(session, bound).await? {
                return Ok(None);
            }
            closed += 1;
        }
        Ok(Some(closed))
    }

    /// A replayed operation's end: committed, or errored in this daemon,
    /// which joins answer with `store_error` (§3.8); a latch fails startup.
    fn replay_ended(&self, row: &TreeOpRow, done: &Result<(), Ended>) -> Result<(), String> {
        match done {
            Ok(()) => Ok(()),
            Err(Ended::Errored) => {
                let op = LiveOp::of(row, self.op_instant(row.deadline_ms));
                op.mark_errored();
                super::lock(&self.tree_ops).insert(row.root.clone(), op);
                // Its intent stays open: unfinished work (§8.5).
                self.tree_owners.send_modify(|owners| *owners += 1);
                Ok(())
            }
            Err(Ended::Stopped(_) | Ended::Done(_)) => Err(format!(
                "store_error: tree operation {} could not be completed",
                row.id.0
            )),
        }
    }

    /// Starts the owner tasks of the operations replay left open, under
    /// `admission` (ownership §8.2: once admission opens, the `closing`
    /// marks still in place).
    pub(super) async fn start_replayed(&self, rows: Vec<TreeOpRow>) {
        if rows.is_empty() {
            return;
        }
        let admission = self.admission.lock().await;
        for row in rows {
            let op = LiveOp::of(&row, self.op_instant(row.deadline_ms));
            self.start_owner(&op, &row, true, &admission);
        }
    }
}
