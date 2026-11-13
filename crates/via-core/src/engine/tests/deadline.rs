//! Ownership O5 through the Engine over a real Store (ownership §6.3,
//! §8.2 step 3): a tree's aggregate deadline expires its queued turns
//! without a permit, resolves a claimed head once at the submission gate,
//! refuses new receipts while a keyed retry replays, keeps one timer per
//! tree with unfinished work, loses to a durable close, and fails queued
//! turns at a restart after it.
//!
//! The deadline tests run on a paused clock held still by a [`Still`]: the
//! deadline passes only at the test's `advance`, never while Store answers.

use std::future::Future;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

use super::{
    HANDLE, child, close, dispatch, event_types, open, resume_raw, run, shutdown, stored_envelope,
};
use crate::engine::{Engine, Receipted};
use crate::{ApiError, SessionId};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
/// The tree deadline of these tests, from the root's open.
const DEADLINE: Duration = Duration::from_secs(10);
/// Real time a [`Still`] or a [`spin_until`] lasts at most: a liveness cap
/// for a stuck test, never part of what a test measures.
const CAP: Duration = Duration::from_secs(10);
/// A second child's handle.
const SECOND: &str = "h_SSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSSA";

/// Runs `body` on a current-thread runtime whose clock starts paused.
fn paused<T>(body: impl Future<Output = T>) -> T {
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
struct Still {
    stop: mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Still {
    fn hold() -> Self {
        let (stop, stopped) = mpsc::channel::<()>();
        let task = tokio::task::spawn_blocking(move || {
            let _ = stopped.recv_timeout(CAP);
        });
        Self { stop, task }
    }

    async fn release(self) {
        drop(self.stop);
        self.task.await.unwrap();
    }
}

/// Yields until `ready`, so other tasks and the timer driver run, without
/// moving the paused clock.
async fn spin_until(mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(started.elapsed() < CAP, "the condition was never reached");
        tokio::task::yield_now().await;
    }
}

/// Opens a root with `deadline`; its id and receipt.
async fn open_root(engine: &Engine, deadline: Duration) -> (String, Value) {
    let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_children":8},
        "deadline_ms":deadline.as_millis()});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    (receipt["root_id"].as_str().unwrap().to_owned(), receipt)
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

async fn queued_child(engine: &Engine, root: &str) -> SessionId {
    spawn_child(engine, root, (HANDLE, None))
        .await
        .unwrap()
        .enqueued
        .unwrap()
        .0
}

/// The root's notices as `(child, state, failure_class)`.
async fn notices(engine: &Engine, root: &str) -> Vec<(String, String, Value)> {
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
/// `cancel` null, one `turn.ended`, and its notice in the root's mailbox.
async fn assert_expired(engine: &Engine, root: &str, session: &SessionId) {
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
/// left to it by the timer, then refused by the Store's submission gate
/// and resolved once, `failed(deadline_tree)`, never submitted.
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
            .store(true, std::sync::atomic::Ordering::Release);
        let ((), ()) = tokio::join!(
            async { engine.dispatcher(session.clone()).await.unwrap() },
            async {
                engine.faults.grant_paused.notified().await;
                tokio::time::advance(DEADLINE).await;
                // The timer fired and found no waiting turn to take.
                spin_until(|| engine.trees.live() == 0).await;
                engine.faults.grant_release.notify_one();
            }
        );
        assert_expired(&engine, &root, &session).await;
        assert!(!engine.store_failed());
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
        let root_id = via_store::RootId::try_from(root.as_str()).unwrap();
        let status = engine
            .store
            .public()
            .root_status(&root_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!((status.queued_turns, status.running_turns), (0, 0));
        assert_eq!(event_types(&engine, &session).await.len(), 2);
        assert_eq!(engine.trees.live(), 0);
        still.release().await;
    });
}

/// Roadmap O5 timers: roots with deadlines and no work arm none; a tree
/// that gains a queued turn arms one, a second turn shares it, and it is
/// disarmed once the tree settles.
#[test]
fn a_tree_has_a_live_timer_only_while_it_has_unfinished_work() {
    let Some(root_dir) =
        child("deadline::a_tree_has_a_live_timer_only_while_it_has_unfinished_work")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        for _ in 0..1000 {
            open_root(&engine, Duration::from_secs(600)).await;
        }
        assert_eq!(engine.trees.live(), 0);
        let (root, _) = open_root(&engine, Duration::from_secs(600)).await;
        let first = queued_child(&engine, &root).await;
        assert_eq!(engine.trees.live(), 1);
        let second = spawn_child(&engine, &root, (SECOND, None))
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        assert_eq!(engine.trees.live(), 1);
        close_queued(&engine, &first, HANDLE).await;
        assert_eq!(engine.trees.live(), 1, "the second child is still queued");
        close_queued(&engine, &second, SECOND).await;
        super::until(|| engine.trees.live() == 0).await;
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
    });
}

/// Closes `session`, spawned under `handle`, whose queued turn its
/// dispatcher cancels.
async fn close_queued(engine: &Engine, session: &SessionId, handle: &str) {
    let raw = json!({"session":session.as_str(),"handle":handle});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let text = raw.to_string();
    let (closed, ()) = tokio::join!(
        engine.close(params, &text),
        super::dispatch_closing(engine, session)
    );
    assert_eq!(closed.unwrap()["state"], "closed");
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
            spin_until(|| engine.trees.live() == 0).await;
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
        let envelope = stored_envelope(&engine, &queued, 1).await;
        assert_eq!(envelope["failure"]["class"], "deadline_tree", "{envelope}");
        assert_eq!(
            event_types(&engine, &queued).await,
            ["turn.queued", "turn.ended"]
        );
        still.release().await;
    });
}

/// Roadmap O5: with every harness-process slot held by unrelated work, a
/// queued tree turn whose dispatcher waits for one fails at the deadline,
/// with no submission and its notice in the root's mailbox; the slots are
/// still held throughout.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_queued_turn_waiting_for_a_slot_expires_at_the_deadline() {
    let Some(root_dir) =
        child("deadline::a_queued_turn_waiting_for_a_slot_expires_at_the_deadline")
    else {
        return;
    };
    let points = super::wake::counted(&root_dir, &["core.dispatch.awaiting_slot"]);
    paused(async {
        let still = Still::hold();
        let engine = open(&root_dir);
        let (root, _) = open_root(&engine, DEADLINE).await;
        let session = queued_child(&engine, &root).await;
        let available = u32::try_from(engine.slots.available_permits()).unwrap();
        let held = std::sync::Arc::clone(&engine.slots)
            .try_acquire_many_owned(available)
            .unwrap();
        let dispatcher = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { engine.dispatcher(session).await })
        };
        let marker = points.join("core.dispatch.awaiting_slot.1.refused");
        spin_until(|| marker.exists()).await;
        tokio::time::advance(DEADLINE).await;
        // Bounded only for a broken build: the expiry wakes it at once.
        tokio::time::timeout(Duration::from_secs(60), dispatcher)
            .await
            .expect("the expiry ends the dispatcher's wait")
            .unwrap()
            .unwrap();
        assert_eq!(engine.slots.available_permits(), 0);
        drop(held);
        assert_expired(&engine, &root, &session).await;
        assert_eq!(engine.trees.live(), 0);
        assert!(!engine.store_failed());
        still.release().await;
    });
}
