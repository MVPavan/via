//! The ownership §3.7 tree-settled `wait`.

use std::time::Duration;

use serde_json::{Value, json};
use via_store::Node;

use super::Engine;
use crate::api::DEFAULT_WAIT_MS;
use crate::{ApiError, WaitTreeParams};

impl Engine {
    /// The ownership §3.7 tree `wait`: one Public read of the node's live
    /// subtree at once and again after each change that may settle it, or
    /// after the 5 s recheck, until it is settled (no queued or running turn
    /// in an open session below the node, and no open operation covering
    /// it) or `timeout_ms`, then `wait_timeout` with `data: {queued,
    /// running}`. A session node's own turns are not in its subtree.
    pub async fn wait_tree(&self, params: WaitTreeParams) -> Result<Value, ApiError> {
        let node = params.node()?;
        let timeout = Duration::from_millis(params.timeout_ms.unwrap_or(DEFAULT_WAIT_MS));
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or(ApiError::INVALID_PARAMS)?;
        let public = self.store.public();
        let mut wakes = self.wakes();
        let mut last = None;
        loop {
            let finalized = *self.finalized.borrow();
            let read = tokio::time::timeout_at(deadline, public.tree_settle(&node)).await;
            let Ok(read) = read else {
                return Err(wait_timeout(last.as_ref()));
            };
            let settle = read
                .map_err(|error| ApiError::read(&error))?
                .ok_or_else(|| not_found(&node))?;
            if settle.queued == 0 && settle.running == 0 && !settle.operation_open {
                return Ok(json!({
                    "node": node.as_str(),
                    "settled": true,
                    "open_sessions": settle.open_sessions,
                    "latest": {
                        "completed": settle.completed,
                        "failed": settle.failed,
                        "cancelled": settle.cancelled,
                        "unknown": settle.unknown,
                    },
                    "mailbox": {"head": settle.mail.head, "acked_through": settle.mail.acked_through},
                }));
            }
            last = Some(settle);
            #[cfg(test)]
            self.faults
                .tree_wait_unsettled
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            if finalized {
                return Err(ApiError::DAEMON_STOPPING);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(wait_timeout(last.as_ref()));
            }
            wakes.next(Some(deadline)).await;
        }
    }
}

/// `wait_timeout` with the last read's `{queued, running}` (ownership
/// §3.7); `null` counts when no read completed within the bound.
fn wait_timeout(last: Option<&via_store::TreeSettle>) -> ApiError {
    ApiError {
        detail: Some(Box::new(json!({
            "queued": last.map(|settle| settle.queued),
            "running": last.map(|settle| settle.running),
        }))),
        ..ApiError::WAIT_TIMEOUT
    }
}

/// The `not_found` of an absent node.
fn not_found(node: &Node) -> ApiError {
    match node {
        Node::Root(_) => ApiError::ROOT_NOT_FOUND,
        Node::Session(_) => ApiError::SESSION_NOT_FOUND,
    }
}
