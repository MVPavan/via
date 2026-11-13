//! Ownership O4 with O5 through the Engine over a real Store (ownership
//! §6.3, §8.2): a stop wins over the tree deadline's expiry. A tree cancel
//! or close accepted before the deadline ends its queued targets with its
//! own cause, live and on restart; one accepted after the expiry commit
//! finds those turns terminal, not targets.
//!
//! The tests run on a paused clock held still by a [`Still`]: the deadline
//! passes only at the test's `advance`, never while Store answers.

use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use via_store::{CloseMode, Node, TreeOpKind};

use super::deadline::{
    DEADLINE, Still, assert_failed_never_submitted, notices, open_root, paused, queued_child,
    spin_until, swept, until_queued,
};
use super::tree_ops::{cancel_cause, commit_intent, tree_cancel, tree_close};
use super::{child, dispatch, event_types, open, run, stored_envelope};
use crate::SessionId;
use crate::engine::Engine;

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
/// An operation grace past the tree deadline, so only the tree deadline
/// passes at the test's `advance`.
const GRACE_MS: u64 = 60_000;

fn root_id(root: &str) -> via_store::RootId {
    via_store::RootId::try_from(root).unwrap()
}

/// The tree's queued turns that the deadline's sweep would expire.
async fn expirable(engine: &Engine, root: &str) -> usize {
    engine
        .store
        .tree_expirable(&root_id(root))
        .await
        .unwrap()
        .len()
}

/// `session`'s turn 1 ended `cancelled` with `cause`, never `failed`, and
/// the root's only notice is its.
async fn assert_stopped(
    engine: &Engine,
    (dir, root): (&std::path::Path, &str),
    session: &SessionId,
    cause: &str,
) {
    assert_eq!(cancel_cause(dir, session, 1).as_deref(), Some(cause));
    let envelope = stored_envelope(engine, session, 1).await;
    assert_eq!(
        (&envelope["state"], &envelope["failure"]),
        (&json!("cancelled"), &Value::Null),
        "{envelope}"
    );
    assert_eq!(
        notices(engine, root).await,
        [(
            session.as_str().to_owned(),
            "cancelled".to_owned(),
            Value::Null
        )]
    );
}

/// Ownership §6.3, stop wins over expiry live: a tree cancel accepted
/// before the deadline, its owner held before its queued target's read
/// while the deadline passes, leaves that turn to the cancel: the sweep
/// finds it stopped, and it ends `cancelled`, cause `cancel`, not
/// `deadline_tree`.
#[test]
fn a_tree_cancel_accepted_before_the_deadline_wins_over_expiry() {
    let Some(dir) =
        child("tree_deadline::a_tree_cancel_accepted_before_the_deadline_wins_over_expiry")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"force_after_ms":GRACE_MS});
        let (reply, ()) = tokio::join!(tree_cancel(&engine, &raw), async {
            engine.faults.granted.notified().await;
            tokio::time::advance(DEADLINE).await;
            assert_eq!(expirable(&engine, &root).await, 0);
            until_queued(&engine, &root, 1).await;
            engine.faults.release.notify_one();
        });
        let reply = reply.unwrap();
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(reply["outcomes"]["cancelled"], 1, "{reply}");
        assert_stopped(&engine, (&dir, &root), &session, "cancel").await;
        swept(&engine).await;
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Ownership §6.3: a tree cancel accepted after the expiry commit finds the
/// expired turn terminal: no target, and the turn stays
/// `failed(deadline_tree)` with no cancel cause.
#[test]
fn a_tree_cancel_after_the_expiry_finds_no_queued_target() {
    let Some(dir) = child("tree_deadline::a_tree_cancel_after_the_expiry_finds_no_queued_target")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        tokio::time::advance(DEADLINE).await;
        until_queued(&engine, &root, 0).await;
        assert_failed_never_submitted(&engine, &session).await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let result = tree_cancel(&engine, &raw).await.unwrap();
        assert_eq!(result["state"], "done", "{result}");
        assert_eq!(
            result["targets"],
            json!({"queued":0,"running":0}),
            "{result}"
        );
        assert_failed_never_submitted(&engine, &session).await;
        assert_eq!(cancel_cause(&dir, &session, 1), None);
        swept(&engine).await;
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Ownership §6.3, stop wins over expiry live: a tree close accepted before
/// the deadline, its close order on the queued session when the deadline
/// passes, ends the queued turn `cancelled`, cause `close`: the sweep finds
/// it stopped, and its dispatcher's submission is gated by the close.
#[test]
fn a_tree_close_accepted_before_the_deadline_wins_over_expiry() {
    let Some(dir) =
        child("tree_deadline::a_tree_close_accepted_before_the_deadline_wins_over_expiry")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":GRACE_MS});
        let (closed, ()) = tokio::join!(tree_close(&engine, &raw), async {
            spin_until(|| {
                engine
                    .slot(&session)
                    .is_some_and(|slot| slot.close_watch().is_some())
            })
            .await;
            tokio::time::advance(DEADLINE).await;
            assert_eq!(expirable(&engine, &root).await, 0);
            dispatch(&engine, &session).await;
        });
        let closed = closed.unwrap();
        assert_eq!(
            (&closed["state"], &closed["cancelled_turns"]),
            (&json!("closed"), &json!(1)),
            "{closed}"
        );
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        assert_stopped(&engine, (&dir, &root), &session, "close").await;
        swept(&engine).await;
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// A root whose tree deadline is [`DEADLINE`], with one queued child, and
/// a tree operation of `kind` on it committed as acceptance commits it
/// before a crash: the root and the child.
fn crashed_with(dir: &std::path::Path, kind: TreeOpKind) -> (String, SessionId) {
    run(async {
        let earlier = open(dir);
        let (root, _) = open_root(&earlier, DEADLINE).await;
        let session = queued_child(&earlier, &root).await;
        commit_intent(&earlier, Node::Root(root_id(&root)), kind, None).await;
        (root, session)
    })
}

/// Restarts `dir` after the tree deadline: recovery, then the queued
/// hand-off, whose expiry (step 3) runs after the replay (step 2).
async fn restart_after_the_deadline(dir: &std::path::Path) -> (std::sync::Arc<Engine>, Still) {
    let engine = open(dir);
    tokio::time::advance(DEADLINE + Duration::from_secs(1)).await;
    let still = Still::hold();
    engine.recover().await.unwrap();
    (engine, still)
}

/// Ownership §8.2, stop wins on restart: a tree cancel accepted before a
/// crash, restarted after the deadline, is replayed (step 2) before expiry
/// (step 3): its queued target ends `cancelled`, cause `cancel`, and
/// nothing expires.
#[test]
fn a_tree_cancel_replayed_after_the_deadline_wins_over_expiry() {
    let Some(dir) =
        child("tree_deadline::a_tree_cancel_replayed_after_the_deadline_wins_over_expiry")
    else {
        return;
    };
    let (root, session) = crashed_with(&dir, TreeOpKind::Cancel);
    paused(async {
        let (engine, still) = restart_after_the_deadline(&dir).await;
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(
            (handoff.expired, handoff.cancelled, handoff.enqueued),
            (0, 1, 0),
            "{handoff:?}"
        );
        assert_stopped(&engine, (&dir, &root), &session, "cancel").await;
        assert_eq!(engine.trees.live(), 0);
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Ownership §8.2, stop wins on restart: a tree close accepted before a
/// crash, restarted after the deadline, is replayed before expiry: its
/// queued turn ends `cancelled`, cause `close`, and nothing expires.
#[test]
fn a_tree_close_replayed_after_the_deadline_wins_over_expiry() {
    let Some(dir) =
        child("tree_deadline::a_tree_close_replayed_after_the_deadline_wins_over_expiry")
    else {
        return;
    };
    let (root, session) = crashed_with(&dir, TreeOpKind::Close(CloseMode::Graceful));
    paused(async {
        let (engine, still) = restart_after_the_deadline(&dir).await;
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(
            (handoff.expired, handoff.cancelled, handoff.enqueued),
            (0, 1, 0),
            "{handoff:?}"
        );
        assert_stopped(&engine, (&dir, &root), &session, "close").await;
        assert_eq!(engine.trees.live(), 0);
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Fix round 3 (merge finding; ownership §3.8, §6.3, runtime §6.3): an
/// expiry that Store refuses under a tree cancel hands the turn to its
/// dispatcher with the cancel's cause, as the gate's refusal does, so it
/// is cancelled with every harness-process slot still held by unrelated
/// work. The deadline's sweep takes the turn its dispatcher waits a slot
/// for and holds before its Store commit; the tree cancel accepts then and
/// joins that expiry; released, Store refuses the expiry. The cancel's
/// early reply comes within the operation's bound, no slot freed, and the
/// turn ends `cancelled`, cause `cancel`.
#[test]
fn a_refused_expiry_under_a_tree_cancel_settles_without_a_harness_slot() {
    let Some(dir) =
        child("tree_deadline::a_refused_expiry_under_a_tree_cancel_settles_without_a_harness_slot")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        // Unrelated work holds every harness-process slot throughout.
        let slots = u32::try_from(engine.slots.available_permits()).unwrap();
        let occupied = std::sync::Arc::clone(&engine.slots)
            .try_acquire_many_owned(slots)
            .unwrap();
        let dispatcher = tokio::spawn({
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            async move { engine.dispatcher(session).await }
        });
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        tokio::time::advance(DEADLINE).await;
        // The sweep's expiry owns the turn, held before its Store commit.
        engine.faults.granted.notified().await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"force_after_ms":GRACE_MS});
        let bound = Duration::from_millis(GRACE_MS);
        let (reply, ()) = tokio::join!(
            tokio::time::timeout(bound, tree_cancel(&engine, &raw)),
            async {
                // The cancel's owner joined the expiry and awaits the turn.
                engine.faults.tree_cancel_settling.notified().await;
                engine.faults.release.notify_one();
            }
        );
        let reply = reply
            .expect("settled within the operation's bound")
            .unwrap();
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(reply["outcomes"]["cancelled"], 1, "{reply}");
        assert_stopped(&engine, (&dir, &root), &session, "cancel").await;
        assert_eq!(engine.slots.available_permits(), 0, "a slot was freed");
        drop(occupied);
        dispatcher.abort();
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Every harness-process slot held by unrelated work, and `session`'s
/// dispatcher waiting for one.
fn occupied(
    engine: &std::sync::Arc<Engine>,
    session: &SessionId,
) -> (
    tokio::sync::OwnedSemaphorePermit,
    tokio::task::JoinHandle<()>,
) {
    let slots = u32::try_from(engine.slots.available_permits()).unwrap();
    let occupied = std::sync::Arc::clone(&engine.slots)
        .try_acquire_many_owned(slots)
        .unwrap();
    let dispatcher = tokio::spawn({
        let engine = std::sync::Arc::clone(engine);
        let session = session.clone();
        async move {
            let _ = engine.dispatcher(session).await;
        }
    });
    (occupied, dispatcher)
}

/// Fix round 4 #1 (ownership §3.9, runtime §6.3): a tree cancel owner's own
/// cancellation of a queued target, known not committed, is handed to the
/// dispatcher with the cancel's cause, as a gated turn is, so it is
/// cancelled with every harness-process slot still held by unrelated work.
/// The early reply comes within the operation's bound, no slot freed.
#[test]
fn a_rolled_back_tree_cancel_settles_without_a_harness_slot() {
    let Some(dir) =
        child("tree_deadline::a_rolled_back_tree_cancel_settles_without_a_harness_slot")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let (occupied, dispatcher) = occupied(&engine, &session);
        // The owner's commit fails before it writes: known not committed.
        engine.faults.cancel_fails.store(1, Ordering::Release);
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"force_after_ms":GRACE_MS});
        let reply =
            tokio::time::timeout(Duration::from_millis(GRACE_MS), tree_cancel(&engine, &raw))
                .await
                .expect("settled within the operation's bound")
                .unwrap();
        assert_eq!(engine.faults.cancel_fails.load(Ordering::Acquire), 0);
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(reply["outcomes"]["cancelled"], 1, "{reply}");
        assert_stopped(&engine, (&dir, &root), &session, "cancel").await;
        assert_eq!(engine.slots.available_permits(), 0, "a slot was freed");
        drop(occupied);
        dispatcher.abort();
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Fix round 4 #1 (ownership §3.9, runtime §6.3): a plain cancel that a
/// tree cancel joined rolls back, known not committed. The tree cancel's
/// owner steps the turn again and owns it, so it is cancelled with every
/// harness-process slot still held by unrelated work. The plain cancel
/// gets `receipt_not_committed`; the tree cancel's early reply comes within
/// the operation's bound, no slot freed.
#[test]
fn a_joined_plain_cancel_rollback_settles_without_a_harness_slot() {
    let Some(dir) =
        child("tree_deadline::a_joined_plain_cancel_rollback_settles_without_a_harness_slot")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let (occupied, dispatcher) = occupied(&engine, &session);
        // The plain cancel owns the turn, held before its read; its commit
        // then fails before it writes.
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        engine.faults.cancel_fails.store(1, Ordering::Release);
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"force_after_ms":GRACE_MS});
        let (plain, reply) = tokio::join!(super::cancel(&engine, &session, 1), async {
            engine.faults.granted.notified().await;
            let (reply, ()) = tokio::join!(
                tokio::time::timeout(Duration::from_millis(GRACE_MS), tree_cancel(&engine, &raw)),
                async {
                    // The tree cancel's owner joined the plain cancel.
                    engine.faults.tree_cancel_settling.notified().await;
                    engine.faults.release.notify_one();
                }
            );
            reply
        });
        assert_eq!(
            plain.unwrap_err().kind,
            crate::ApiError::RECEIPT_NOT_COMMITTED.kind
        );
        let reply = reply
            .expect("settled within the operation's bound")
            .unwrap();
        assert_eq!(engine.faults.cancel_fails.load(Ordering::Acquire), 0);
        assert_eq!(reply["state"], "done", "{reply}");
        assert_eq!(reply["outcomes"]["cancelled"], 1, "{reply}");
        assert_stopped(&engine, (&dir, &root), &session, "cancel").await;
        assert_eq!(engine.slots.available_permits(), 0, "a slot was freed");
        drop(occupied);
        dispatcher.abort();
        assert!(!engine.store_failed());
        still.release().await;
    });
}
