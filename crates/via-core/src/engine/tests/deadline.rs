//! Ownership O5 through the Engine over a real Store (ownership §6.3,
//! §8.2 step 3): a tree's aggregate deadline is decided in Store's
//! transactions on Core's clock; the tree's timer sweeps the tree's queued
//! turns from Store at the deadline, whatever permit they wait for, until
//! none is left; a claimed head is refused by the submission gate and
//! expired once; receipts after the deadline are refused; one timer lives
//! per tree with unfinished work; a durable close wins; a restart after
//! the deadline fails queued turns; a running turn is clamped.
//!
//! The deadline tests run on a paused clock held still by a [`Still`]: the
//! deadline passes only at the test's `advance`, never while Store answers.

use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use serde_json::{Value, json};
use via_store::RootId;

use super::{
    HANDLE, cancel, child, close, dispatch, event_types, open, resume_raw, run, shutdown,
    stored_envelope,
};
use crate::engine::queue::{Claim, Front};
use crate::engine::{Engine, Receipted};
use crate::{ApiError, SessionId};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
/// The tree deadline of these tests, from the root's open.
pub(super) const DEADLINE: Duration = Duration::from_secs(10);
/// Real time a [`Still`] or a [`spin_until`] lasts at most: a liveness cap
/// for a stuck test, never part of what a test measures.
const CAP: Duration = Duration::from_secs(10);
/// The sweep's longest retry delay: advancing by it runs its next pass.
const RETRY: Duration = Duration::from_secs(5);
/// A second child's handle.
const SECOND: &str = "h_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA";

/// Runs `body` on a current-thread runtime whose clock starts paused.
pub(super) fn paused<T>(body: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(body)
}

/// Keeps the paused clock from auto-advancing while Store answers on its
/// own thread: Tokio does not auto-advance while a blocking task runs
/// (`tokio::time::pause`, "Preventing auto-advance"). Only the test's
/// `advance` moves the clock meanwhile.
pub(super) struct Still {
    stop: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Still {
    pub(super) fn hold() -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let task = tokio::task::spawn_blocking(move || {
            let _ = stopped.recv_timeout(CAP);
        });
        Self { stop, task }
    }

    pub(super) async fn release(self) {
        drop(self.stop);
        self.task.await.unwrap();
    }
}

/// Yields until `ready`, so other tasks and the timer driver run, without
/// moving the paused clock.
pub(super) async fn spin_until(mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(started.elapsed() < CAP, "the condition was never reached");
        tokio::task::yield_now().await;
    }
}

/// Yields `n` times: lets ready tasks reach their next Store request.
async fn yields(n: usize) {
    for _ in 0..n {
        tokio::task::yield_now().await;
    }
}

/// Waits, without moving the clock, until the file `name` exists in `dir`.
#[cfg(feature = "test-failpoints")]
async fn marker(dir: &std::path::Path, name: String) {
    let path = dir.join(name);
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        while !path.exists() {
            assert!(started.elapsed() < CAP, "{path:?} never came");
            std::thread::sleep(Duration::from_millis(1));
        }
    })
    .await
    .unwrap();
}

/// Opens a root with `deadline`; its id and receipt.
pub(super) async fn open_root(engine: &Engine, deadline: Duration) -> (String, Value) {
    let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_children":8},
        "deadline_ms":deadline.as_millis()});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    (receipt["root_id"].as_str().unwrap().to_owned(), receipt)
}

fn root_id(root: &str) -> RootId {
    RootId::try_from(root).unwrap()
}

/// A child of `root` with turn 1 queued under `handle` and `key`; nothing
/// dispatches it.
async fn spawn_child(
    engine: &Engine,
    root: &str,
    (handle, key): (&str, Option<&str>),
) -> Result<Receipted, ApiError> {
    let mut raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":handle,
        "parent":root,"parent_handle":ROOT_HANDLE});
    if let Some(key) = key {
        raw["idempotency_key"] = json!(key);
    }
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.spawn(params, &raw.to_string()).await
}

pub(super) async fn queued_child(engine: &Engine, root: &str) -> SessionId {
    spawn_child(engine, root, (HANDLE, None))
        .await
        .unwrap()
        .enqueued
        .unwrap()
        .0
}

/// [`spawn_child`] on its own task.
fn spawning(
    engine: &Arc<Engine>,
    root: &str,
    handle: &'static str,
) -> tokio::task::JoinHandle<Result<Receipted, ApiError>> {
    let engine = Arc::clone(engine);
    let root = root.to_owned();
    tokio::spawn(async move { spawn_child(&engine, &root, (handle, None)).await })
}

/// `session`'s dispatcher on its own task.
fn dispatching(engine: &Arc<Engine>, session: &SessionId) -> tokio::task::JoinHandle<()> {
    let engine = Arc::clone(engine);
    let session = session.clone();
    tokio::spawn(async move { dispatch(&engine, &session).await })
}

/// The tree's queued turns, as Store counts them.
async fn queued(engine: &Engine, root: &str) -> u32 {
    engine
        .store
        .public()
        .root_status(&root_id(root))
        .await
        .unwrap()
        .unwrap()
        .queued_turns
}

/// Yields until the tree has `n` queued turns, without moving the clock.
pub(super) async fn until_queued(engine: &Engine, root: &str, n: u32) {
    let started = std::time::Instant::now();
    while queued(engine, root).await != n {
        assert!(started.elapsed() < CAP, "the tree never had {n} queued");
        tokio::task::yield_now().await;
    }
}

/// The timer's sweep found nothing more: its next pass ends it.
pub(super) async fn swept(engine: &Engine) {
    tokio::time::advance(RETRY).await;
    spin_until(|| engine.trees.live() == 0).await;
}

/// The root's notices as `(child, state, failure_class)`.
pub(super) async fn notices(engine: &Engine, root: &str) -> Vec<(String, String, Value)> {
    let params = json!({"parent":root,"after":0,"limit":1000});
    let page = engine
        .mailbox(serde_json::from_value(params).unwrap())
        .await
        .unwrap();
    page["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|notice| {
            (
                notice["child"].as_str().unwrap().to_owned(),
                notice["state"].as_str().unwrap().to_owned(),
                notice["failure_class"].clone(),
            )
        })
        .collect()
}

/// `session`'s turn 1 expired: `failed(deadline_tree)`, never submitted,
/// `cancel` null, one `turn.ended`.
pub(super) async fn assert_failed_never_submitted(engine: &Engine, session: &SessionId) {
    assert_eq!(
        event_types(engine, session).await,
        ["turn.queued", "turn.ended"]
    );
    let envelope = stored_envelope(engine, session, 1).await;
    assert_eq!(
        (
            &envelope["state"],
            &envelope["failure"]["class"],
            &envelope["cancel"],
            &envelope["timestamps"]["submitted_at"],
        ),
        (
            &json!("failed"),
            &json!("deadline_tree"),
            &Value::Null,
            &Value::Null
        ),
        "{envelope}"
    );
}

/// [`assert_failed_never_submitted`], and the root's only notice is its.
async fn assert_expired(engine: &Engine, root: &str, session: &SessionId) {
    assert_failed_never_submitted(engine, session).await;
    assert_eq!(
        notices(engine, root).await,
        [(
            session.as_str().to_owned(),
            "failed".to_owned(),
            json!("deadline_tree")
        )]
    );
}

/// Roadmap O5: a head claimed by its dispatcher when the deadline passes is
/// refused by the Store's submission gate, whose transaction reads the
/// clock, and expired once by its dispatcher, never submitted; the timer's
/// sweep leaves the claimed head alone and then ends.
#[test]
fn a_head_claimed_at_the_deadline_is_resolved_once_never_submitted() {
    let Some(root_dir) =
        child("deadline::a_head_claimed_at_the_deadline_is_resolved_once_never_submitted")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        assert_eq!(engine.trees.live(), 1);
        engine
            .faults
            .hold_before_grant
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(
            async { engine.dispatcher(session.clone()).await.unwrap() },
            async {
                engine.faults.grant_paused.notified().await;
                tokio::time::advance(DEADLINE).await;
                engine.faults.grant_release.notify_one();
            }
        );
        assert_expired(&engine, &root, &session).await;
        assert!(!engine.store_failed());
        swept(&engine).await;
        still.release().await;
    });
}

/// Roadmap O5: after the deadline a spawn and a resume are refused
/// `tree_deadline_passed` with the tree's `deadline_at`, writing nothing;
/// a keyed retry of a spawn made before it replays its receipt, which
/// carries `effective.tree_deadline_at`.
#[test]
fn receipts_after_the_deadline_are_refused_and_a_keyed_spawn_replays() {
    let Some(root_dir) =
        child("deadline::receipts_after_the_deadline_are_refused_and_a_keyed_spawn_replays")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, opened) = open_root(&engine, DEADLINE).await;
        let deadline_at = opened["deadline_at"].clone();
        assert!(deadline_at.is_string(), "{opened}");
        let first = spawn_child(&engine, &root, (HANDLE, Some("k1")))
            .await
            .unwrap();
        assert_eq!(
            first.receipt["effective"]["tree_deadline_at"], deadline_at,
            "{}",
            first.receipt
        );
        let session = first.enqueued.clone().unwrap().0;
        tokio::time::advance(DEADLINE).await;
        spin_until(|| engine.trees.live() == 0).await;
        let replayed = spawn_child(&engine, &root, (HANDLE, Some("k1")))
            .await
            .unwrap();
        assert_eq!(replayed.receipt, first.receipt);
        assert_eq!(replayed.enqueued, None);
        let late = "h_LLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLLA";
        let refused = spawn_child(&engine, &root, (late, Some("k2")))
            .await
            .err()
            .unwrap();
        let (params, raw) = resume_raw(&session, None);
        let resumed = engine.resume(params, &raw).await.err().unwrap();
        for error in [refused, resumed] {
            assert_eq!(
                (error.kind, &error.data()["deadline_at"]),
                ("tree_deadline_passed", &deadline_at),
                "{:?}",
                error.data()
            );
        }
        let status = engine
            .store
            .public()
            .root_status(&root_id(&root))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((status.queued_turns, status.running_turns), (0, 0));
        assert_eq!(event_types(&engine, &session).await.len(), 2);
        assert_eq!(engine.trees.live(), 0);
        still.release().await;
    });
}

/// Ownership §3.2 (fix round 1 #14, #8): a `deadline_ms` that is not a
/// positive integer, or that ends after year 9999, is `invalid_params`
/// naming it, and opens nothing; a keyed retry replays the original
/// `deadline_at`.
#[test]
fn a_root_deadline_that_is_not_a_positive_integer_is_refused_by_name() {
    let Some(root_dir) =
        child("deadline::a_root_deadline_that_is_not_a_positive_integer_is_refused_by_name")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        for deadline in [
            json!(0),
            json!(-1),
            json!(1.5),
            json!("10"),
            Value::Null,
            json!(253_402_300_799_999_u64),
        ] {
            let raw = json!({"handle":ROOT_HANDLE,"deadline_ms":deadline});
            let params = serde_json::from_value(raw.clone()).unwrap();
            let error = engine
                .root_open(params, &raw.to_string())
                .await
                .err()
                .unwrap();
            assert_eq!(
                (error.kind, &error.data()["field"]),
                ("invalid_params", &json!("deadline_ms")),
                "{deadline}"
            );
        }
        let (_, opened) = open_root(&engine, Duration::from_millis(1)).await;
        assert!(opened["deadline_at"].is_string(), "{opened}");
        // Fix round 1 #8: a keyed retry replays the original `deadline_at`,
        // taken with the first receipt, not converted again.
        let raw = json!({"handle":ROOT_HANDLE,"deadline_ms":60_000,"idempotency_key":"k"});
        let first = engine
            .root_open(
                serde_json::from_value(raw.clone()).unwrap(),
                &raw.to_string(),
            )
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let replayed = engine
            .root_open(
                serde_json::from_value(raw.clone()).unwrap(),
                &raw.to_string(),
            )
            .await
            .unwrap();
        assert_eq!(replayed, first);
    });
}

/// Roadmap O5 timers, on the paused clock: roots with deadlines and no
/// work arm none; a tree that gains a queued turn arms one and a second
/// turn shares it; a caller's cancel of one leaves it for the other, whose
/// natural end disarms it; a resume rearms it and a close disarms it.
#[test]
fn a_tree_has_a_live_timer_only_while_it_has_unfinished_work() {
    let Some(root_dir) =
        child("deadline::a_tree_has_a_live_timer_only_while_it_has_unfinished_work")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        for _ in 0..1000 {
            open_root(&engine, DEADLINE).await;
        }
        assert_eq!(engine.trees.live(), 0);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let first = queued_child(&engine, &root).await;
        assert_eq!(engine.trees.live(), 1);
        let second = spawn_child(&engine, &root, (SECOND, None))
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        assert_eq!(engine.trees.live(), 1);
        let cancelled = cancel(&engine, &first, 1).await.unwrap();
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        yields(100).await;
        assert_eq!(engine.trees.live(), 1, "the second child is still queued");
        // Its natural end: the dispatcher runs it and its launch fails.
        dispatch(&engine, &second).await;
        spin_until(|| engine.trees.live() == 0).await;
        let (params, raw) = resume_raw(&first, None);
        engine.resume(params, &raw).await.unwrap();
        assert_eq!(engine.trees.live(), 1, "a resume rearms the timer");
        let (closed, ()) = tokio::join!(close(&engine, &first, None), async {
            spin_until(|| {
                engine
                    .slot(&first)
                    .is_some_and(|slot| slot.close_watch().is_some())
            })
            .await;
            dispatch(&engine, &first).await;
        });
        assert_eq!(closed.unwrap()["state"], "closed");
        spin_until(|| engine.trees.live() == 0).await;
        // No deadline passed: nothing expired.
        assert!(
            notices(&engine, &root)
                .await
                .iter()
                .all(|notice| notice.2 != json!("deadline_tree"))
        );
        // The failed launch leaves its anchor's owner unproved here.
        let report = shutdown(&engine).await;
        assert!(
            !report.store_failed && report.unresolved_turns == 0,
            "{report:?}"
        );
        still.release().await;
    });
}

/// Fix round 1 #4: a timer armed for a tree whose work already resolved,
/// as when its turn ends before the timer first runs, reads the tree
/// settled at its start and is disarmed, with no resolution to wake it.
#[test]
fn a_timer_whose_tree_settled_before_it_ran_is_disarmed() {
    let Some(root_dir) = child("deadline::a_timer_whose_tree_settled_before_it_ran_is_disarmed")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let root = root_id(&root);
        let deadline = engine.store.root(&root).await.unwrap().unwrap().deadline_ms;
        assert!(deadline.is_some());
        engine.arm_tree(&root, deadline);
        assert_eq!(engine.trees.live(), 1);
        spin_until(|| engine.trees.live() == 0).await;
        still.release().await;
    });
}

/// Fix round 1 #3: a child committed before the deadline but published to
/// Core only after the timer fired is still expired: the sweep reads the
/// tree's queued turns from Store and repeats until none is left.
#[test]
fn a_receipt_published_after_the_timer_fired_is_still_expired() {
    let Some(root_dir) =
        child("deadline::a_receipt_published_after_the_timer_fired_is_still_expired")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let first = queued_child(&engine, &root).await;
        engine.faults.hold_published.store(true, Ordering::Release);
        let late = spawning(&engine, &root, SECOND);
        // Committed before the deadline, not yet published.
        engine.faults.granted.notified().await;
        assert_eq!(queued(&engine, &root).await, 2);
        tokio::time::advance(DEADLINE).await;
        until_queued(&engine, &root, 1).await;
        engine.faults.release.notify_one();
        let second = late.await.unwrap().unwrap().enqueued.unwrap().0;
        tokio::time::advance(RETRY).await;
        until_queued(&engine, &root, 0).await;
        assert_failed_never_submitted(&engine, &first).await;
        assert_failed_never_submitted(&engine, &second).await;
        assert_eq!(notices(&engine, &root).await.len(), 2);
        assert!(!engine.store_failed());
        swept(&engine).await;
        still.release().await;
    });
}

/// Fix round 1 #3: a receipt racing the timer's disarm is covered. A
/// second child commits, unpublished, while the first ends naturally (its
/// launch fails): the timer's settled read, on the resolution, finds the
/// second child's queued turn in Store and keeps the timer, which the
/// publication then marks; at the deadline the second child expires.
#[test]
fn a_receipt_racing_the_disarm_still_expires() {
    let Some(root_dir) = child("deadline::a_receipt_racing_the_disarm_still_expires") else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let first = queued_child(&engine, &root).await;
        engine.faults.hold_published.store(true, Ordering::Release);
        let late = spawning(&engine, &root, SECOND);
        engine.faults.granted.notified().await;
        let ended = dispatching(&engine, &first);
        // The first child's turn ends; its resolution wakes the timer.
        let started = std::time::Instant::now();
        loop {
            let status = engine
                .store
                .public()
                .root_status(&root_id(&root))
                .await
                .unwrap()
                .unwrap();
            if (status.queued_turns, status.running_turns) == (1, 0) {
                break;
            }
            assert!(started.elapsed() < CAP, "the first child never ended");
            tokio::task::yield_now().await;
        }
        yields(100).await;
        assert_eq!(engine.trees.live(), 1, "the second child's turn is queued");
        engine.faults.release.notify_one();
        let second = late.await.unwrap().unwrap().enqueued.unwrap().0;
        ended.await.unwrap();
        assert_eq!(engine.trees.live(), 1);
        tokio::time::advance(DEADLINE).await;
        until_queued(&engine, &root, 0).await;
        assert_failed_never_submitted(&engine, &second).await;
        assert!(notices(&engine, &root).await.contains(&(
            second.as_str().to_owned(),
            "failed".to_owned(),
            json!("deadline_tree")
        )));
        swept(&engine).await;
        still.release().await;
    });
}

/// Critical review #2: the `touched` safeguard. The tree's only turn ends
/// and the timer's read finds the tree settled; held there, before it
/// disarms, a second child's receipt is published, which only marks the
/// live timer. Released, the timer sees the mark and stays armed, and at
/// the deadline the second child expires.
#[test]
fn a_receipt_after_a_settled_read_keeps_the_timer() {
    let Some(root_dir) = child("deadline::a_receipt_after_a_settled_read_keeps_the_timer") else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let first = queued_child(&engine, &root).await;
        engine.faults.hold_settled.store(true, Ordering::Release);
        // Its natural end (its launch fails) wakes the timer, whose read
        // finds the tree settled.
        dispatch(&engine, &first).await;
        engine.faults.granted.notified().await;
        let second = spawn_child(&engine, &root, (SECOND, None))
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        engine.faults.release.notify_one();
        yields(100).await;
        assert_eq!(engine.trees.live(), 1, "the receipt kept the timer");
        tokio::time::advance(DEADLINE).await;
        until_queued(&engine, &root, 0).await;
        assert_failed_never_submitted(&engine, &second).await;
        swept(&engine).await;
        still.release().await;
    });
}

/// Critical review #1, round 2 (runtime §2): a tree timer's panic is an
/// internal fault, never retried. After it, the timer is gone and not
/// armed again, the daemon is latched (`store_failed`, the failure
/// `commit_uncertain` at scope `daemon`, naming `affected`), the session's
/// turn is `Waiting`, owned by no one, nothing was written for it, the
/// latch's force path settles the queue, and final shutdown reports one
/// failed task and is not clean.
async fn assert_escalated(engine: &Engine, session: &SessionId, affected: Value) {
    spin_until(|| engine.trees.failed() == 1).await;
    yields(100).await;
    assert_eq!(engine.trees.live(), 0, "not armed again");
    assert_eq!(engine.health(), "store_failed");
    let latched = engine.latched_failure().unwrap();
    assert_eq!(
        (
            &latched["kind"],
            &latched["scope"],
            &latched["affected"]["addresses"]
        ),
        (&json!("commit_uncertain"), &json!("daemon"), &affected),
        "{latched}"
    );
    let slot = engine.slot(session).unwrap();
    assert!(
        matches!(slot.front(), Front::Turn(_, Claim::Waiting)),
        "nothing is left owned by the dead timer"
    );
    assert_eq!(event_types(engine, session).await, ["turn.queued"]);
    // The latch raised force: the dispatcher's force path settles the
    // queue without writing.
    dispatch(engine, session).await;
    let report = shutdown(engine).await;
    assert!(
        report.store_failed && report.failed_tasks == 1 && report.unjoined_dispatchers == 0,
        "{report:?}"
    );
    assert!(!report.is_clean());
    assert_eq!(event_types(engine, session).await, ["turn.queued"]);
}

/// [`assert_escalated`] for a timer that panics before it claims a turn,
/// at its first settlement read.
#[test]
fn a_timer_panic_before_its_claim_latches_and_is_not_retried() {
    let Some(root_dir) =
        child("deadline::a_timer_panic_before_its_claim_latches_and_is_not_retried")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        engine.faults.timer_panics.store(1, Ordering::Release);
        let session = queued_child(&engine, &root).await;
        assert_escalated(&engine, &session, json!([])).await;
        still.release().await;
    });
}

/// [`assert_escalated`] for a timer that panics at the deadline right
/// after its sweep took the turn `Cancelling{expiry}`: the guard releases
/// the turn to `Waiting` after the latch.
#[test]
fn a_timer_panic_after_its_claim_releases_the_turn_and_latches() {
    let Some(root_dir) =
        child("deadline::a_timer_panic_after_its_claim_releases_the_turn_and_latches")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        engine.faults.expiry_panics.store(1, Ordering::Release);
        tokio::time::advance(DEADLINE).await;
        let turn = format!("{}/1", session.as_str());
        assert_escalated(&engine, &session, json!([turn])).await;
        still.release().await;
    });
}

/// Fix round 1 #5: an expiry whose read fails is retried by the timer
/// after a backoff, with no dispatcher and no permit, and then expires the
/// turn; the failed read writes nothing and latches nothing.
#[test]
fn an_expiry_whose_read_fails_is_retried_without_a_permit() {
    let Some(root_dir) = child("deadline::an_expiry_whose_read_fails_is_retried_without_a_permit")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        engine.faults.cancel_read_fails.store(1, Ordering::Release);
        tokio::time::advance(DEADLINE).await;
        spin_until(|| engine.faults.cancel_read_fails.load(Ordering::Acquire) == 0).await;
        yields(100).await;
        assert_eq!(queued(&engine, &root).await, 1, "the first attempt failed");
        tokio::time::advance(RETRY).await;
        until_queued(&engine, &root, 0).await;
        assert_expired(&engine, &root, &session).await;
        assert!(!engine.store_failed());
        swept(&engine).await;
        still.release().await;
    });
}

/// Ownership §6.3, design §6: with the deadline passed under a drain, the
/// timer still expires the tree's queued turn.
#[test]
fn a_drain_with_an_armed_timer_still_expires_the_queued_turn() {
    let Some(root_dir) =
        child("deadline::a_drain_with_an_armed_timer_still_expires_the_queued_turn")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let drain = serde_json::from_value(json!({"drain":true})).unwrap();
        engine.request_stop(&drain).await.unwrap();
        tokio::time::advance(DEADLINE).await;
        until_queued(&engine, &root, 0).await;
        assert_expired(&engine, &root, &session).await;
        swept(&engine).await;
        // No dispatcher ran here, so one is reported unstarted.
        let report = shutdown(&engine).await;
        assert!(
            !report.store_failed && report.unresolved_turns == 0,
            "{report:?}"
        );
        still.release().await;
    });
}

/// Design §6: under force a tree's queued turn is cancelled, not expired,
/// and its timer is disarmed; a later deadline writes nothing.
#[test]
fn force_with_an_armed_timer_cancels_the_queued_turn() {
    let Some(root_dir) = child("deadline::force_with_an_armed_timer_cancels_the_queued_turn")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        engine.request_stop(&super::force()).await.unwrap();
        dispatch(&engine, &session).await;
        spin_until(|| engine.trees.live() == 0).await;
        tokio::time::advance(DEADLINE).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(
            (&envelope["state"], &envelope["failure"]),
            (&json!("cancelled"), &Value::Null),
            "{envelope}"
        );
        assert!(shutdown(&engine).await.is_clean());
        still.release().await;
    });
}

/// Final shutdown ends an armed timer without writing.
#[test]
fn shutdown_ends_an_armed_timer_without_writing() {
    let Some(root_dir) = child("deadline::shutdown_ends_an_armed_timer_without_writing") else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        assert_eq!(engine.trees.live(), 1);
        shutdown(&engine).await;
        assert_eq!(engine.trees.live(), 0);
        assert_eq!(event_types(&engine, &session).await, ["turn.queued"]);
        still.release().await;
    });
}

/// Roadmap O5, stop wins over expiry live: a plain `close` committed before
/// the deadline leaves the queued turn to the close, which ends it
/// `cancelled` (cause `close`), not `deadline_tree`.
#[test]
fn a_plain_close_committed_before_the_deadline_wins_over_expiry() {
    let Some(root_dir) =
        child("deadline::a_plain_close_committed_before_the_deadline_wins_over_expiry")
    else {
        return;
    };
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let (closed, ()) = tokio::join!(close(&engine, &session, None), async {
            spin_until(|| {
                engine
                    .slot(&session)
                    .is_some_and(|slot| slot.close_watch().is_some())
            })
            .await;
            tokio::time::advance(DEADLINE).await;
            dispatch(&engine, &session).await;
        });
        let closed = closed.unwrap();
        assert_eq!(
            (&closed["state"], &closed["cancelled_turns"]),
            (&json!("closed"), &json!([format!("{session}/1")])),
            "{closed}"
        );
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(
            (&envelope["state"], &envelope["failure"]),
            (&json!("cancelled"), &Value::Null),
            "{envelope}"
        );
        assert_eq!(
            notices(&engine, &root).await,
            [(
                session.as_str().to_owned(),
                "cancelled".to_owned(),
                Value::Null
            )]
        );
        swept(&engine).await;
        still.release().await;
    });
}

/// Roadmap O5 restart (ownership §8.2 step 3): a daemon restarted after the
/// deadline fails a tree's queued turn `failed(deadline_tree)` before
/// admission, with its notice, and arms no timer; a durably `closing`
/// session's queued turn goes to its close instead (stop wins on restart).
#[test]
fn a_restart_after_the_deadline_fails_queued_turns_before_admission() {
    let Some(root_dir) =
        child("deadline::a_restart_after_the_deadline_fails_queued_turns_before_admission")
    else {
        return;
    };
    let (root, queued, closing) = run(async {
        let earlier = open(&root_dir);
        let (root, _) = open_root(&earlier, DEADLINE).await;
        let queued = queued_child(&earlier, &root).await;
        let closing = spawn_child(&earlier, &root, (SECOND, None))
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        earlier
            .store
            .commit_closing(via_store::ClosingRecord {
                session_id: closing.clone(),
                operation: None,
            })
            .await
            .unwrap();
        (root, queued, closing)
    });
    paused(async {
        let engine = open(&root_dir);
        tokio::time::advance(DEADLINE + Duration::from_secs(1)).await;
        let still = Still::hold();
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(
            (
                handoff.expired,
                handoff.cancelled,
                handoff.closed,
                handoff.enqueued
            ),
            (1, 1, 1, 0),
            "{handoff:?}"
        );
        assert_eq!(engine.trees.live(), 0);
        assert_eq!(
            event_types(&engine, &closing).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let envelope = stored_envelope(&engine, &closing, 1).await;
        assert_eq!(envelope["state"], "cancelled", "{envelope}");
        let mut seen = notices(&engine, &root).await;
        seen.sort_by(|a, b| a.0.cmp(&b.0));
        let mut expected = vec![
            (
                queued.as_str().to_owned(),
                "failed".to_owned(),
                json!("deadline_tree"),
            ),
            (
                closing.as_str().to_owned(),
                "cancelled".to_owned(),
                Value::Null,
            ),
        ];
        expected.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(seen, expected);
        assert_failed_never_submitted(&engine, &queued).await;
        still.release().await;
    });
}

/// A fake script for turn 1 of `prompt`: accepted, then the agent waits at
/// the gate `prompt` until Core's deadline ends the turn.
fn hangs(prompt: &str) -> Value {
    json!({"expected_request":{"type":"start","prompt":prompt},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":"fake-turn-1"}},
        {"action":"gate","name":prompt}]})
}

/// Roadmap O5 (ownership §6.3), on the paused clock: an accepted, running
/// child ends `failed(deadline_tree)` with `cancel` filled when its tree's
/// deadline is earlier than its own wall deadline, and `deadline_wall`
/// when its own is earlier; the notice carries the class. The clock moves
/// only once the turn is accepted.
#[test]
fn a_running_child_ends_at_the_earlier_of_its_tree_and_wall_deadlines() {
    let Some(root_dir) =
        child("deadline::a_running_child_ends_at_the_earlier_of_its_tree_and_wall_deadlines")
    else {
        return;
    };
    let scenario = json!({"profile":super::steer_profile(&json!({})),
        "scripts":[hangs("tree"), hangs("wall")]});
    let sync = root_dir.join("sync");
    paused(async {
        let engine = super::open_fake(&root_dir, &scenario);
        for (prompt, tree, wall, class) in [
            ("tree", DEADLINE, None, "deadline_tree"),
            (
                "wall",
                Duration::from_secs(600),
                Some(15_000),
                "deadline_wall",
            ),
        ] {
            let still = Still::hold();
            let opened = tokio::time::Instant::now();
            let (root, _) = open_root(&engine, tree).await;
            let mut raw = json!({"harness":"fake","model":"fake","prompt":prompt,
                "handle":HANDLE,"parent":root,"parent_handle":ROOT_HANDLE});
            if let Some(wall) = wall {
                raw["deadlines"] = json!({"wall_ms":wall});
            }
            let params = serde_json::from_value(raw.clone()).unwrap();
            let receipted = engine.spawn(params, &raw.to_string()).await.unwrap();
            let session = receipted.enqueued.unwrap().0;
            // Unbounded on the clock: the stop's own grace periods run on it.
            let running = {
                let engine = Arc::clone(&engine);
                let session = session.clone();
                tokio::spawn(async move { engine.dispatcher(session).await.unwrap() })
            };
            // Acceptance barrier: the vendor accepted and Core recorded it.
            // The launch polls on the clock, which moves 1 ms a step,
            // far from either deadline, until then.
            let entered = sync.join(format!("{prompt}.entered"));
            let started = std::time::Instant::now();
            while !entered.exists()
                || !event_types(&engine, &session)
                    .await
                    .iter()
                    .any(|kind| kind == "turn.started")
            {
                assert!(started.elapsed() < CAP, "the turn was never accepted");
                tokio::time::advance(Duration::from_millis(1)).await;
                tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_millis(1)))
                    .await
                    .unwrap();
            }
            assert!(
                tokio::time::Instant::now() - opened < Duration::from_secs(5),
                "{prompt}: the launch took most of the tree's deadline"
            );
            // Only now may the clock move, to the earlier deadline first.
            still.release().await;
            running.await.unwrap();
            let envelope = stored_envelope(&engine, &session, 1).await;
            assert_eq!(
                (
                    &envelope["failure"]["class"],
                    envelope["cancel"].is_object()
                ),
                (&json!(class), true),
                "{prompt}: {envelope}"
            );
            assert_eq!(
                notices(&engine, &root).await,
                [(
                    session.as_str().to_owned(),
                    "failed".to_owned(),
                    json!(class)
                )],
                "{prompt}"
            );
        }
    });
}

/// Store failpoints: the writer held at a read, the submission held before
/// its commit, and the expiry write failed.
#[cfg(feature = "test-failpoints")]
pub(super) mod barriers {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::super::{
        FAILPOINT_TOKEN, child, dispatch, fail_first, open, pause_first, resume_raw, run,
    };
    use super::{
        DEADLINE, HANDLE, RETRY, Still, assert_expired, dispatching, marker, open_root, paused,
        queued, queued_child, root_id, spawning, swept, until_queued, yields,
    };
    use crate::engine::Engine;

    /// Store's writer thread hits this before each read it serves; armed
    /// with `pause`, it holds that read, and so every Store request.
    pub(in crate::engine::tests) const READ: &str = "store.read.delay_ms";
    /// Core's submission, after its preparation, before its Store commit.
    const SUBMIT: &str = "core.submit.before_commit";
    /// Store's expiry write, before its commit.
    const EXPIRY: &str = "store.commit.tree_expiry";
    /// The failpoints' poll of a release file, on the clock.
    const POLL: std::time::Duration = std::time::Duration::from_millis(5);
    /// Core's pause before a same-sequence retry (design §7.2 rows 7, 9).
    const RETRY_BEFORE: &str = "core.retry.before";
    /// A writer that finds the session head held acknowledges here.
    const CONTENDED: &str = "core.head.contended";

    /// Arms `point`'s `occurrence` with `action` in `dir`.
    fn arm(dir: &Path, point: &str, occurrence: u64, action: &str) {
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":occurrence,"action":action});
        std::fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    }

    /// Holds Store's writer at its next read, made here, until [`unhold`];
    /// that read's occurrence. Requests sent meanwhile wait behind it.
    pub(in crate::engine::tests) async fn hold_writer(
        engine: &Arc<Engine>,
        dir: &Path,
        root: &str,
    ) -> u64 {
        let read = engine.store.read_count() + 1;
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":read,"action":"pause"});
        std::fs::write(dir.join(format!("{READ}.json")), command.to_string()).unwrap();
        let reader = Arc::clone(engine);
        let root = root_id(root);
        tokio::spawn(async move {
            let _ = reader.store.public().root_status(&root).await;
        });
        marker(dir, format!("{READ}.{read}.ack")).await;
        read
    }

    pub(in crate::engine::tests) fn release(dir: &Path, point: &str, occurrence: u64) {
        std::fs::write(dir.join(format!("{point}.{occurrence}.release")), b"").unwrap();
    }

    /// Fix round 1 #1: a submission prepared before the deadline whose
    /// commit reaches Store after it is refused by the gate, which reads
    /// the clock in its transaction, and the turn expires unsubmitted.
    #[test]
    fn a_deadline_crossed_while_core_prepares_a_submission_refuses_it() {
        let Some(root_dir) = child(
            "deadline::barriers::a_deadline_crossed_while_core_prepares_a_submission_refuses_it",
        ) else {
            return;
        };
        let points = pause_first(&root_dir, SUBMIT);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            let running = dispatching(&engine, &session);
            marker(&points, format!("{SUBMIT}.1.ack")).await;
            tokio::time::advance(DEADLINE).await;
            release(&points, SUBMIT, 1);
            tokio::time::advance(POLL).await;
            running.await.unwrap();
            assert_expired(&engine, &root, &session).await;
            assert!(!engine.store_failed());
            swept(&engine).await;
            still.release().await;
        });
    }

    /// Fix round 1 #1: a submission sent before the deadline but served
    /// by Store after it, behind a backlog, is refused by the gate.
    #[test]
    fn a_deadline_crossed_while_a_submission_waits_for_store_refuses_it() {
        let Some(root_dir) = child(
            "deadline::barriers::a_deadline_crossed_while_a_submission_waits_for_store_refuses_it",
        ) else {
            return;
        };
        let points = pause_first(&root_dir, SUBMIT);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            let running = dispatching(&engine, &session);
            marker(&points, format!("{SUBMIT}.1.ack")).await;
            let read = hold_writer(&engine, &points, &root).await;
            release(&points, SUBMIT, 1);
            tokio::time::advance(POLL).await;
            // The submission's commit now waits behind the held read.
            yields(100).await;
            tokio::time::advance(DEADLINE).await;
            release(&points, READ, read);
            running.await.unwrap();
            assert_expired(&engine, &root, &session).await;
            assert!(!engine.store_failed());
            swept(&engine).await;
            still.release().await;
        });
    }

    /// Fix round 1 #2: a spawn sent before the deadline but served by
    /// Store after it, behind a backlog, is refused `tree_deadline_passed`
    /// and writes nothing.
    #[test]
    fn a_spawn_served_after_the_deadline_is_refused() {
        let Some(root_dir) =
            child("deadline::barriers::a_spawn_served_after_the_deadline_is_refused")
        else {
            return;
        };
        let points = super::super::wake::counted(&root_dir, &[]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, opened) = open_root(&engine, DEADLINE).await;
            engine.faults.hold_receipt.store(true, Ordering::Release);
            let late = spawning(&engine, &root, HANDLE);
            engine.faults.granted.notified().await;
            let read = hold_writer(&engine, &points, &root).await;
            engine.faults.release.notify_one();
            // The spawn's commit now waits behind the held read.
            yields(100).await;
            tokio::time::advance(DEADLINE).await;
            release(&points, READ, read);
            let error = late.await.unwrap().err().unwrap();
            assert_eq!(
                (error.kind, &error.data()["deadline_at"]),
                ("tree_deadline_passed", &opened["deadline_at"]),
            );
            assert_eq!(queued(&engine, &root).await, 0);
            assert_eq!(engine.trees.live(), 0);
            still.release().await;
        });
    }

    /// Fix round 1 #6, #15 (runtime §7.2 row 9): an expiry write that did
    /// not commit is retried once at the same sequence; the retry commits
    /// and the failure is scoped to the turn.
    #[test]
    fn an_expiry_write_that_fails_once_is_retried() {
        let Some(root_dir) =
            child("deadline::barriers::an_expiry_write_that_fails_once_is_retried")
        else {
            return;
        };
        let _points = fail_first(&root_dir, EXPIRY);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            tokio::time::advance(DEADLINE).await;
            until_queued(&engine, &root, 0).await;
            assert_expired(&engine, &root, &session).await;
            assert!(!engine.store_failed());
            let failure = engine.store_failure_status().unwrap();
            assert_eq!(failure["scope"], "turn", "{failure}");
            swept(&engine).await;
            still.release().await;
        });
    }

    /// Fix round 1 #6, #15 (runtime §7.2): an expiry write whose retry
    /// fails too escalates: the daemon latches, the turn stays queued, and
    /// the timer stops.
    #[test]
    fn an_expiry_write_whose_retry_fails_latches() {
        let Some(root_dir) = child("deadline::barriers::an_expiry_write_whose_retry_fails_latches")
        else {
            return;
        };
        let points = fail_first(&root_dir, EXPIRY);
        let command =
            json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io","persist":true});
        std::fs::write(points.join(format!("{EXPIRY}.json")), command.to_string()).unwrap();
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            tokio::time::advance(DEADLINE).await;
            super::spin_until(|| engine.store_failed()).await;
            assert!(points.join(format!("{EXPIRY}.2.ack")).exists());
            assert!(!points.join(format!("{EXPIRY}.3.ack")).exists());
            let failure = engine.store_failure_status().unwrap();
            assert_eq!(failure["scope"], "daemon", "{failure}");
            assert_eq!(queued(&engine, &root).await, 1);
            assert_eq!(
                super::super::event_types(&engine, &session).await,
                ["turn.queued"]
            );
            tokio::time::advance(RETRY).await;
            super::spin_until(|| engine.trees.live() == 0).await;
            still.release().await;
        });
    }

    /// Fix round 2 R6 (runtime §7.2 row 9): an expiry write that did not
    /// commit is retried holding the session head, with the same record. A
    /// resume of the same session sent while the retry is paused blocks on
    /// the head (`core.head.contended`) and goes on only once the expiry is
    /// durable, when Store refuses it after the deadline; the expiry's
    /// `turn.ended` takes the first attempt's sequence, right after
    /// `turn.queued`.
    #[test]
    fn an_expiry_retry_holds_the_head_against_a_contending_writer() {
        let Some(root_dir) =
            child("deadline::barriers::an_expiry_retry_holds_the_head_against_a_contending_writer")
        else {
            return;
        };
        let points = fail_first(&root_dir, EXPIRY);
        arm(&points, RETRY_BEFORE, 1, "pause");
        arm(&points, CONTENDED, 1, "fail_io");
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, opened) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            tokio::time::advance(DEADLINE).await;
            marker(&points, format!("{RETRY_BEFORE}.1.ack")).await;
            let contender = {
                let engine = Arc::clone(&engine);
                let session = session.clone();
                tokio::spawn(async move {
                    let (params, raw) = resume_raw(&session, None);
                    engine.resume(params, &raw).await
                })
            };
            marker(&points, format!("{CONTENDED}.1.ack")).await;
            yields(100).await;
            assert!(!contender.is_finished(), "the resume waits for the head");
            assert_eq!(queued(&engine, &root).await, 1, "the retry is paused");
            release(&points, RETRY_BEFORE, 1);
            tokio::time::advance(POLL).await;
            let error = contender.await.unwrap().err().unwrap();
            assert_eq!(
                (error.kind, &error.data()["deadline_at"]),
                ("tree_deadline_passed", &opened["deadline_at"]),
            );
            assert_expired(&engine, &root, &session).await;
            assert!(!engine.store_failed());
            let failure = engine.store_failure_status().unwrap();
            assert_eq!(failure["scope"], "turn", "{failure}");
            swept(&engine).await;
            still.release().await;
        });
    }

    /// Fix round 2 N1: a failed settlement read is retried after a backoff,
    /// not left for a later resolution. The tree's last turn ends, the
    /// timer's read of its settlement fails, and no resolution follows: the
    /// retried read disarms the timer long before the deadline.
    #[test]
    fn a_failed_final_settlement_read_is_retried_and_disarms_the_timer() {
        let Some(root_dir) = child(
            "deadline::barriers::a_failed_final_settlement_read_is_retried_and_disarms_the_timer",
        ) else {
            return;
        };
        let _points = super::super::wake::counted(&root_dir, &[]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let reads = engine.store.read_count();
            let session = queued_child(&engine, &root).await;
            // The timer's first read, at its start, found the turn queued.
            super::spin_until(|| engine.store.read_count() > reads).await;
            yields(100).await;
            assert_eq!(engine.trees.live(), 1);
            engine.faults.settled_unread.store(1, Ordering::Release);
            // The turn's natural end (its launch fails) wakes the timer,
            // whose settlement read fails.
            dispatch(&engine, &session).await;
            super::spin_until(|| engine.faults.settled_unread.load(Ordering::Acquire) == 0).await;
            yields(100).await;
            assert_eq!(engine.trees.live(), 1, "the failed read kept the timer");
            tokio::time::advance(RETRY).await;
            super::spin_until(|| engine.trees.live() == 0).await;
            assert_eq!(queued(&engine, &root).await, 0);
            still.release().await;
        });
    }

    /// Fix round 2 N2: final shutdown that begins while the timer's expiry
    /// write is in Store lets that write finish and observes its outcome,
    /// so the session head stays true: the closure pass then force-closes
    /// the session, `session.closed` after the expiry's `turn.ended`.
    #[test]
    fn shutdown_during_an_expiry_write_lets_it_finish_before_the_force_close() {
        let Some(root_dir) = child(
            "deadline::barriers::shutdown_during_an_expiry_write_lets_it_finish_before_the_force_close",
        ) else {
            return;
        };
        let points = pause_first(&root_dir, EXPIRY);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            tokio::time::advance(DEADLINE).await;
            marker(&points, format!("{EXPIRY}.1.ack")).await;
            crate::engine::lock(&engine.force_sessions).replace(vec![session.clone()]);
            let stopping = {
                let engine = Arc::clone(&engine);
                tokio::spawn(async move { super::super::shutdown(&engine).await })
            };
            super::spin_until(|| engine.cancel.is_cancelled()).await;
            yields(100).await;
            release(&points, EXPIRY, 1);
            tokio::time::advance(POLL).await;
            let report = stopping.await.unwrap();
            assert!(
                !report.store_failed
                    && report.unclosed_sessions == 0
                    && report.unresolved_turns == 0,
                "{report:?}"
            );
            assert_eq!(
                super::super::event_types(&engine, &session).await,
                ["turn.queued", "turn.ended", "session.closed"]
            );
            let envelope = super::super::stored_envelope(&engine, &session, 1).await;
            assert_eq!(envelope["failure"]["class"], "deadline_tree", "{envelope}");
            still.release().await;
        });
    }

    /// Fix round 1 #15 (ownership §8.2 step 3): the restart handoff's
    /// expiry write failing fails startup.
    #[test]
    fn a_failed_expiry_at_restart_fails_startup() {
        let Some(root_dir) = child("deadline::barriers::a_failed_expiry_at_restart_fails_startup")
        else {
            return;
        };
        let _points = fail_first(&root_dir, EXPIRY);
        run(async {
            let earlier = open(&root_dir);
            let (root, _) = open_root(&earlier, DEADLINE).await;
            queued_child(&earlier, &root).await;
        });
        paused(async {
            let engine = open(&root_dir);
            tokio::time::advance(DEADLINE + RETRY).await;
            let still = Still::hold();
            engine.recover().await.unwrap();
            let error = engine.hand_off_queued().await.err().unwrap();
            assert!(error.contains("could not expire"), "{error}");
            still.release().await;
        });
    }

    /// Roadmap O5: with every harness-process slot held by unrelated work,
    /// a queued tree turn whose dispatcher waits for one fails at the
    /// deadline, with no submission and its notice in the root's mailbox;
    /// the slots are still held throughout.
    #[test]
    fn a_queued_turn_waiting_for_a_slot_expires_at_the_deadline() {
        let Some(root_dir) =
            child("deadline::barriers::a_queued_turn_waiting_for_a_slot_expires_at_the_deadline")
        else {
            return;
        };
        let points = super::super::wake::counted(&root_dir, &["core.dispatch.awaiting_slot"]);
        paused(async {
            let still = Still::hold();
            let engine = open(&root_dir);
            let (root, _) = open_root(&engine, DEADLINE).await;
            let session = queued_child(&engine, &root).await;
            let available = u32::try_from(engine.slots.available_permits()).unwrap();
            let held = Arc::clone(&engine.slots)
                .try_acquire_many_owned(available)
                .unwrap();
            let running = dispatching(&engine, &session);
            marker(&points, "core.dispatch.awaiting_slot.1.refused".to_owned()).await;
            tokio::time::advance(DEADLINE).await;
            running.await.unwrap();
            assert_eq!(engine.slots.available_permits(), 0);
            drop(held);
            assert_expired(&engine, &root, &session).await;
            assert!(!engine.store_failed());
            swept(&engine).await;
            still.release().await;
        });
    }
}
