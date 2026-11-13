//! Tree operation results (ownership §3.9, §3.10): a cancel's from its
//! captured targets' rows, a close's once its scope is closed, each with
//! the outstanding cleanup evidence its scope reports (§3.11). The owner
//! task and restart replay build them alike.

use std::collections::HashMap;

use serde_json::{Value, json};
use via_store::{EvidenceScope, Node, StoreError, TargetTurn, TreeOpId};

use super::Engine;
use crate::{SessionId, TurnNumber};

/// Most running targets a cancel result lists (ownership §3.9).
const RESULT_TURNS: usize = 64;

impl Engine {
    /// A cancel's result (ownership §3.9) from its captured targets' rows:
    /// `targets` split by submission, `outcomes` by final state, the
    /// running targets (64 listed, `total`) and their `cleanup`, and the
    /// outstanding cleanup evidence of the node's descendants.
    pub(super) async fn cancel_result(
        &self,
        id: TreeOpId,
        node: &Node,
        targets: &[(SessionId, TurnNumber)],
        recovered: bool,
    ) -> Result<Value, StoreError> {
        let rows = self.store.target_turns(targets.to_vec()).await?;
        let evidence = self
            .store
            .cleanup_evidence(node, EvidenceScope::Descendants)
            .await?;
        let (queued, running) = split(&rows);
        let mut outcomes: HashMap<&str, u32> = ["cancelled", "completed", "failed", "unknown"]
            .into_iter()
            .map(|state| (state, 0))
            .collect();
        for row in &rows {
            *outcomes.entry(row.state.as_str()).or_default() += 1;
        }
        let ran: Vec<&TargetTurn> = rows.iter().filter(|row| row.submitted).collect();
        let cleanups: Vec<&str> = ran.iter().map(|row| cleanup(row)).collect();
        let pending = cleanups.contains(&"pending");
        let quiescent = cleanups.iter().all(|cleanup| *cleanup == "quiescent");
        let turns: Vec<Value> = ran
            .iter()
            .take(RESULT_TURNS)
            .map(|row| {
                json!({
                    "turn": format!("{}/{}", row.session.as_str(), row.turn.get()),
                    "state": row.state,
                    "cancel": row.cancel,
                })
            })
            .collect();
        Ok(json!({
            "operation": id.0,
            "node": node.as_str(),
            "state": "done",
            "targets": {"queued": queued, "running": running},
            "outcomes": outcomes,
            "turns": turns,
            "total": ran.len(),
            "cleanup": if pending { "pending" } else if quiescent { "quiescent" } else { "uncertain" },
            "prior_uncertain": {
                "sessions": evidence.sessions.iter().map(SessionId::as_str).collect::<Vec<_>>(),
                "total": evidence.total,
                "incomplete": evidence.incomplete,
            },
            "recovered": recovered,
        }))
    }

    /// A close's result (ownership §3.10), once every target and a session
    /// node are closed: the sessions of its scope closed and the turns
    /// their closes cancelled, the outstanding cleanup evidence of the node
    /// and its descendants (`quiescent` only from a complete read that
    /// found none), and the node's mailbox.
    pub(super) async fn close_result(
        &self,
        id: TreeOpId,
        node: &Node,
        targets: &[SessionId],
        recovered: bool,
    ) -> Result<Value, StoreError> {
        let scope: Vec<&SessionId> = match node {
            Node::Session(session) => targets.iter().chain([session]).collect(),
            Node::Root(_) => targets.iter().collect(),
        };
        let mut cancelled_turns = 0;
        for session in &scope {
            if let Some(result) = self.store.session_close_result(session).await? {
                cancelled_turns += result["cancelled_turns"].as_array().map_or(0, Vec::len);
            }
        }
        let evidence = self
            .store
            .cleanup_evidence(node, EvidenceScope::NodeAndDescendants)
            .await?;
        let mail = self
            .store
            .tree_settle(node)
            .await?
            .ok_or(StoreError::CorruptEvidence)?
            .mail;
        let quiescent = !evidence.incomplete && evidence.total == 0;
        Ok(json!({
            "operation": id.0,
            "node": node.as_str(),
            "state": "closed",
            "closed_sessions": scope.len(),
            "cancelled_turns": cancelled_turns,
            "cleanup": if quiescent { "quiescent" } else { "uncertain" },
            "uncertain_sessions": evidence.sessions.iter().map(SessionId::as_str).collect::<Vec<_>>(),
            "uncertain_total": evidence.total,
            "uncertain_incomplete": evidence.incomplete,
            "mailbox": {
                "head": mail.head,
                "acked_through": mail.acked_through,
                "pending": mail.head.saturating_sub(mail.acked_through),
            },
            "recovered": recovered,
        }))
    }
}

/// A captured target that reached a terminal state.
pub(super) fn terminal(row: &TargetTurn) -> bool {
    !matches!(row.state.as_str(), "queued" | "running")
}

/// A running target's cleanup from its durable evidence (ownership §3.9,
/// §3.11): `pending` until it is terminal and its `cancel`, if any,
/// settled; then `quiescent` only when its `cancel`, if any, settled
/// `quiescent` and no anchor of its work lacks a proof of absence. A turn
/// with no `cancel` (one that ended on its own, or settled before an order
/// reached it) is `quiescent` by that evidence alone, never by the absent
/// `cancel`.
fn cleanup(row: &TargetTurn) -> &'static str {
    let settled = row.cancel.as_ref().map(|cancel| cancel.cleanup.as_str());
    if !terminal(row) || settled == Some("pending") {
        "pending"
    } else if row.unproven || settled.is_some_and(|cleanup| cleanup != "quiescent") {
        "uncertain"
    } else {
        "quiescent"
    }
}

/// Targets split by submission at acceptance: queued, then running.
pub(super) fn split(rows: &[TargetTurn]) -> (usize, usize) {
    let running = rows.iter().filter(|row| row.submitted).count();
    (rows.len() - running, running)
}
