//! Per-session dispatch, the Store-failed latch and force stop through the
//! Engine over a real Store, with the in-process fault backend. Each case
//! re-executes this binary with fake settings, since Core reads them once
//! from the environment.

use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::Ordering,
    time::Duration,
};

use serde_json::{Value, json};
use via_store::{SubmissionRecord, TerminalRecord};

use super::{Engine, Receipted};
use crate::api::{Event, EventBody, rfc3339};

#[cfg(test)]
mod deadline;
#[cfg(test)]
mod ownership;
#[cfg(test)]
#[cfg(feature = "test-failpoints")]
mod stop_ack;
#[cfg(test)]
mod tree_bounds;
#[cfg(test)]
mod tree_deadline;
#[cfg(test)]
mod tree_ops;
#[cfg(feature = "test-failpoints")]
mod wake;
use crate::{
    AdapterConfig, ApiError, BootstrapEnv, DaemonStopParams, Deadline, ResumeParams, SessionId,
    SpawnParams, TurnNumber,
};

const CHILD: &str = "VIA_ENGINE_TEST_CHILD";
const HANDLE: &str = "h_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// In the parent, re-runs `name` in a child with a fresh private root and fake
/// settings and returns `None`; in that child, returns the root.
fn child(name: &str) -> Option<PathBuf> {
    if let Some(root) = env::var_os(CHILD) {
        return Some(PathBuf::from(root));
    }
    let root = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    for part in ["state", "runtime", "runtime/anchors", "sync"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.path().join(part))
            .unwrap();
    }
    // Launches fail: the anchor binary is absent, so no vendor ever runs.
    let vendor = root.path().join("vendor.sh");
    fs::write(&vendor, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&vendor, fs::Permissions::from_mode(0o700)).unwrap();
    let scenario = root.path().join("scenario.json");
    fs::write(&scenario, br#"{"scripts":[]}"#).unwrap();
    let status = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("engine::tests::{name}"), "--nocapture"])
        .env(CHILD, root.path())
        .env("VIA_FAKE_AGENT_BINARY", &vendor)
        .env("VIA_FAKE_SCENARIO", &scenario)
        .env("VIA_FAKE_SYNC_DIR", root.path().join("sync"))
        .status()
        .unwrap();
    assert!(status.success(), "{name} child failed: {status}");
    None
}

fn run<T>(body: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(body)
}

fn open(root: &Path) -> std::sync::Arc<Engine> {
    open_with(root, super::DAEMON_QUEUE_LIMIT)
}

fn open_with(root: &Path, start_capacity: usize) -> std::sync::Arc<Engine> {
    Engine::open_with(
        &root.join("state"),
        &root.join("runtime"),
        AdapterConfig::load(BootstrapEnv::capture(), None).unwrap(),
        root.join("absent-anchor"),
        start_capacity,
        None,
    )
    .unwrap()
}

fn spawn_raw(key: Option<&str>) -> (SpawnParams, String) {
    let mut raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":HANDLE});
    if let Some(key) = key {
        raw["idempotency_key"] = json!(key);
    }
    (
        serde_json::from_value(raw.clone()).unwrap(),
        raw.to_string(),
    )
}

fn resume_raw(session: &SessionId, key: Option<&str>) -> (ResumeParams, String) {
    let mut raw = json!({"session":session.as_str(),"handle":HANDLE,"prompt":"q"});
    if let Some(key) = key {
        raw["op_key"] = json!(key);
    }
    (
        serde_json::from_value(raw.clone()).unwrap(),
        raw.to_string(),
    )
}

async fn spawn(engine: &Engine, key: Option<&str>) -> Result<Receipted, ApiError> {
    let (params, raw) = spawn_raw(key);
    engine.spawn(params, &raw).await
}

async fn resume(engine: &Engine, session: &SessionId, key: Option<&str>) -> Receipted {
    let (params, raw) = resume_raw(session, key);
    engine.resume(params, &raw).await.unwrap()
}

async fn new_session(engine: &Engine) -> SessionId {
    spawn(engine, None).await.unwrap().enqueued.unwrap().0
}

fn unknown_outcome() -> Value {
    json!({"kind":"store_error","commit_outcome":"unknown","retry":"same_key_only"})
}

fn force() -> DaemonStopParams {
    serde_json::from_value(json!({"force":true})).unwrap()
}

/// Final shutdown under the daemon's one 10 s budget, from which the
/// design §6.8 table measures its reserves.
async fn shutdown(engine: &Engine) -> super::EngineShutdown {
    engine
        .shutdown(Deadline::at(
            tokio::time::Instant::now() + Duration::from_secs(10),
        ))
        .await
}

/// Runs the session's dispatcher until it returns.
async fn dispatch(engine: &Engine, session: &SessionId) {
    tokio::time::timeout(Duration::from_secs(20), engine.dispatcher(session.clone()))
        .await
        .expect("the dispatcher returns")
        .unwrap();
}

/// The session's first 1000 durable events as one `events` page.
async fn events_page(engine: &Engine, session: &SessionId) -> Value {
    let params = serde_json::from_value(json!({"session": session, "limit": 1000})).unwrap();
    let page = engine.events(params).await.unwrap();
    serde_json::from_str(page.get()).unwrap()
}

/// The session's durable event types, checking that sequences are dense.
async fn event_types(engine: &Engine, session: &SessionId) -> Vec<String> {
    let page = events_page(engine, session).await;
    let events = page["events"].as_array().unwrap();
    for (index, event) in events.iter().enumerate() {
        assert_eq!(event["seq"], json!(index + 1), "dense seq: {page}");
    }
    events
        .iter()
        .map(|event| event["type"].as_str().unwrap().to_owned())
        .collect()
}

fn turn(n: u32) -> TurnNumber {
    TurnNumber::try_from(n).unwrap()
}

/// Runtime §7, C1 §8.1: a receipt commit whose outcome is unknown is
/// `store_error` with `commit_outcome: unknown` and `retry: same_key_only`
/// and latches Store failure: no new spawn, keyed retry or resume is
/// admitted, and final shutdown is unclean (exit 4). T2-B instead read the
/// Store back and returned the receipt.
#[test]
fn an_uncertain_receipt_commit_latches_store_failure() {
    let Some(root) = child("an_uncertain_receipt_commit_latches_store_failure") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .receipt_reply_lost
            .store(true, Ordering::Release);
        let error = spawn(&engine, Some("k-1")).await.unwrap_err();
        assert_eq!((error.code, error.data()), (-32018, unknown_outcome()));
        assert!(engine.store_failed(), "the uncertain commit latched");
        for refused in [
            spawn(&engine, None).await.unwrap_err(),
            spawn(&engine, Some("k-1")).await.unwrap_err(),
            {
                let (params, raw) = resume_raw(&session, None);
                engine.resume(params, &raw).await.unwrap_err()
            },
        ] {
            assert_eq!(refused.kind, "store_error");
            assert_eq!(refused.data(), json!({"kind":"store_error"}));
        }
        // Nothing is written after a failed write: turn 1 stays queued and
        // unresolved rather than being cancelled.
        dispatch(&engine, &session).await;
        assert_eq!(event_types(&engine, &session).await, ["turn.queued"]);
        let report = shutdown(&engine).await;
        assert!(report.store_failed && !report.is_clean(), "{report:?}");
        assert!(report.unresolved_turns >= 1, "{report:?}");
    });
}

/// Runtime §7 for `resume`: a lost reply is `store_error` with
/// `commit_outcome: unknown` and latches; T2-B read it back and succeeded.
#[test]
fn an_uncertain_resume_commit_latches_store_failure() {
    let Some(root) = child("an_uncertain_resume_commit_latches_store_failure") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .receipt_reply_lost
            .store(true, Ordering::Release);
        let (params, raw) = resume_raw(&session, Some("r-1"));
        let error = engine.resume(params, &raw).await.unwrap_err();
        assert_eq!(error.data(), unknown_outcome());
        assert!(engine.store_failed());
        let (params, raw) = resume_raw(&session, Some("r-1"));
        assert_eq!(
            engine.resume(params, &raw).await.unwrap_err().kind,
            "store_error",
            "a keyed retry in the same daemon gets store_error"
        );
        assert!(!shutdown(&engine).await.is_clean());
    });
}

/// Commits turn `n`'s submission and, with `state`, its terminal directly,
/// and takes it out of the dispatcher's queue as a finished drive would;
/// `pending` is a cancelled terminal whose cleanup is still pending. Without
/// `state` the turn stays running in Store with no owner in this daemon.
async fn end_turn(engine: &Engine, session: &SessionId, n: u32, state: Option<&str>) {
    let at = rfc3339(std::time::SystemTime::now());
    let slot = engine.slot(session).unwrap();
    let head = slot.head.lock(&engine.store, session).await.unwrap();
    let event = |seq, body| {
        Event {
            seq,
            session_id: session,
            turn: Some(n),
            late: false,
            at: &at,
            body,
        }
        .to_value()
        .unwrap()
    };
    let seq = head.next();
    engine
        .store
        .commit_submission(SubmissionRecord {
            session_id: session.clone(),
            turn: turn(n),
            event: event(seq, EventBody::TurnSubmitted { attempt: 1 }),
        })
        .await
        .unwrap();
    let mut count = 1;
    if let Some(state) = state {
        engine
            .store
            .commit_terminal(TerminalRecord {
                session_id: session.clone(),
                turn: turn(n),
                envelope: match state {
                    "pending" => json!({"state":"cancelled","cancel":{"cleanup":"pending"}}),
                    // An acknowledged cancel whose cleanup settled.
                    "uncertain" | "quiescent" => json!({"state":"cancelled",
                        "cancel":{"outcome":"acknowledged","cleanup":state,
                            "requested_at":at,"settled_at":at}}),
                    state => json!({"state":state,"cancel":null}),
                },
                event: event(
                    seq + 1,
                    EventBody::TurnEnded {
                        state: match state {
                            "unknown" => "unknown",
                            "pending" | "uncertain" | "quiescent" => "cancelled",
                            _ => "failed",
                        },
                        failure: None,
                        stop_reason: "error",
                        cancel: None,
                    },
                ),
                steps: Vec::new(),
                link_released: false,
                notice: None,
            })
            .await
            .unwrap();
        count = 2;
        engine.unresolved.resolve(session, turn(n));
    }
    head.committed(count);
    slot.pop(turn(n));
    engine.queued.fetch_sub(1, Ordering::AcqRel);
    engine.active.fetch_sub(1, Ordering::AcqRel);
}

async fn end_turn_one(engine: &Engine, session: &SessionId, state: Option<&str>) {
    end_turn(engine, session, 1, state).await;
}

/// Runs the dispatcher and reports whether turn `n` was submitted.
async fn submitted(engine: &Engine, session: &SessionId, n: u32) -> bool {
    dispatch(engine, session).await;
    let result = engine
        .result(&format!("{}/{n}", session.as_str()))
        .await
        .unwrap();
    let result: serde_json::Value = serde_json::from_str(result.get()).unwrap();
    !result["timestamps"]["submitted_at"].is_null()
}

/// Dispatch follows the durable predecessor, not how its drive ended.
/// Behind a durable, settled terminal whose drive ended uncleanly, both a turn
/// queued before it ended and a later resume run. (A dispatched turn here
/// ends `unknown`, since no anchor exists, so each case uses turn 2.)
#[test]
fn a_turn_behind_a_settled_terminal_runs_however_its_drive_ended() {
    let Some(root) = child("a_turn_behind_a_settled_terminal_runs_however_its_drive_ended") else {
        return;
    };
    run(async {
        let engine = open(&root);
        // Turn 2 queued while turn 1 ran.
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        end_turn_one(&engine, &session, Some("failed")).await;
        assert!(
            submitted(&engine, &session, 2).await,
            "the queued turn runs"
        );
        // A later resume, accepted after turn 1's unclean drive ended.
        let session = new_session(&engine).await;
        end_turn_one(&engine, &session, Some("failed")).await;
        resume(&engine, &session, None).await;
        assert!(submitted(&engine, &session, 2).await, "a later resume runs");
        assert!(!engine.store_failed());
    });
}

/// X4 code review r1 #3 (C1 §7.3, §3.5 P7): a turn dispatched behind a
/// predecessor whose cancel cleanup settled `uncertain` carries
/// `predecessor_cleanup_uncertain`, whatever its route; behind a
/// `quiescent` one it does not.
#[test]
fn a_successor_carries_its_predecessors_uncertain_cleanup() {
    let Some(root) = child("a_successor_carries_its_predecessors_uncertain_cleanup") else {
        return;
    };
    run(async {
        let engine = open(&root);
        for (cleanup, warned) in [("uncertain", true), ("quiescent", false)] {
            let session = new_session(&engine).await;
            resume(&engine, &session, None).await;
            end_turn_one(&engine, &session, Some(cleanup)).await;
            assert!(submitted(&engine, &session, 2).await, "{cleanup}");
            let envelope = engine
                .result(&format!("{}/2", session.as_str()))
                .await
                .unwrap();
            let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
            let carried = envelope["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "predecessor_cleanup_uncertain");
            assert_eq!(carried, warned, "behind {cleanup}: {envelope}");
        }
    });
}

/// C1 P6: while the predecessor is durably `unknown`, each successor is
/// cancelled without submission.
#[test]
fn successors_are_cancelled_behind_an_unknown_predecessor() {
    let Some(root) = child("successors_are_cancelled_behind_an_unknown_predecessor") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        end_turn_one(&engine, &session, Some("unknown")).await;
        assert!(!submitted(&engine, &session, 2).await);
        resume(&engine, &session, None).await;
        assert!(!submitted(&engine, &session, 3).await);
        assert_eq!(engine.active(), 0);
    });
}

/// C1 §7.3 (T2-C review decision 1): a predecessor whose cleanup is still
/// `pending` gives Wait, not Cancel: the successor stays queued, neither
/// submitted nor cancelled. Store can hold such an envelope only as this
/// synthetic terminal row (under P7 a pending-cleanup turn is nonterminal
/// and the unresolved check already waits), so the decision is tested here.
/// T2-B cancelled the successor.
#[test]
fn a_successor_waits_behind_a_cleanup_pending_predecessor() {
    let Some(root) = child("a_successor_waits_behind_a_cleanup_pending_predecessor") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        end_turn_one(&engine, &session, Some("pending")).await;
        let waited =
            tokio::time::timeout(Duration::from_secs(1), engine.dispatcher(session.clone())).await;
        assert!(waited.is_err(), "the dispatcher keeps waiting");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.queued", "turn.submitted", "turn.ended"],
            "turn 2 is neither submitted nor cancelled"
        );
        let pending = engine
            .result(&format!("{}/2", session.as_str()))
            .await
            .unwrap_err();
        assert_eq!(pending.kind, "turn_not_finished");
    });
}

/// Round 3 blocker 2: a failed predecessor read leaves the turn queued; the
/// decision is retried on the read timer and the turn later runs.
#[test]
fn a_failed_predecessor_read_waits_and_the_turn_later_runs() {
    let Some(root) = child("a_failed_predecessor_read_waits_and_the_turn_later_runs") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        end_turn_one(&engine, &session, Some("failed")).await;
        engine
            .faults
            .predecessors_unreadable
            .store(2, Ordering::Release);
        assert!(
            submitted(&engine, &session, 2).await,
            "the turn runs once the read succeeds"
        );
        assert_eq!(
            engine
                .faults
                .predecessors_unreadable
                .load(Ordering::Acquire),
            0
        );
        assert!(!engine.store_failed(), "a read failure never latches");
    });
}

/// Runtime §7: a submission commit whose outcome is unknown after the grant
/// latches Store failure; the turn is never retried and no vendor launches.
/// T2-B recorded the turn failed and kept admitting new work.
#[test]
fn a_failed_submission_commit_latches_and_launches_nothing() {
    let Some(root) = child("a_failed_submission_commit_latches_and_launches_nothing") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .submission_reply_lost
            .store(true, Ordering::Release);
        dispatch(&engine, &session).await;
        assert!(engine.store_failed(), "the uncertain submission latched");
        assert_eq!(engine.stop_mode(), Some(super::StopMode::Force));
        assert_eq!(
            spawn(&engine, None).await.unwrap_err().kind,
            "store_error",
            "admission stopped"
        );
        // The commit did land, but nothing followed it.
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.submitted"]
        );
        let read = engine
            .result(&format!("{}/1", session.as_str()))
            .await
            .unwrap_err();
        assert_eq!(read.kind, "store_error");
        let report = shutdown(&engine).await;
        assert_eq!(report.anchors, 0, "no vendor launched: {report:?}");
        assert!(report.store_failed && !report.is_clean(), "{report:?}");
    });
}

/// C1 §3.14 force before the grant, on a queued-only session: every queued
/// turn is cancelled without submission and `session.closed` commits with
/// the last one; the shutdown is clean. T2-B submitted turn 1 after force.
#[test]
fn force_on_a_queued_only_session_cancels_its_turns_and_closes_it() {
    let Some(root) = child("force_on_a_queued_only_session_cancels_its_turns_and_closes_it") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        resume(&engine, &session, None).await;
        assert_eq!(
            engine.request_stop(&force()).await.unwrap(),
            super::StopMode::Force
        );
        dispatch(&engine, &session).await;
        assert_eq!(
            event_types(&engine, &session).await,
            [
                "turn.queued",
                "turn.queued",
                "turn.queued",
                "turn.ended",
                "turn.ended",
                "turn.ended",
                "session.closed",
            ]
        );
        let page = events_page(&engine, &session).await;
        assert_eq!(page["events"][6]["reason"], "daemon_stop_force");
        for n in 1..=3 {
            let envelope = engine
                .result(&format!("{}/{n}", session.as_str()))
                .await
                .unwrap();
            let envelope: serde_json::Value = serde_json::from_str(envelope.get()).unwrap();
            assert_eq!(envelope["state"], "cancelled", "{envelope}");
            assert!(envelope["timestamps"]["submitted_at"].is_null());
        }
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.anchors, 0);
    });
}

/// Design §4, force accepted after the dispatch decision but before the
/// grant: the grant is refused, so the turn is cancelled without submission
/// and its queued-only session closes. T2-B submitted a turn decided `Run`
/// without checking force.
#[test]
fn a_force_between_the_decision_and_the_grant_refuses_the_grant() {
    let Some(root) = child("a_force_between_the_decision_and_the_grant_refuses_the_grant") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_grant
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.grant_paused.notified().await;
            engine.request_stop(&force()).await.unwrap();
            engine.faults.grant_release.notify_one();
        });
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.anchors, 0);
    });
}

/// Design §4, grant before force: the granted turn is submitted, then the
/// already-latched force reaches Route before any launch; the turn ends under
/// the C1 §7.6 force row (`cancelled`, `requested`) and the session closes.
#[test]
fn a_turn_granted_before_force_submits_then_ends_forced_without_launch() {
    let Some(root) = child("a_turn_granted_before_force_submits_then_ends_forced_without_launch")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.granted.notified().await;
            engine.request_stop(&force()).await.unwrap();
            engine.faults.release.notify_one();
        });
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(report.anchors, 0, "nothing launched: {report:?}");
        let envelope = engine
            .result(&format!("{}/1", session.as_str()))
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "cancelled", "{envelope}");
        assert_eq!(envelope["cancel"]["outcome"], "requested", "{envelope}");
        assert_eq!(envelope["cancel"]["cleanup"], "quiescent", "{envelope}");
        assert!(envelope["timestamps"]["accepted_at"].is_null());
        assert_eq!(
            event_types(&engine, &session).await,
            [
                "turn.queued",
                "turn.submitted",
                "cancel.requested",
                "cancel.settled",
                "turn.ended",
                "session.closed",
            ]
        );
    });
}

/// Design §2.3 and §7.2 row 9: a `queued → cancelled` commit under force
/// that fails, and whose one same-sequence retry fails too, latches;
/// nothing more is written, the session is not closed, and the shutdown is
/// unclean (exit 4). Re-pointed in S5: one not-committed failure is now
/// retried, so the fault fails both attempts.
#[test]
fn a_failed_cancellation_under_force_is_unclean_and_leaves_the_session_open() {
    let Some(root) =
        child("a_failed_cancellation_under_force_is_unclean_and_leaves_the_session_open")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        engine.faults.cancel_fails.store(2, Ordering::Release);
        dispatch(&engine, &session).await;
        assert!(engine.store_failed());
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.queued"],
            "no cancellation after the failed one, and no session.closed"
        );
        let report = shutdown(&engine).await;
        assert!(!report.is_clean(), "{report:?}");
        assert_eq!(report.unresolved_turns, 2, "{report:?}");
    });
}

/// Design §5: a start that finds the channel full waits in the pending set
/// and enters the channel once daemon main takes a start.
#[test]
fn a_start_that_finds_the_channel_full_is_retried_when_capacity_returns() {
    let Some(root) = child("a_start_that_finds_the_channel_full_is_retried_when_capacity_returns")
    else {
        return;
    };
    run(async {
        let engine = open_with(&root, 1);
        let mut starts = engine.take_starts().unwrap();
        let first = new_session(&engine).await;
        let second = new_session(&engine).await;
        assert!(engine.starts_pending(), "the second start found it full");
        assert_eq!(starts.try_recv().unwrap(), first);
        engine.retry_starts();
        assert!(!engine.starts_pending());
        assert_eq!(starts.try_recv().unwrap(), second);
        let report = shutdown(&engine).await;
        assert_eq!(report.unstarted_dispatchers, 2, "{report:?}");
    });
}

/// Design §2: dispatcher exits, which retire their slot, race receipt commits
/// on the same session. Retirement runs under admission and only unleased, so
/// the session keeps one event head: every event is dense and every turn ends.
#[test]
fn slot_retirement_racing_receipts_keeps_one_event_head() {
    let Some(root) = child("slot_retirement_racing_receipts_keeps_one_event_head") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        end_turn_one(&engine, &session, Some("failed")).await;
        for _ in 0..12 {
            // Daemon main starts a dispatcher only for a slot that exists.
            let run = async {
                if engine.slot(&session).is_some() {
                    dispatch(&engine, &session).await;
                }
            };
            let ((), receipted) = tokio::join!(run, async {
                tokio::task::yield_now().await;
                resume(&engine, &session, None).await
            });
            assert!(receipted.enqueued.is_some());
        }
        if engine.slot(&session).is_some() {
            dispatch(&engine, &session).await;
        }
        assert!(!engine.store_failed(), "no event collided");
        let types = event_types(&engine, &session).await;
        let ended = types.iter().filter(|kind| *kind == "turn.ended").count();
        assert_eq!(ended, 13, "{types:?}");
        assert!(engine.slot(&session).is_none(), "the idle slot retired");
        assert_eq!(engine.active(), 0);
    });
}

/// Design §7: waiting turns cost no reads of their own. Eight sessions each
/// hold eight queued turns whose predecessor reads keep failing; over three
/// seconds each dispatcher reads only on its backoff timer (250 ms doubling),
/// not on T2-B's fixed 250 ms recheck (96 reads here at T2-B's head).
#[test]
fn waiting_turns_are_read_per_session_on_backoff() {
    const SESSIONS: usize = 8;
    let Some(root) = child("waiting_turns_are_read_per_session_on_backoff") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut sessions = Vec::new();
        for _ in 0..SESSIONS {
            let session = new_session(&engine).await;
            for _ in 0..7 {
                resume(&engine, &session, None).await;
            }
            sessions.push(session);
        }
        engine
            .faults
            .predecessors_unreadable
            .store(usize::MAX, Ordering::Release);
        engine.faults.reads.store(0, Ordering::Release);
        let dispatchers = sessions
            .iter()
            .map(|session| engine.dispatcher(session.clone()));
        let all = futures_join_all(dispatchers);
        assert!(
            tokio::time::timeout(Duration::from_secs(3), all)
                .await
                .is_err(),
            "the turns keep waiting"
        );
        let reads = engine.faults.reads.load(Ordering::Acquire);
        // Reads at 0, 0.25, 0.75, 1.75 s per session, plus scheduling slack.
        assert!(
            reads <= SESSIONS * 5,
            "{reads} reads for {SESSIONS} sessions"
        );
        assert!(reads >= SESSIONS, "each dispatcher read at least once");
        assert_eq!(engine.queued.load(Ordering::Acquire), SESSIONS * 8);
    });
}

/// Polls every future to completion together on the current task.
async fn futures_join_all<F: Future>(futures: impl IntoIterator<Item = F>) {
    let mut set: Vec<_> = futures.into_iter().map(Box::pin).collect();
    std::future::poll_fn(|context| {
        set.retain_mut(|future| future.as_mut().poll(context).is_pending());
        if set.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
}

/// Round 1, decision 2: the latch takes `admission`, which a receipt holds
/// through its commit, enqueue and start request. A spawn paused inside its
/// receipt while another turn's failed submission latches either completes
/// first, fully enqueued with a start, or is refused; it never succeeds
/// after the latch.
#[test]
fn a_receipt_in_flight_when_another_turn_latches_completes_before_the_latch() {
    let Some(root) =
        child("a_receipt_in_flight_when_another_turn_latches_completes_before_the_latch")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut starts = engine.take_starts().unwrap();
        let first = new_session(&engine).await;
        assert_eq!(starts.try_recv().unwrap(), first);
        engine
            .faults
            .submission_reply_lost
            .store(true, Ordering::Release);
        engine.faults.hold_receipt.store(true, Ordering::Release);
        let (receipted, ()) = tokio::join!(
            async {
                let receipted = spawn(&engine, None).await;
                (receipted, engine.latch_finalized())
            },
            async {
                engine.faults.granted.notified().await;
                let ((), ()) = tokio::join!(
                    // The other turn's submission reply is lost: it latches.
                    dispatch(&engine, &first),
                    async {
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        engine.faults.release.notify_one();
                    }
                );
            },
        );
        let (receipted, latched_at_return) = receipted;
        assert!(engine.store_failed(), "the other turn latched");
        match receipted {
            Ok(receipted) => {
                assert!(
                    !latched_at_return,
                    "a receipt succeeded after the latch finalized"
                );
                let (session, _) = receipted.enqueued.unwrap();
                assert_eq!(starts.try_recv().unwrap(), session, "its start was sent");
                assert!(engine.unresolved.turns().contains(&(session, turn(1))));
            }
            Err(refused) => assert_eq!(refused.kind, "store_error"),
        }
    });
}

/// Round 1, decision 2: a closing cancellation decides `session.closed`
/// under `admission`, after the latch check. Paused before that point while
/// another turn latches, it writes nothing more and closes nothing.
#[test]
fn a_closing_cancellation_after_another_turn_latched_commits_no_close() {
    let Some(root) = child("a_closing_cancellation_after_another_turn_latched_commits_no_close")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        engine
            .faults
            .hold_before_close
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.granted.notified().await;
            // Another turn's failed write.
            engine.latch().await;
            engine.faults.release.notify_one();
        });
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.queued", "turn.ended"],
            "turn 1 cancelled before the latch; nothing after it"
        );
        let report = shutdown(&engine).await;
        assert!(!report.is_clean(), "{report:?}");
    });
}

/// Round 1, decision 3: force accepted while the last queued turn's
/// cancellation (behind an `unknown` predecessor) reads; that cancellation
/// commits without `session.closed` and the dispatcher exits. Final
/// shutdown's closure pass then closes the session durably, and the
/// shutdown is clean.
#[test]
fn force_during_the_last_cancellation_is_closed_by_the_closure_pass() {
    let Some(root) = child("force_during_the_last_cancellation_is_closed_by_the_closure_pass")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        end_turn_one(&engine, &session, Some("unknown")).await;
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.granted.notified().await;
            engine.request_stop(&force()).await.unwrap();
            engine.faults.release.notify_one();
        });
        assert!(
            !event_types(&engine, &session)
                .await
                .contains(&"session.closed".to_owned()),
            "the in-path cancellation did not close"
        );
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
        let types = event_types(&engine, &session).await;
        assert_eq!(types.last().map(String::as_str), Some("session.closed"));
        let page = events_page(&engine, &session).await;
        let events = page["events"].as_array().unwrap();
        assert_eq!(events.last().unwrap()["reason"], "daemon_stop_force");
    });
}

/// Round 1, decision 4: under force a failed cancellation read retries with
/// backoff; the queued turns are then cancelled and the session closed.
#[test]
fn a_failed_read_under_force_retries_then_cancels_and_closes() {
    let Some(root) = child("a_failed_read_under_force_retries_then_cancels_and_closes") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        engine.faults.cancel_read_fails.store(1, Ordering::Release);
        dispatch(&engine, &session).await;
        assert_eq!(
            event_types(&engine, &session).await,
            [
                "turn.queued",
                "turn.queued",
                "turn.ended",
                "turn.ended",
                "session.closed"
            ]
        );
        assert!(!engine.store_failed(), "a read failure never latches");
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
    });
}

/// Round 2, decision 1, with round 3's interleaving: the latch's first
/// phase is synchronous. C's dispatcher decides `Run` and is paused before
/// its grant. A is then paused inside its receipt, holding `admission`. B's
/// submission reply is lost, so B marks the failure pending and waits for
/// `admission` to finalize. Released, C's grant is refused: no
/// `turn.submitted`, no anchor, no vendor launch. Released next, A completes
/// and is counted with its start sent, the latch finalizes, and the shutdown
/// is unclean.
#[test]
fn a_pending_failure_refuses_grants_while_a_receipt_holds_admission() {
    let Some(root) = child("a_pending_failure_refuses_grants_while_a_receipt_holds_admission")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut starts = engine.take_starts().unwrap();
        let b = new_session(&engine).await;
        let c = new_session(&engine).await;
        while starts.try_recv().is_ok() {}
        engine
            .faults
            .hold_before_grant
            .store(true, Ordering::Release);
        let ((), a) = tokio::join!(
            // C decides `Run` and pauses before its grant.
            dispatch(&engine, &c),
            async {
                engine.faults.grant_paused.notified().await;
                engine.faults.hold_receipt.store(true, Ordering::Release);
                let (a, ()) = tokio::join!(spawn(&engine, None), async {
                    // A now holds `admission` inside its receipt.
                    engine.faults.granted.notified().await;
                    engine
                        .faults
                        .submission_reply_lost
                        .store(true, Ordering::Release);
                    let ((), ()) = tokio::join!(
                        // B's lost submission reply marks the failure pending,
                        // then waits for `admission`, which A holds.
                        dispatch(&engine, &b),
                        async {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            assert!(engine.store_failed(), "the failure is pending");
                            assert!(!engine.latch_finalized(), "A still holds admission");
                            engine.faults.grant_release.notify_one();
                            tokio::time::sleep(Duration::from_millis(200)).await;
                            assert_eq!(
                                event_types(&engine, &c).await,
                                ["turn.queued"],
                                "C's grant was refused"
                            );
                            engine.faults.release.notify_one();
                        }
                    );
                });
                a
            },
        );
        let (a, _) = a.unwrap().enqueued.unwrap();
        assert_eq!(starts.try_recv().unwrap(), a, "A's start was sent");
        assert!(
            engine.unresolved.turns().contains(&(a, turn(1))),
            "A is counted"
        );
        assert!(engine.latch_finalized());
        assert_eq!(spawn(&engine, None).await.unwrap_err().kind, "store_error");
        let report = shutdown(&engine).await;
        assert_eq!(report.anchors, 0, "C launched nothing: {report:?}");
        assert!(report.store_failed && !report.is_clean(), "{report:?}");
    });
}

/// Round 3, decision 1: a closing cancellation paused after its failure and
/// close checks may still complete once another session's write fails;
/// Store's same-transaction refusal is the closure proof. With no other
/// queued or running turn in Store the close commits; the exit is still 4.
#[test]
fn a_close_past_its_check_commits_when_store_proves_no_other_turn() {
    let Some(root) = child("a_close_past_its_check_commits_when_store_proves_no_other_turn") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine.request_stop(&force()).await.unwrap();
        close_racing_a_failure(&engine, &session).await;
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let report = shutdown(&engine).await;
        assert!(report.store_failed && !report.is_clean(), "{report:?}");
    });
}

/// Round 3, decision 1, variant: the session also holds a committed queued
/// turn this daemon never registered (left by an earlier daemon here). The
/// close passed its check before the failure, and Store refuses
/// `session.closed` in the same transaction: no close, exit 4.
#[test]
fn a_close_past_its_check_is_refused_by_store_for_an_unregistered_turn() {
    let Some(root) = child("a_close_past_its_check_is_refused_by_store_for_an_unregistered_turn")
    else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            new_session(&earlier).await
        };
        let engine = open(&root);
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        close_racing_a_failure(&engine, &session).await;
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.queued", "turn.ended"]
        );
        let report = shutdown(&engine).await;
        assert!(report.store_failed && !report.is_clean(), "{report:?}");
    });
}

/// Pauses the session's closing cancellation after its checks, has another
/// session's write fail (the latch's first phase runs at once; its second
/// waits for the `admission` the closer holds), then releases the closer.
async fn close_racing_a_failure(engine: &Engine, session: &SessionId) {
    engine
        .faults
        .hold_after_close_check
        .store(true, Ordering::Release);
    let ((), ()) = tokio::join!(dispatch(engine, session), async {
        engine.faults.granted.notified().await;
        // Another session's failed write.
        let finalize = engine.latch();
        assert!(engine.store_failed(), "the failure is pending");
        engine.faults.release.notify_one();
        finalize.await;
    });
}

/// Round 2, decision 2: an older durable queued turn left by an earlier daemon
/// is not in this daemon's memory. A new resume queues turn 2; force cancels
/// it as the session's last known turn, and Store refuses `session.closed`
/// in the same transaction because turn 1 is still queued. The closure pass
/// then counts the session unclosed: no `session.closed`, exit 4.
#[test]
fn force_never_closes_a_session_with_an_older_queued_turn() {
    let Some(root) = child("force_never_closes_a_session_with_an_older_queued_turn") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            new_session(&earlier).await
        };
        let engine = open(&root);
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        dispatch(&engine, &session).await;
        let types = event_types(&engine, &session).await;
        assert_eq!(
            types,
            ["turn.queued", "turn.queued", "turn.ended"],
            "{types:?}"
        );
        assert!(
            !engine.store_failed(),
            "a refused close is not a Store failure"
        );
        let report = shutdown(&engine).await;
        assert_eq!(report.unclosed_sessions, 1, "{report:?}");
        assert!(!report.is_clean(), "{report:?}");
        assert!(
            !event_types(&engine, &session)
                .await
                .contains(&"session.closed".to_owned())
        );
    });
}

/// Round 2, decision 3: a force-path read that stalls past final shutdown's
/// read cutoff is abandoned: the turn stays unresolved, no further read is
/// issued, and the dispatcher returns in time for the shutdown's bound.
#[test]
fn a_stalled_force_path_read_expires_at_the_cutoff() {
    let Some(root) = child("a_stalled_force_path_read_expires_at_the_cutoff") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine.request_stop(&force()).await.unwrap();
        // Never released: the read stalls.
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        let started = tokio::time::Instant::now();
        // The cutoff is `FINALIZE_RESERVE + 3 s` = 8 s before this
        // deadline (design §6.7 [r5.10]): 500 ms from now.
        engine.begin_final_shutdown(started + Duration::from_millis(8_500));
        dispatch(&engine, &session).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "dispatcher took {elapsed:?}"
        );
        assert_eq!(event_types(&engine, &session).await, ["turn.queued"]);
        let report = shutdown(&engine).await;
        assert!(
            report.unresolved_turns >= 1 && !report.is_clean(),
            "{report:?}"
        );
    });
}

async fn cancel(engine: &Engine, session: &SessionId, n: u32) -> Result<Value, ApiError> {
    let params =
        serde_json::from_value(json!({"session":session.as_str(),"handle":HANDLE,"turn":n}))
            .unwrap();
    engine.cancel(params).await
}

async fn close(engine: &Engine, session: &SessionId, key: Option<&str>) -> Result<Value, ApiError> {
    let mut raw = json!({"session":session.as_str(),"handle":HANDLE});
    if let Some(key) = key {
        raw["op_key"] = json!(key);
    }
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.close(params, &raw.to_string()).await
}

/// Polls `ready` while the other futures of the test's join make progress.
async fn until(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the condition is reached");
}

/// Runs the session's dispatcher once its close order is set, so the close
/// pass, not a dispatch decision, meets the queued turn.
async fn dispatch_closing(engine: &Engine, session: &SessionId) {
    until(|| {
        engine
            .slot(session)
            .is_some_and(|slot| slot.close_watch().is_some())
    })
    .await;
    dispatch(engine, session).await;
}

/// Design §3.1 [r1.3]: a cancel orders a `Claimed` turn; its submission read
/// fails, so the claim rolls back to one `Cancelling{dispatcher}`
/// cancellation. The first caller rejoins it, a second cancel subscribes to
/// it, and exactly one terminal is written, with no submission.
#[test]
fn a_claim_rollback_has_one_cancellation_owner() {
    let Some(root) = child("a_claim_rollback_has_one_cancellation_owner") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let ((), (first, second)) = tokio::join!(dispatch(&engine, &session), async {
            // Claimed and granted, before its submission.
            engine.faults.granted.notified().await;
            engine
                .faults
                .hold_after_grant
                .store(false, Ordering::Release);
            let slot = engine.slot(&session).unwrap();
            tokio::join!(cancel(&engine, &session, 1), async {
                // The first cancel waits on the claimed turn's order.
                until(|| slot.watchers(turn(1)).0 == 1).await;
                engine
                    .faults
                    .submission_unread
                    .store(true, Ordering::Release);
                engine
                    .faults
                    .hold_cancel_read
                    .store(true, Ordering::Release);
                engine.faults.release.notify_one();
                // The rollback's dispatcher cancellation, before its read.
                engine.faults.granted.notified().await;
                let (second, ()) = tokio::join!(cancel(&engine, &session, 1), async {
                    // Both callers joined the one cancellation.
                    until(|| slot.watchers(turn(1)).1 == 2).await;
                    engine.faults.release.notify_one();
                });
                second
            })
        });
        let (first, second) = (first.unwrap(), second.unwrap());
        assert_eq!(first["state"], "cancelled", "{first}");
        assert_eq!(first["already_terminal"], false, "{first}");
        assert_eq!(first, second);
        assert_eq!(first["cancel"]["outcome"], "acknowledged", "{first}");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"]
        );
        let envelope = engine
            .result(&format!("{}/1", session.as_str()))
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(envelope.get()).unwrap();
        assert!(
            envelope["timestamps"]["submitted_at"].is_null(),
            "{envelope}"
        );
    });
}

/// Design §7.3 [r1.13]: callers joined to a dispatcher-owned cancellation
/// get a plain `store_error` when its read fails; the dispatcher keeps the
/// claim, retries on its timer and commits the cancellation.
#[test]
fn a_dispatcher_cancellation_read_failure_replies_store_error_to_joined_callers() {
    let Some(root) =
        child("a_dispatcher_cancellation_read_failure_replies_store_error_to_joined_callers")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let ((), (first, second)) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.granted.notified().await;
            engine
                .faults
                .hold_after_grant
                .store(false, Ordering::Release);
            let slot = engine.slot(&session).unwrap();
            tokio::join!(cancel(&engine, &session, 1), async {
                until(|| slot.watchers(turn(1)).0 == 1).await;
                engine
                    .faults
                    .submission_unread
                    .store(true, Ordering::Release);
                engine
                    .faults
                    .hold_cancel_read
                    .store(true, Ordering::Release);
                engine.faults.cancel_read_fails.store(1, Ordering::Release);
                engine.faults.release.notify_one();
                // The rollback's dispatcher cancellation, before its read.
                engine.faults.granted.notified().await;
                let (second, ()) = tokio::join!(cancel(&engine, &session, 1), async {
                    until(|| slot.watchers(turn(1)).1 == 2).await;
                    engine.faults.release.notify_one();
                });
                second
            })
        });
        for reply in [first, second] {
            let error = reply.unwrap_err();
            assert_eq!(error.kind, "store_error");
            assert!(error.data().get("commit_outcome").is_none(), "plain");
        }
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"],
            "the retried cancellation committed"
        );
        let envelope = engine
            .result(&format!("{}/1", session.as_str()))
            .await
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "cancelled", "{envelope}");
        assert!(!engine.store_failed(), "a read failure never latches");
    });
}

/// Design §4 step 5 [r3.1]: a second close and a keyed replay arriving while
/// the first close is held after its absence check wait without holding
/// `admission` (another session's `resume` commits meanwhile), and all three
/// reply from the first close's one outcome.
#[test]
fn close_callers_wait_without_admission_and_share_one_outcome() {
    let Some(root) = child("close_callers_wait_without_admission_and_share_one_outcome") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let other = new_session(&engine).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (first, (), (second, replay, ())) = tokio::join!(
            close(&engine, &session, Some("k")),
            dispatch_closing(&engine, &session),
            async {
                engine.faults.granted.notified().await;
                tokio::join!(
                    close(&engine, &session, None),
                    close(&engine, &session, Some("k")),
                    async {
                        until(|| {
                            engine
                                .slot(&session)
                                .and_then(|slot| slot.close_watch())
                                .is_some_and(|watch| watch.receiver_count() == 3)
                        })
                        .await;
                        tokio::time::timeout(Duration::from_secs(5), resume(&engine, &other, None))
                            .await
                            .expect("no close caller holds admission");
                        engine.faults.release.notify_one();
                    }
                )
            }
        );
        let first = first.unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        assert_eq!(
            first["cancelled_turns"],
            json!([format!("{}/1", session.as_str())])
        );
        assert_eq!(second.unwrap(), first);
        assert_eq!(replay.unwrap(), first);
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
    });
}

/// Design §4 dispatcher step 5 [r5.9, r4.6]: a latch during the close's
/// absence check is re-checked under `admission`: no `Closed` is written,
/// and the latch exit publishes `store_error` to the waiting caller.
#[test]
fn a_latch_during_the_absence_check_refuses_closed() {
    let Some(root) = child("a_latch_during_the_absence_check_refuses_closed") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (closed, (), ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session),
            async {
                engine.faults.granted.notified().await;
                // Another session's failed write.
                let finalize = engine.latch();
                engine.faults.release.notify_one();
                finalize.await;
            }
        );
        assert_eq!(closed.unwrap_err().kind, "store_error");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"]
        );
    });
}

/// Design §4 dispatcher step 5 [r5.9, r4.6]: force accepted during the
/// close's absence check is re-checked under `admission`: no `Closed` is
/// written, and the force exit publishes `daemon_stopping`.
#[test]
fn a_force_during_the_absence_check_refuses_closed() {
    let Some(root) = child("a_force_during_the_absence_check_refuses_closed") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (closed, (), ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session),
            async {
                engine.faults.granted.notified().await;
                engine.request_stop(&force()).await.unwrap();
                engine.faults.release.notify_one();
            }
        );
        assert_eq!(closed.unwrap_err().kind, "daemon_stopping");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"]
        );
    });
}

/// Design §4 "Restart": a session left durably `closing` by an earlier
/// daemon is finished by the restart handoff before admission. Its queued
/// turn is cancelled with cause `close`, and `Closed` commits with the
/// derived result; a `resume` is then `session_closed`.
#[test]
fn the_restart_handoff_completes_a_closing_session() {
    let Some(root) = child("the_restart_handoff_completes_a_closing_session") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            earlier
                .store
                .commit_closing(via_store::ClosingRecord {
                    session_id: session.clone(),
                    operation: None,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(
            (handoff.enqueued, handoff.cancelled, handoff.closed),
            (0, 1, 1),
            "{handoff:?}"
        );
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let result = engine
            .store
            .session_close_result(&session)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result["cancelled_turns"],
            json!([format!("{}/1", session.as_str())]),
            "{result}"
        );
        let (params, raw) = resume_raw(&session, None);
        let refused = engine.resume(params, &raw).await.unwrap_err();
        assert_eq!(refused.kind, "session_closed");
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
    });
}

/// Releases a paused point on drop, so Store's writer can join even when an
/// assertion fails first.
struct Release(PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, b"");
    }
}

/// A durably `closing` session an earlier daemon left, with one queued turn
/// and one anchor of that turn that has no absence proof yet: `identified`
/// and, when `provable`, in this boot and namespace with a group id above
/// any `pid_max`, so a re-probe proves it absent. Otherwise its identity is
/// of this boot in another PID namespace, which no probe can prove.
async fn closing_with_anchor(root: &Path, provable: bool) -> SessionId {
    closing_with_anchors(root, provable, 1).await
}

/// The id of [`closing_with_anchors`]'s `n`th anchor.
fn anchor_id(n: usize) -> String {
    format!("{n}-anchor")
}

/// [`closing_with_anchor`] with `count` such anchors, [`anchor_id`]`(0..count)`.
async fn closing_with_anchors(root: &Path, provable: bool, count: usize) -> SessionId {
    let session = {
        let earlier = open(root);
        let session = new_session(&earlier).await;
        earlier
            .store
            .commit_closing(via_store::ClosingRecord {
                session_id: session.clone(),
                operation: None,
            })
            .await
            .unwrap();
        session
    };
    commit_anchors(root, &session, provable, count).await;
    session
}

/// Commits `count` `identified` anchors of `session`'s turn 1,
/// [`anchor_id`]`(0..count)`, as [`closing_with_anchor`] describes, with
/// no Engine open on `root`.
async fn commit_anchors(root: &Path, session: &SessionId, provable: bool, count: usize) {
    use std::os::unix::fs::MetadataExt;
    let store = via_store::Store::open(&root.join("state")).unwrap();
    let (_raw, journal) = store.runtime_resources().into_wire_parts();
    // An earlier boot's group is proved absent by the boot change (bead
    // via-joc): an unprovable one is of this boot, in another namespace.
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned();
    let pid_namespace = if provable {
        fs::read_link("/proc/self/ns/pid")
            .unwrap()
            .to_string_lossy()
            .into_owned()
    } else {
        "another-namespace".to_owned()
    };
    let uid = fs::metadata("/proc/self").unwrap().uid();
    for n in 0..count {
        let (id, generation) = (anchor_id(n), format!("g{n}"));
        let intent = via_store::AnchorIntent {
            anchor_id: id.clone(),
            generation: generation.clone(),
            marker: "marker".to_owned(),
            socket_path: root.join(format!("runtime/anchors/{n}.sock")),
            owner: via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: turn(1),
            },
            uid,
            boot_id: boot_id.clone(),
            pid_namespace: pid_namespace.clone(),
        };
        let via_store::CommitOutcome::Committed(receipt) =
            journal.commit_anchor_intent(intent).await
        else {
            panic!("the anchor intent did not commit");
        };
        // A group id above Linux's `pid_max` (4194304) names no group.
        let identity = via_store::AnchorIdentity {
            pid: 4_194_305,
            pgid: 4_194_305,
            uid,
            boot_id: boot_id.clone(),
            pid_namespace: pid_namespace.clone(),
            start_ticks: 1,
            marker: "marker".to_owned(),
        };
        let identified = journal
            .commit_anchor_identified(&id, &generation, receipt.record_version, identity)
            .await;
        assert!(matches!(identified, via_store::CommitOutcome::Committed(_)));
    }
}

/// Design §4 "Restart", [O1.D9] and §7.2 row 12: the restart close
/// completion's absence check re-probes the session's held group and its
/// proof is not committed. The failed write fails startup before `Closed`;
/// nothing is closed, and the scoped failure is recorded against the session.
#[test]
fn a_failed_proof_write_fails_the_restart_close_before_closed() {
    let Some(root) = child("a_failed_proof_write_fails_the_restart_close_before_closed") else {
        return;
    };
    let points = fail_first(&root, "store.journal.absence");
    run(async {
        let session = closing_with_anchor(&root, true).await;
        let engine = open(&root);
        engine.adapter.hold_capacity(
            "0-anchor".to_owned(),
            via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: via_store::TurnNumber::try_from(1).expect("turn"),
            },
            Box::new(()),
        );
        let refused = engine.hand_off_queued().await.unwrap_err();
        assert!(refused.starts_with("store_error:"), "{refused}");
        assert!(acked(&points, "store.journal.absence", 1));
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"],
            "no session.closed"
        );
        // Not committed: recorded against the session, not latched.
        assert!(!engine.store_failed());
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["scope"], "session", "{status}");
        assert_eq!(status["affected"]["addresses"], json!([session.as_str()]));
    });
}

/// As above, but the proof's commit does not answer within the bound: its
/// outcome is uncertain, so startup fails before `Closed` and the daemon
/// latches [O1, §7.2 row 12].
#[test]
fn an_uncertain_proof_write_fails_the_restart_close_before_closed() {
    let Some(root) = child("an_uncertain_proof_write_fails_the_restart_close_before_closed") else {
        return;
    };
    let points = pause_first(&root, "store.journal.absence");
    run(async {
        let session = closing_with_anchor(&root, true).await;
        let engine = open(&root);
        // Declared after the Engine, so it drops first: Store's writer is
        // released before the Engine joins it.
        let release = Release(points.join("store.journal.absence.1.release"));
        engine.adapter.hold_capacity(
            "0-anchor".to_owned(),
            via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: via_store::TurnNumber::try_from(1).expect("turn"),
            },
            Box::new(()),
        );
        // Store's writer stays paused: a `Closed` commit would wait on it.
        let refused = tokio::time::timeout(Duration::from_secs(10), engine.hand_off_queued())
            .await
            .expect("startup fails without committing `Closed`")
            .unwrap_err();
        assert!(refused.starts_with("store_error:"), "{refused}");
        assert!(engine.store_failed(), "the uncertain proof latches");
        // Store reads wait behind the paused writer: let the proof commit
        // finish first. Its reply has no reader left.
        drop(release);
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"],
            "no session.closed"
        );
    });
}

/// Design §4 "Restart", [O1.D9] and §7.2 row 12, T3 review round 2: a proof
/// write that is not committed is not lost when the same re-probe pass then
/// fails on its next page read. After the pass's first page of anchors,
/// only a page read can fail without an uncertain proof (which latches on its
/// own), so the session holds a page and one anchor: the writer is paused at
/// the first proof, the second proof is armed to fail, and the read of the
/// second page is armed to fail. Startup must still fail before `Closed`.
#[test]
fn a_failed_proof_before_a_page_read_failure_fails_the_restart_close() {
    let Some(root) = child("a_failed_proof_before_a_page_read_failure_fails_the_restart_close")
    else {
        return;
    };
    let (proof, read) = ("store.journal.absence", "store.read.stall");
    let points = count_points(&root, &[read]);
    let arm = |occurrence: u64, action: &str| {
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":occurrence,"action":action});
        fs::write(points.join(format!("{proof}.json")), command.to_string()).unwrap();
    };
    arm(1, "pause");
    run(async {
        let anchors = via_store::ANCHOR_PAGE_LIMIT as usize + 1;
        let session = closing_with_anchors(&root, true, anchors).await;
        let engine = open(&root);
        // Declared after the Engine, so it drops first: Store's writer is
        // released before the Engine joins it.
        let release = Release(points.join(format!("{proof}.1.release")));
        for n in 0..anchors {
            engine.adapter.hold_capacity(
                anchor_id(n),
                via_store::ProcessOwner::Turn {
                    session_id: session.clone(),
                    turn: via_store::TurnNumber::try_from(1).expect("turn"),
                },
                Box::new(()),
            );
        }
        let (refused, read_hit) = tokio::join!(
            async {
                tokio::time::timeout(Duration::from_secs(60), engine.hand_off_queued())
                    .await
                    .expect("startup ends")
                    .unwrap_err()
            },
            async {
                // The pass read its first page and its writer waits at the
                // first proof: the second proof fails, and so does the next
                // read, the second page's.
                while !acked(&points, proof, 1) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                arm(2, "fail_io");
                let read_hit = arm_next(&points, read);
                drop(release);
                read_hit
            }
        );
        assert!(acked(&points, proof, 2), "the second proof did not fail");
        assert!(
            acked(&points, read, read_hit),
            "{read} #{read_hit} was not reached"
        );
        assert!(
            refused.contains("an absence proof was not recorded"),
            "{refused}"
        );
        assert!(!engine.store_failed(), "not committed does not latch");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended"],
            "no session.closed"
        );
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["scope"], "session", "{status}");
    });
}

/// Design §4 "Restart": a held group no probe can prove (of this boot, in
/// another PID namespace) is ordinary unproved absence, not a Store failure. The completion still
/// commits `Closed`, and its cleanup derives `uncertain` from the missing
/// proof.
#[test]
fn an_unprovable_group_leaves_the_restart_close_cleanup_uncertain() {
    let Some(root) = child("an_unprovable_group_leaves_the_restart_close_cleanup_uncertain") else {
        return;
    };
    run(async {
        let session = closing_with_anchor(&root, false).await;
        let engine = open(&root);
        engine.adapter.hold_capacity(
            "0-anchor".to_owned(),
            via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: via_store::TurnNumber::try_from(1).expect("turn"),
            },
            Box::new(()),
        );
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!((handoff.cancelled, handoff.closed), (1, 1), "{handoff:?}");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let result = engine
            .store
            .session_close_result(&session)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result["cleanup"], "uncertain", "{result}");
        assert!(!engine.store_failed());
    });
}

/// Design §4 steps 2–4 [r1.5]: after an idle stop is accepted a new close is
/// `daemon_stopping`, and a keyed replay of a committed close still replays
/// its result.
#[test]
fn a_close_after_an_idle_stop_is_fenced_and_a_replay_still_replays() {
    let Some(root) = child("a_close_after_an_idle_stop_is_fenced_and_a_replay_still_replays")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let other = new_session(&engine).await;
        // Launches fail here: each turn ends and leaves no active work.
        dispatch(&engine, &other).await;
        let (first, ()) = tokio::join!(
            close(&engine, &session, Some("k")),
            dispatch_closing(&engine, &session)
        );
        let first = first.unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        let plain = serde_json::from_value(json!({})).unwrap();
        assert_eq!(
            engine.request_stop(&plain).await.unwrap(),
            super::StopMode::Idle
        );
        let fenced = tokio::time::timeout(Duration::from_secs(5), close(&engine, &other, None))
            .await
            .expect("the fence replies at once");
        assert_eq!(fenced.unwrap_err().kind, "daemon_stopping");
        assert_eq!(close(&engine, &session, Some("k")).await.unwrap(), first);
    });
}

fn plain() -> DaemonStopParams {
    serde_json::from_value(json!({})).unwrap()
}

/// Design §6.3 [r3.5, r5.12]: with no active turn, a plain stop is still
/// refused while a session is in the durable closing set, which
/// `daemon/status` reports; once `Closed` commits it is accepted.
#[test]
fn a_plain_stop_is_refused_while_a_session_is_closing() {
    let Some(root) = child("a_plain_stop_is_refused_while_a_session_is_closing") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (closed, (), ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session),
            async {
                engine.faults.granted.notified().await;
                assert_eq!(engine.active(), 0);
                assert_eq!(engine.counts().closing, 1);
                let refused = engine.request_stop(&plain()).await.unwrap_err();
                assert_eq!(refused.message, "sessions are active");
                assert_eq!(engine.stop_mode(), None);
                engine.faults.release.notify_one();
            }
        );
        assert_eq!(closed.unwrap()["state"], "closed");
        assert_eq!(engine.counts().closing, 0);
        assert_eq!(
            engine.request_stop(&plain()).await.unwrap(),
            super::StopMode::Idle
        );
    });
}

/// Design §6.3 [O3, r5.12]: the force set is the sessions with a queued,
/// claimed, cancelling, running or settling turn. A session whose close
/// is in progress with no turn left is not in it, and stays for its close.
#[test]
fn the_force_set_leaves_out_a_session_with_only_a_close_in_progress() {
    let Some(root) = child("the_force_set_leaves_out_a_session_with_only_a_close_in_progress")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let closing = new_session(&engine).await;
        // A queued turn no dispatcher has claimed.
        let queued = new_session(&engine).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (closed, (), ()) = tokio::join!(
            close(&engine, &closing, None),
            dispatch_closing(&engine, &closing),
            async {
                engine.faults.granted.notified().await;
                engine.request_stop(&force()).await.unwrap();
                let set = super::lock(&engine.force_sessions).clone();
                assert_eq!(set, Some(vec![queued.clone()]));
                engine.faults.release.notify_one();
            }
        );
        assert_eq!(closed.unwrap_err().kind, "daemon_stopping");
    });
}

/// T3-S3 round 1, decision 1 (design §6.3 [O3]): each slot is read for
/// the force set in one slot-state section. A session whose only turn left
/// the queue for `running` is in the set; once its run loop is done with
/// the turn, it is not. (Characterization: the move itself is one section.)
#[test]
fn the_force_set_reads_a_slot_in_one_section() {
    let Some(root) = child("the_force_set_reads_a_slot_in_one_section") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let slot = engine.slot(&session).unwrap();
        let _orders = slot.start_running(
            turn(1),
            tokio::time::Instant::now(),
            super::progress::Progress::starting(1),
        );
        assert!(slot.queued().is_empty());
        assert_eq!(engine.unfinished_sessions(), std::slice::from_ref(&session));
        slot.finish_running(turn(1));
        assert!(engine.unfinished_sessions().is_empty());
    });
}

/// T3-S3 round 1, decision 2 (design §6.8 step 3): a dispatcher that has
/// not joined still owns its session. Turn 1 was handed to final shutdown,
/// and the dispatcher is held in turn 2's force-path cancellation read when
/// final shutdown settles: nothing of that session is settled, neither turn
/// 1's forced terminal nor the closure; both stay for restart recovery, and
/// the shutdown is not clean.
#[test]
fn final_settlement_skips_a_session_whose_dispatcher_has_not_joined() {
    let Some(root) = child("final_settlement_skips_a_session_whose_dispatcher_has_not_joined")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.granted.notified().await;
            engine.request_stop(&force()).await.unwrap();
            engine
                .faults
                .hold_cancel_read
                .store(true, Ordering::Release);
            engine.faults.release.notify_one();
            // Turn 1 was handed off; the dispatcher holds turn 2's read.
            engine.faults.granted.notified().await;
            assert_eq!(super::lock(&engine.forced).len(), 1, "turn 1 handed off");
            let report = shutdown(&engine).await;
            assert!(!report.is_clean(), "{report:?}");
            assert_eq!(report.unclosed_sessions, 1, "{report:?}");
            assert_eq!(report.unresolved_turns, 2, "{report:?}");
            let types = event_types(&engine, &session).await;
            assert!(
                !types.iter().any(|kind| kind == "turn.ended"),
                "final shutdown settled a turn its dispatcher still owns: {types:?}"
            );
            engine.faults.release.notify_one();
        });
    });
}

/// Design §6.8 entry [r3.2]: under a drain, `close` still works until
/// daemon main enters final shutdown; from entry on, new close work is
/// `daemon_stopping`, and a keyed replay of a committed close replays.
#[test]
fn final_shutdown_entry_fences_new_close_work_under_drain() {
    let Some(root) = child("final_shutdown_entry_fences_new_close_work_under_drain") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let other = new_session(&engine).await;
        // Launches fail here: each turn ends and leaves no active work.
        dispatch(&engine, &other).await;
        let drain = serde_json::from_value(json!({"drain":true})).unwrap();
        assert_eq!(
            engine.request_stop(&drain).await.unwrap(),
            super::StopMode::Drain
        );
        let (first, ()) = tokio::join!(
            close(&engine, &session, Some("k")),
            dispatch_closing(&engine, &session)
        );
        let first = first.unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        let entry = engine.enter_final_shutdown().await;
        assert_eq!(entry.active, 0, "{entry:?}");
        let fenced = tokio::time::timeout(Duration::from_secs(5), close(&engine, &other, None))
            .await
            .expect("the fence replies at once");
        assert_eq!(fenced.unwrap_err().kind, "daemon_stopping");
        assert_eq!(close(&engine, &session, Some("k")).await.unwrap(), first);
    });
}

/// Design §8: the re-probe loop returns at final-shutdown entry and on
/// force, so final shutdown's first step joins it at once.
#[test]
fn the_reprobe_loop_returns_at_entry_and_on_force() {
    let Some(root) = child("the_reprobe_loop_returns_at_entry_and_on_force") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let ((), _) = tokio::join!(
            async {
                tokio::time::timeout(Duration::from_secs(2), engine.reprobe())
                    .await
                    .expect("entry ends the loop");
            },
            engine.enter_final_shutdown()
        );
        drop(engine);
        let forced = open(&root);
        let stop = force();
        let ((), _) = tokio::join!(
            async {
                tokio::time::timeout(Duration::from_secs(2), forced.reprobe())
                    .await
                    .expect("force ends the loop");
            },
            forced.request_stop(&stop)
        );
    });
}

/// T3-S3 round 1, decision 6 (design §8): the re-probe backoff resets to
/// 1 s on every added holding, including one added while the loop waits.
/// A held group with no identity keeps its token at every pass: after the
/// passes at 1, 3 and 7 s the loop waits 8 s. A holding added once the
/// third pass began is re-probed within 1 s (2.5 s allowed), not 8 s later.
#[test]
fn an_added_holding_resets_the_reprobe_backoff() {
    let Some(root) = child("an_added_holding_resets_the_reprobe_backoff") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let passes = || engine.faults.reprobe_passes.load(Ordering::Acquire);
        engine.adapter.hold_capacity(
            "0-held".to_owned(),
            via_store::ProcessOwner::Turn {
                session_id: session.clone(),
                turn: via_store::TurnNumber::try_from(1).expect("turn"),
            },
            Box::new(()),
        );
        let stop = force();
        let ((), ()) = tokio::join!(engine.reprobe(), async {
            // During the third pass or the 8 s wait after it.
            until(|| passes() == 3).await;
            engine.adapter.hold_capacity(
                "1-held".to_owned(),
                via_store::ProcessOwner::Turn {
                    session_id: session.clone(),
                    turn: via_store::TurnNumber::try_from(1).expect("turn"),
                },
                Box::new(()),
            );
            let added = tokio::time::Instant::now();
            let reset = tokio::time::timeout(Duration::from_millis(2_500), async {
                while passes() < 4 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            assert!(
                reset.is_ok(),
                "no pass within 2.5 s of the addition ({:?})",
                added.elapsed()
            );
            engine.request_stop(&stop).await.unwrap();
        });
    });
}

/// T3-S5 round 1, decision 1 (design §7.1, §7.2 rows 5 and 6 [O1.D2]): a
/// turn whose event already failed cleanly (its first failure, scoped)
/// then reports an uncertain Route Store failure, such as a raw write
/// during cleanup. The uncertain outcome still latches, and the first note
/// stays the turn's, for its resolution write.
#[test]
fn a_later_uncertain_route_failure_latches_after_a_clean_first_failure() {
    let Some(root) = child("a_later_uncertain_route_failure_latches_after_a_clean_first_failure")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let slot =
            super::queue::Slot::new(super::journal::Head::new(Some(2)), std::sync::Weak::new());
        let mut record = super::TurnRecord {
            session: session.clone(),
            turn: turn(1),
            head: super::journal::Head::new(Some(2)),
            accepted: None,
            first_failure: Some(super::FailureNote {
                site: super::latch::FailureSite::Event,
                outcome: super::latch::WriteOutcome::NotCommitted,
            }),
            uncertain: None,
            steps: super::progress::StepTracker::default(),
            vendor: super::lane::VendorRecord::default(),
        };
        assert!(!engine.store_failed(), "the clean failure is scoped");
        let cause = via_adapters::RouteError::Store {
            turn: turn(1),
            kind: via_adapters::StoreFailure::Uncertain,
        };
        engine
            .route_failed(&slot, &mut record, Some(&cause), false)
            .await;
        assert!(engine.store_failed(), "the uncertain failure latched");
        let first = record.first_failure.expect("the first note is kept");
        assert_eq!(first.site, super::latch::FailureSite::Event);
        assert_eq!(first.outcome, super::latch::WriteOutcome::NotCommitted);
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["scope"], "daemon");
        assert_eq!(status["kind"], "commit_uncertain");
    });
}

/// T3-S5 round 1, decision 3 (design §7.2 row 5): an observation still
/// queued when `execute` completes is committed by the completion's drain.
/// When that write is not committed (the record's head read fails and
/// writes nothing), the turn's stop order with cause `store` attaches, as
/// in the observation branch, so the disposition carries row 5's `cancel`
/// evidence.
#[test]
fn a_drained_observation_whose_write_fails_attaches_the_store_order() {
    let Some(root) = child("a_drained_observation_whose_write_fails_attaches_the_store_order")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let slot = engine.slot(&session).unwrap();
        let wall = tokio::time::Instant::now() + Duration::from_secs(3600);
        let (_route, orders) =
            slot.start_running(turn(1), wall, super::progress::Progress::starting(1));
        let watched = orders.clone();
        // A session Store does not hold: the head read writes nothing.
        let mut record = super::TurnRecord {
            session: SessionId::try_from("s_000000000000").unwrap(),
            turn: turn(1),
            head: super::journal::Head::new(None),
            accepted: None,
            first_failure: None,
            uncertain: None,
            steps: super::progress::StepTracker::default(),
            vendor: super::lane::VendorRecord::default(),
        };
        let effective: crate::intake::Effective = serde_json::from_value(json!({
            "model":"fake","effort":null,"bound":null,
            "deadlines":{"wall_ms":30_000,"idle_ms":600_000},"max_steps":null
        }))
        .unwrap();
        // Model output after a tool result ends step 1: its row's commit
        // is the drained write (Task 4 design §3.2).
        let _ = record.steps.accept();
        let marks = |model: bool, ended: &[&str]| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: None,
            observation: via_adapters::Observation::Progress(via_adapters::ProgressMarks {
                model,
                tools_started: Vec::new(),
                tools_ended: ended.iter().map(|id| (*id).to_owned()).collect(),
                usage: None,
            }),
        };
        let queued = vec![marks(false, &["t"]), marks(true, &[])];
        engine
            .drain_queued((&slot, None), &mut record, &effective, orders, queued)
            .await;
        let note = record.first_failure.expect("the drained write failed");
        assert_eq!(note.outcome, super::latch::WriteOutcome::NotCommitted);
        let order = watched.borrow().clone();
        let order = order.expect("row 5's stop order attached");
        assert!(matches!(order.cause, via_adapters::StopCause::Store));
        assert!(!engine.store_failed(), "the failure is scoped");
    });
}

/// Failpoint token of a child that arms a Store seam.
const FAILPOINT_TOKEN: &str = "engine-tests-failpoint-token";

/// In a child, activates Store's failpoints before the Engine opens, with
/// `point` failing its first hit (`fail_io`); returns their directory.
fn fail_first(root: &Path, point: &str) -> PathBuf {
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let command = json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io"});
    fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    dir
}

/// In a child, activates Store's failpoints before the Engine opens, with
/// `point` pausing its first hit until its release file exists; returns
/// their directory.
fn pause_first(root: &Path, point: &str) -> PathBuf {
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let command = json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"pause"});
    fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    dir
}

/// T3-S5 round 1, decision 10 (design §7.1): SQLite corruption on the
/// session-head read before a terminal commit (`store.read.corrupt.next_seq`)
/// reaches the failure hook as `Corrupt`, which latches even at final
/// shutdown's scoped forced-terminal site. While serving, the head is
/// unknown there only after an uncertain write, which has already latched
/// (the restart handoff's terminal fails startup on any error), so the
/// record here starts with an unknown head.
#[test]
fn a_corrupt_head_read_before_a_terminal_latches() {
    let Some(root) = child("a_corrupt_head_read_before_a_terminal_latches") else {
        return;
    };
    let points = fail_first(&root, "store.read.corrupt.next_seq");
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let started = super::Started {
            session: session.clone(),
            turn: turn(1),
            queued_at: rfc3339(std::time::SystemTime::now()),
            first_seq: 1,
            submitted: None,
            folder: None,
            cwd: None,
            plan: Box::default(),
        };
        let record = super::TurnRecord {
            session: session.clone(),
            turn: turn(1),
            head: super::journal::Head::new(None),
            accepted: None,
            first_failure: None,
            uncertain: None,
            steps: super::progress::StepTracker::default(),
            vendor: super::lane::VendorRecord::default(),
        };
        let terminal = super::Terminal {
            state: "failed",
            failure: Some(super::failure(
                crate::api::FailureClass::Store,
                "a turn event could not be recorded".to_owned(),
                None,
            )),
            stop_reason: "error",
            vendor_stop_reason: None,
            final_text: Some(String::new()),
            final_text_file: None,
            exit: None,
            warnings: Vec::new(),
            cancel: None,
            quiescent: false,
        };
        let finished = engine.finish(&started, record, terminal, false, None).await;
        assert_eq!(finished.unwrap_err().kind, "store_error");
        assert!(points.join("store.read.corrupt.next_seq.1.ack").exists());
        assert_corruption_latched(&engine);
    });
}

/// T3-S5 round 1, decision 10 (design §7.1): SQLite corruption on the force
/// closure pass's session-head read latches, and the session counts as
/// unclosed. Since round 2 (decision 11) Store's read reply reports it,
/// once. The pass reads the head from Store only for a session with no
/// slot or an unknown head. End to end every force session keeps its slot,
/// whose head its last write left known (an unknown one follows a latching
/// write, which skips the pass), so the slot is removed here.
#[test]
fn a_corrupt_head_read_in_the_closure_pass_latches() {
    let Some(root) = child("a_corrupt_head_read_in_the_closure_pass_latches") else {
        return;
    };
    let points = fail_first(&root, "store.read.corrupt.next_seq");
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        cancel(&engine, &session, 1).await.unwrap();
        super::lock(&engine.sessions).remove(&session);
        super::lock(&engine.force_sessions).replace(vec![session.clone()]);
        let report = shutdown(&engine).await;
        assert!(points.join("store.read.corrupt.next_seq.1.ack").exists());
        assert!(report.store_failed, "{report:?}");
        assert_eq!(report.unclosed_sessions, 1, "{report:?}");
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["kind"], "corrupt_store");
        // Store's read reply reported it, once (T3-S5 round 2, decision 11).
        assert_eq!(status["count"], 1, "{status}");
        assert!(
            !event_types(&engine, &session)
                .await
                .contains(&"session.closed".to_owned())
        );
    });
}

/// T3-S5 round 1, decision 10 (design §7.1, §7.2 row 2): SQLite corruption
/// on the session-head read of row 2's resolution write
/// (`commit_submit_failed`) is reported as `corrupt_store`, not as a failed
/// commit. The dispatcher's slot is fresh after a restart, so its head is
/// unknown; the slot here starts that way.
#[test]
fn a_corrupt_head_read_before_a_submit_failed_write_is_corrupt() {
    let Some(root) = child("a_corrupt_head_read_before_a_submit_failed_write_is_corrupt") else {
        return;
    };
    let points = fail_first(&root, "store.read.corrupt.next_seq");
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let queueing = engine.queueing(&session, turn(1)).await.unwrap();
        // T4-5 review round 1: the history fallback keeps the session's
        // frozen `cwd` for the envelope it builds.
        assert_eq!(
            queueing.cwd.as_deref(),
            engine.cwd.to_str(),
            "the rebuilt queueing lost the frozen cwd"
        );
        let slot = super::queue::Slot::new(super::journal::Head::new(None), std::sync::Weak::new());
        engine
            .submit_failed(&slot, &session, turn(1), queueing, "row unreadable")
            .await;
        assert!(points.join("store.read.corrupt.next_seq.1.ack").exists());
        assert_corruption_latched(&engine);
        let types = event_types(&engine, &session).await;
        assert_eq!(types, ["turn.queued"], "nothing was written");
    });
}

/// In a child, activates Store's failpoints before the Engine opens and
/// counts each of `points`: a command under another token is refused at
/// every hit, leaving `<point>.<n>.refused`. Returns their directory.
fn count_points(root: &Path, points: &[&str]) -> PathBuf {
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    for point in points {
        let command = json!({"token":"counting-only-token","occurrence":1,"action":"pause"});
        fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    }
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    dir
}

/// Arms counted `point` to fail its next hit (`fail_io`); returns that
/// occurrence.
fn arm_next(dir: &Path, point: &str) -> u64 {
    arm_next_with(dir, point, &json!({"action":"fail_io"}))
}

/// Arms counted `point`'s next hit with `action`'s members; returns that
/// occurrence.
fn arm_next_with(dir: &Path, point: &str, action: &Value) -> u64 {
    let prefix = format!("{point}.");
    let counted = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            name.strip_prefix(&prefix)?
                .strip_suffix(".refused")?
                .parse::<u64>()
                .ok()
        })
        .max()
        .unwrap_or(0);
    let next = counted + 1;
    let mut command = action.clone();
    command["token"] = json!(FAILPOINT_TOKEN);
    command["occurrence"] = json!(next);
    fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    next
}

/// Whether `point`'s occurrence `n` acted: its acknowledgement exists.
fn acked(dir: &Path, point: &str, n: u64) -> bool {
    dir.join(format!("{point}.{n}.ack")).exists()
}

/// Asserts the latch's phase one ran with `corrupt_store` (design §7.1),
/// recorded once: Store's read reply reported the one corrupt read, and
/// no aborted write recorded it again (T3-S5 round 3, decision 13).
fn assert_corruption_latched(engine: &Engine) {
    assert!(engine.store_failed(), "the corrupt read latched");
    let status = engine.store_failure_status().unwrap();
    assert_eq!(status["kind"], "corrupt_store", "{status}");
    assert_eq!(status["scope"], "daemon", "{status}");
    assert_eq!(status["count"], 1, "one failure, one record: {status}");
}

/// The force closure pass of one session whose only turn was cancelled,
/// with `point` failing its next hit as SQLite corruption.
fn closure_read_corruption(root: &Path, point: &str) {
    let points = count_points(root, &[point]);
    run(async {
        let engine = open(root);
        let session = new_session(&engine).await;
        cancel(&engine, &session, 1).await.unwrap();
        super::lock(&engine.force_sessions).replace(vec![session.clone()]);
        let n = arm_next(&points, point);
        let report = shutdown(&engine).await;
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        assert_corruption_latched(&engine);
        assert!(report.store_failed, "{report:?}");
        assert_eq!(report.unclosed_sessions, 1, "{report:?}");
    });
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// closure pass's snapshot read (`stop.rs` `close_forced`) latches.
#[test]
fn a_corrupt_snapshot_read_in_the_closure_pass_latches() {
    let Some(root) = child("a_corrupt_snapshot_read_in_the_closure_pass_latches") else {
        return;
    };
    closure_read_corruption(&root, "store.read.corrupt.snapshot");
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// closure pass's predecessor read (`stop.rs` `close_forced`) latches.
#[test]
fn a_corrupt_predecessors_read_in_the_closure_pass_latches() {
    let Some(root) = child("a_corrupt_predecessors_read_in_the_closure_pass_latches") else {
        return;
    };
    closure_read_corruption(&root, "store.read.corrupt.predecessors");
}

/// A turn record of `session`'s turn 1 at a known head, optionally with
/// an uncertain event at sequence 2 to reconcile.
fn turn_one(session: &SessionId, uncertain: bool) -> super::TurnRecord {
    super::TurnRecord {
        session: session.clone(),
        turn: turn(1),
        head: super::journal::Head::new(Some(2)),
        accepted: None,
        first_failure: None,
        uncertain: uncertain.then_some(super::journal::UncertainEvent {
            seq: 2,
            event: serde_json::Value::Null,
            accepted: None,
        }),
        steps: super::progress::StepTracker::default(),
        vendor: super::lane::VendorRecord::default(),
    }
}

/// Turn 1's `Started`, never submitted.
fn started_one(session: &SessionId) -> super::Started {
    super::Started {
        session: session.clone(),
        turn: turn(1),
        queued_at: rfc3339(std::time::SystemTime::now()),
        first_seq: 1,
        submitted: None,
        folder: None,
        cwd: None,
        plan: Box::default(),
    }
}

/// A `failed(store)` terminal.
fn store_terminal() -> super::Terminal {
    super::Terminal {
        state: "failed",
        failure: Some(super::failure(
            crate::api::FailureClass::Store,
            "a turn event could not be recorded".to_owned(),
            None,
        )),
        stop_reason: "error",
        vendor_stop_reason: None,
        final_text: Some(String::new()),
        final_text_file: None,
        exit: None,
        warnings: Vec::new(),
        cancel: None,
        quiescent: false,
    }
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// terminal commit's reconcile read (`drive.rs` `commit_turn_ended_with`)
/// latches; the caller's reply is the same `store_error`.
#[test]
fn a_corrupt_reconcile_read_before_a_terminal_latches() {
    let Some(root) = child("a_corrupt_reconcile_read_before_a_terminal_latches") else {
        return;
    };
    let point = "store.read.corrupt.events";
    let points = count_points(&root, &[point]);
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let n = arm_next(&points, point);
        let finished = engine
            .finish(
                &started_one(&session),
                turn_one(&session, true),
                store_terminal(),
                false,
                None,
            )
            .await;
        assert_eq!(finished.unwrap_err().kind, "store_error");
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        assert_corruption_latched(&engine);
    });
}

/// Final shutdown's batch for turn 1 of a session with turn 2 queued, with
/// `record` as turn 1's and `point` failing its next hit as SQLite
/// corruption: the batch is skipped. A step 1 read skips it before its
/// write, so phase two waits for final shutdown's entry; a read the write
/// needs aborts that write, whose hook call finishes phase two.
fn batch_read_corruption(
    root: &Path,
    point: &str,
    record: fn(&SessionId) -> super::TurnRecord,
    aborts_write: bool,
) {
    let points = count_points(root, &[point]);
    run(async {
        let engine = open(root);
        let session = new_session(&engine).await;
        resume(&engine, &session, None).await;
        let affected = super::batch::AffectedTurn {
            started: started_one(&session),
            record: record(&session),
            terminal: store_terminal(),
        };
        let n = arm_next(&points, point);
        let mut batches = super::batch::FailureBatches::default();
        let deadline = Deadline::at(tokio::time::Instant::now() + Duration::from_secs(10));
        engine
            .resolve_affected(affected, deadline, &mut batches)
            .await;
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        assert_corruption_latched(&engine);
        assert_eq!((batches.committed, batches.skipped), (0, 1));
        // Phase two waits for `admission`: the aborted write's hook call or
        // final shutdown's entry takes it.
        assert_eq!(engine.latch_finalized(), aborts_write);
        engine.enter_final_shutdown().await;
        assert!(
            engine.latch_finalized(),
            "final shutdown's entry finished it"
        );
    });
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// batch's result read (`batch.rs` step 1) latches. Task 4 §6.7: that read
/// is now the terminal's facts, not its envelope.
#[test]
fn a_corrupt_result_read_in_the_batch_latches() {
    let Some(root) = child("a_corrupt_result_read_in_the_batch_latches") else {
        return;
    };
    batch_read_corruption(
        &root,
        "store.read.corrupt.terminal_facts",
        |session| turn_one(session, true),
        false,
    );
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// batch's reconcile read (`batch.rs` step 1) latches.
#[test]
fn a_corrupt_reconcile_read_in_the_batch_latches() {
    let Some(root) = child("a_corrupt_reconcile_read_in_the_batch_latches") else {
        return;
    };
    batch_read_corruption(
        &root,
        "store.read.corrupt.events",
        |session| turn_one(session, true),
        false,
    );
}

/// T3-S5 round 2, decision 11 (design §7.1): SQLite corruption on the
/// batch's queued-row read (`batch.rs` step 1) latches.
#[test]
fn a_corrupt_queued_row_read_in_the_batch_latches() {
    let Some(root) = child("a_corrupt_queued_row_read_in_the_batch_latches") else {
        return;
    };
    batch_read_corruption(
        &root,
        "store.read.corrupt.queued_turn",
        |session| turn_one(session, true),
        false,
    );
}

/// T3-S5 round 3, decision 13 (design §7.1, §7.5): SQLite corruption on
/// the batch's session-head read (`store.read.corrupt.next_seq`) aborts the
/// batch's write. Store's read reply recorded it, so the batch records no
/// second failure; the batch is still skipped and the latch stands. The
/// record's head is unknown, as after the uncertain write that makes the
/// batch read it.
#[test]
fn a_corrupt_head_read_in_the_batch_records_one_failure() {
    let Some(root) = child("a_corrupt_head_read_in_the_batch_records_one_failure") else {
        return;
    };
    batch_read_corruption(
        &root,
        "store.read.corrupt.next_seq",
        |session| super::TurnRecord {
            head: super::journal::Head::new(None),
            ..turn_one(session, false)
        },
        true,
    );
}

/// T3-S5 round 3, decision 13 (design §7.1, §7.5): SQLite corruption on
/// the acceptance's session-head read (`drive.rs` `observe`,
/// `store.read.corrupt.next_seq`) aborts the acceptance write. Store's read
/// reply recorded it, so `store_failure.count` is 1; the turn keeps its
/// first failure (row 5) and the latch stands. The record's head is
/// unknown, as after an uncertain write.
#[test]
fn a_corrupt_head_read_before_an_acceptance_records_one_failure() {
    let Some(root) = child("a_corrupt_head_read_before_an_acceptance_records_one_failure") else {
        return;
    };
    let point = "store.read.corrupt.next_seq";
    let points = count_points(&root, &[point]);
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let slot = engine.slot(&session).unwrap();
        let wall = tokio::time::Instant::now() + Duration::from_secs(3600);
        let (_route, orders) =
            slot.start_running(turn(1), wall, super::progress::Progress::starting(1));
        let mut record = super::TurnRecord {
            head: super::journal::Head::new(None),
            ..turn_one(&session, false)
        };
        let effective: crate::intake::Effective = serde_json::from_value(json!({
            "model":"fake","effort":null,"bound":null,
            "deadlines":{"wall_ms":30_000,"idle_ms":600_000},"max_steps":null
        }))
        .unwrap();
        let vendor_turn = via_adapters::VendorTurnId::try_from("v_1".to_owned()).unwrap();
        let accepted = via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(vendor_turn.clone()),
            observation: via_adapters::Observation::Accepted(
                via_adapters::observation::Acceptance {
                    correlation: via_adapters::AcceptanceToken::try_from(1).unwrap(),
                    vendor_turn_id: Some(vendor_turn),
                    instance: None,
                },
            ),
        };
        let n = arm_next(&points, point);
        engine
            .drain_queued(
                (&slot, None),
                &mut record,
                &effective,
                orders,
                vec![accepted],
            )
            .await;
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        let note = record.first_failure.expect("the acceptance write failed");
        assert_eq!(note.site, super::latch::FailureSite::Event);
        assert!(record.accepted.is_none(), "nothing was accepted");
        assert_corruption_latched(&engine);
    });
}

/// T3-S5 round 3, decision 13 (design §7.1, §7.3, §7.5): when a read
/// streak expires, SQLite corruption on the queueing read that row 2's
/// resolution write needs (`store.read.corrupt.events`) aborts that write.
/// The expired streak records its own failure; Store's read reply records
/// the corruption, which stays the latest, and the aborted resolution
/// write records nothing more: two failures, two records.
#[test]
fn a_corrupt_queueing_read_after_a_read_streak_records_one_failure() {
    let Some(root) = child("a_corrupt_queueing_read_after_a_read_streak_records_one_failure")
    else {
        return;
    };
    let point = "store.read.corrupt.events";
    let points = count_points(&root, &[point]);
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let slot = engine.slot(&session).unwrap();
        let n = arm_next(&points, point);
        engine.read_expired(&slot, &session, turn(1)).await;
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        assert!(engine.store_failed(), "the corrupt read latched");
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["kind"], "corrupt_store", "{status}");
        assert_eq!(status["scope"], "daemon", "{status}");
        assert_eq!(status["count"], 2, "the streak and the read: {status}");
        let types = event_types(&engine, &session).await;
        assert_eq!(types, ["turn.queued"], "nothing was written");
    });
}

/// A session whose only turn was cancelled and which Store then closed
/// with the closure pass's `session.closed`, as a forced terminal whose
/// reply was lost leaves it.
async fn durably_closed_session(engine: &Engine) -> SessionId {
    let session = new_session(engine).await;
    cancel(engine, &session, 1).await.unwrap();
    let event = Event {
        seq: 3,
        session_id: &session,
        turn: None,
        late: false,
        at: &rfc3339(std::time::SystemTime::now()),
        body: EventBody::SessionClosed {
            reason: super::drive::FORCE_CLOSE_REASON,
        },
    }
    .to_value()
    .unwrap();
    assert!(
        engine
            .store
            .commit_session_closed(&session, event)
            .await
            .unwrap()
    );
    session
}

/// T3-S5 round 2, decision 12 (design §6.8, §7.4): after a latch the
/// closure pass does not run; it counts each force session Store does not
/// read as closed. A durably closed session is not counted; an open one and
/// one whose snapshot read is corrupt (`store.read.corrupt.snapshot`) are.
#[test]
fn after_a_latch_the_closure_pass_counts_durably_open_sessions() {
    let Some(root) = child("after_a_latch_the_closure_pass_counts_durably_open_sessions") else {
        return;
    };
    let point = "store.read.corrupt.snapshot";
    let points = count_points(&root, &[point]);
    run(async {
        let engine = open(&root);
        let closed = durably_closed_session(&engine).await;
        let open_session = new_session(&engine).await;
        let unreadable = new_session(&engine).await;
        super::lock(&engine.force_sessions).replace(vec![
            closed.clone(),
            open_session.clone(),
            unreadable.clone(),
        ]);
        engine.latch().await;
        // The pass reads the three snapshots in order: the third fails.
        let n = arm_next(&points, point) + 2;
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":n,"action":"fail_io"});
        fs::write(points.join(format!("{point}.json")), command.to_string()).unwrap();
        let report = shutdown(&engine).await;
        assert!(acked(&points, point, n), "{point} #{n} was not reached");
        assert_eq!(report.unclosed_sessions, 2, "{report:?}");
        assert_corruption_latched(&engine);
    });
}

/// T3-S5 round 3, decision 14 (design §6.8, §7.4): after a latch, an
/// unjoined force session is counted by its durable state too. A durably
/// closed one is not counted; an open one is, and so is an open joined
/// session after them. Unjoined sessions get no closure write.
#[test]
fn after_a_latch_unjoined_sessions_count_by_their_durable_state() {
    let Some(root) = child("after_a_latch_unjoined_sessions_count_by_their_durable_state") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let closed = durably_closed_session(&engine).await;
        let open_unjoined = new_session(&engine).await;
        let open_joined = new_session(&engine).await;
        super::lock(&engine.force_sessions).replace(vec![
            closed.clone(),
            open_unjoined.clone(),
            open_joined.clone(),
        ]);
        let _closed_dispatcher = engine.dispatching(&closed);
        let _open_dispatcher = engine.dispatching(&open_unjoined);
        engine.latch().await;
        let report = shutdown(&engine).await;
        assert_eq!(report.unjoined_dispatchers, 2, "{report:?}");
        assert_eq!(report.unclosed_sessions, 2, "{report:?}");
        let types = event_types(&engine, &open_unjoined).await;
        assert!(!types.contains(&"session.closed".to_owned()), "{types:?}");
    });
}

/// T3-S5 round 3, decision 14 (design §6.8, §7.4): after a latch, when
/// every force session is unjoined the pass visits none of them, and each
/// still counts only if Store does not read it closed.
#[test]
fn after_a_latch_only_unjoined_sessions_count_by_their_durable_state() {
    let Some(root) = child("after_a_latch_only_unjoined_sessions_count_by_their_durable_state")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let closed = durably_closed_session(&engine).await;
        let open_unjoined = new_session(&engine).await;
        super::lock(&engine.force_sessions).replace(vec![closed.clone(), open_unjoined.clone()]);
        let _closed_dispatcher = engine.dispatching(&closed);
        let _open_dispatcher = engine.dispatching(&open_unjoined);
        engine.latch().await;
        let report = shutdown(&engine).await;
        assert_eq!(report.unclosed_sessions, 1, "{report:?}");
    });
}

/// T3-S5 round 4, decision 16 (design §6.8): without a latch, an unjoined
/// force session is also counted by its durable state. A durably closed one
/// is not counted; an open one is. Neither gets a closure write.
#[test]
fn without_a_latch_unjoined_sessions_count_by_their_durable_state() {
    let Some(root) = child("without_a_latch_unjoined_sessions_count_by_their_durable_state") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let closed = durably_closed_session(&engine).await;
        let open_unjoined = new_session(&engine).await;
        super::lock(&engine.force_sessions).replace(vec![closed.clone(), open_unjoined.clone()]);
        let _closed_dispatcher = engine.dispatching(&closed);
        let _open_dispatcher = engine.dispatching(&open_unjoined);
        let report = shutdown(&engine).await;
        assert!(!report.store_failed, "{report:?}");
        assert_eq!(report.unjoined_dispatchers, 2, "{report:?}");
        assert_eq!(report.unclosed_sessions, 1, "{report:?}");
        let types = event_types(&engine, &open_unjoined).await;
        assert!(!types.contains(&"session.closed".to_owned()), "{types:?}");
    });
}

/// Turn 2 of a new session is running in `engine` (turn 1 ended at its
/// failed launch), with its lane mapping `fake-turn-1` to turn 1,
/// `fake-turn-2` to turn 2, and `gone` evicted past the mapping bound.
async fn running_turn_2(
    engine: &Engine,
    root: &Path,
) -> (
    SessionId,
    std::sync::Arc<super::Slot>,
    super::lane::LaneClaim,
    super::TurnRecord,
    crate::intake::Effective,
    tokio::sync::watch::Receiver<Option<via_adapters::StopOrder>>,
) {
    running_turn_2_with(engine, root, true).await
}

/// [`running_turn_2`], with `fake-turn-2` mapped only when `accepted`.
async fn running_turn_2_with(
    engine: &Engine,
    root: &Path,
    accepted: bool,
) -> (
    SessionId,
    std::sync::Arc<super::Slot>,
    super::lane::LaneClaim,
    super::TurnRecord,
    crate::intake::Effective,
    tokio::sync::watch::Receiver<Option<via_adapters::StopOrder>>,
) {
    let session = new_session(engine).await;
    // Turn 1 ends: the absent anchor fails its launch.
    dispatch(engine, &session).await;
    let (slot, record, effective, orders) = turn_2_running(engine, &session).await;
    let route = engine
        .store
        .session_snapshot(&session)
        .await
        .unwrap()
        .unwrap()
        .route;
    let lane = engine
        .open_lane(
            &session,
            (
                (&route, &plain_effective(), frozen_inherit(&route)),
                root.to_path_buf(),
            ),
            resident(engine),
        )
        .await;
    // `gone` is evicted by the bound's worth of later vendor turns.
    lane.map_vendor_turn("gone", turn(1));
    for filler in 1..super::lane::VENDOR_TURNS {
        lane.map_vendor_turn(&format!("filler-{filler}"), turn(1));
    }
    lane.map_vendor_turn("fake-turn-1", turn(1));
    if accepted {
        lane.map_vendor_turn("fake-turn-2", turn(2));
    }
    (session, slot, lane, record, effective, orders)
}

/// After turn 1 of `session` ended, turn 2 is submitted and running on
/// its slot, with its record, its effective values and its order receiver.
async fn turn_2_running(
    engine: &Engine,
    session: &SessionId,
) -> (
    std::sync::Arc<super::Slot>,
    super::TurnRecord,
    crate::intake::Effective,
    tokio::sync::watch::Receiver<Option<via_adapters::StopOrder>>,
) {
    let session = session.clone();
    assert!(engine.result(&format!("{session}/1")).await.is_ok());
    resume(engine, &session, None).await;
    // Turn 2 is running.
    let next = events_page(engine, &session).await["events"]
        .as_array()
        .unwrap()
        .len() as u64
        + 1;
    let submitted = Event {
        seq: next,
        session_id: &session,
        turn: Some(2),
        late: false,
        at: &rfc3339(std::time::SystemTime::now()),
        body: EventBody::TurnSubmitted { attempt: 1 },
    }
    .to_value()
    .unwrap();
    engine
        .store
        .commit_submission(SubmissionRecord {
            session_id: session.clone(),
            turn: turn(2),
            event: submitted,
        })
        .await
        .unwrap();
    let slot = engine.slot(&session).unwrap();
    let wall = tokio::time::Instant::now() + Duration::from_secs(3600);
    let (_route, orders) =
        slot.start_running(turn(2), wall, super::progress::Progress::starting(2));
    let record = super::TurnRecord {
        session: session.clone(),
        turn: turn(2),
        head: super::journal::Head::new(None),
        accepted: None,
        first_failure: None,
        uncertain: None,
        steps: super::progress::StepTracker::default(),
        vendor: super::lane::VendorRecord::default(),
    };
    let effective: crate::intake::Effective = serde_json::from_value(json!({
        "model":"fake","effort":null,"bound":null,
        "deadlines":{"wall_ms":30_000,"idle_ms":600_000},"max_steps":null
    }))
    .unwrap();
    (slot, record, effective, orders)
}

/// Sol r2 #5, r1 F6 (C2 §2, §4.1): before the running turn's acceptance an
/// unfamiliar explicit vendor turn is the session's (`turn: null`), not
/// the running turn's; the acceptance, the turn's by its correlation, maps
/// the ID it names, which is current from then on. An item naming none is
/// the running turn's throughout.
#[test]
fn an_unfamiliar_vendor_turn_becomes_current_only_through_the_acceptance() {
    let Some(root) = child("an_unfamiliar_vendor_turn_becomes_current_only_through_the_acceptance")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2_with(&engine, &root, false).await;
        let item = |vendor_turn: Option<&str>, observation| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: vendor_turn
                .map(|id| via_adapters::VendorTurnId::try_from(id.to_owned()).unwrap()),
            observation,
        };
        let accepted = via_adapters::Observation::Accepted(via_adapters::observation::Acceptance {
            correlation: via_adapters::AcceptanceToken::FIRST,
            vendor_turn_id: Some(
                via_adapters::VendorTurnId::try_from("fake-turn-2".to_owned()).unwrap(),
            ),
            instance: None,
        });
        let queued = vec![
            item(Some("fake-turn-2"), denied("before")),
            item(None, denied("unnamed")),
            item(Some("fake-turn-2"), accepted),
            item(Some("fake-turn-2"), denied("after")),
        ];
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert!(record.first_failure.is_none());
        assert!(record.accepted.is_some(), "the acceptance is the turn's");
        assert_eq!(
            denials(&engine, &session).await,
            [
                (json!("before"), Value::Null, json!(false)),
                (json!("unnamed"), json!(2), json!(false)),
                (json!("after"), json!(2), json!(false)),
            ]
        );
    });
}

/// Sol r3 N6 (C2 §4.1): an acceptance naming a vendor turn the lane maps
/// to an earlier turn establishes nothing: no `turn.started` commits for
/// the running turn, the lane fails, and the turn is stopped `protocol`.
#[test]
fn an_acceptance_naming_another_turns_vendor_turn_fails_protocol() {
    let Some(root) = child("an_acceptance_naming_another_turns_vendor_turn_fails_protocol") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2_with(&engine, &root, false).await;
        let probe = orders.clone();
        let accepted = via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(
                via_adapters::VendorTurnId::try_from("fake-turn-1".to_owned()).unwrap(),
            ),
            observation: via_adapters::Observation::Accepted(
                via_adapters::observation::Acceptance {
                    correlation: via_adapters::AcceptanceToken::FIRST,
                    vendor_turn_id: Some(
                        via_adapters::VendorTurnId::try_from("fake-turn-1".to_owned()).unwrap(),
                    ),
                    instance: None,
                },
            ),
        };
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                vec![accepted],
            )
            .await;
        assert!(record.accepted.is_none(), "no ownership was established");
        assert!(
            !event_types(&engine, &session)
                .await
                .contains(&"turn.started".to_owned()),
            "no turn.started"
        );
        assert!(lane.failed(), "the collision fails the lane");
        let cause = probe.borrow().as_ref().map(|order| order.cause);
        assert_eq!(cause, Some(via_adapters::StopCause::Protocol));
    });
}

/// (14) AD4, C1 §6.1: a denial naming an earlier, ended turn's vendor turn
/// arrives while turn 2 runs. It is committed `action.denied` with that
/// turn's number and `late: true`, under the running turn, and stays out
/// of turn 2's `denied_actions`; turn 2's own denial is kept there. Sol r1
/// F6 (C2 §2): one naming a genuinely unseen vendor turn is session-level,
/// `turn: null`, and one naming a vendor turn evicted past the 64-mapping
/// bound is dropped; neither reaches turn 2's list. The end-to-end case is
/// `conformance_core`'s.
#[test]
fn a_late_denial_is_committed_late_and_kept_out_of_the_running_turn() {
    let Some(root) = child("a_late_denial_is_committed_late_and_kept_out_of_the_running_turn")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let denial = |vendor_turn: &str, target: &str| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(
                via_adapters::VendorTurnId::try_from(vendor_turn.to_owned()).unwrap(),
            ),
            observation: via_adapters::Observation::ActionDenied(via_adapters::Denial {
                kind: via_adapters::DenialKind::Command,
                target: target.to_owned(),
                reason: "policy".to_owned(),
            }),
        };
        let queued = vec![
            denial("fake-turn-1", "late"),
            denial("fake-turn-2", "own"),
            denial("stranger", "session"),
            denial("gone", "expired"),
        ];
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert!(record.first_failure.is_none());
        let page = events_page(&engine, &session).await;
        let denied: Vec<&Value> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "action.denied")
            .collect();
        assert_eq!(denied.len(), 3, "{page}");
        assert_eq!(
            (&denied[0]["turn"], &denied[0]["late"], &denied[0]["target"]),
            (&json!(1), &json!(true), &json!("late")),
            "{page}"
        );
        assert_eq!(
            (&denied[1]["turn"], &denied[1]["late"], &denied[1]["target"]),
            (&json!(2), &json!(false), &json!("own")),
            "{page}"
        );
        assert_eq!(
            (&denied[2]["turn"], &denied[2]["late"], &denied[2]["target"]),
            (&Value::Null, &json!(false), &json!("session")),
            "{page}"
        );
        let (kept, total) = record.vendor.denied.into_parts();
        let kept = serde_json::to_value(&kept).unwrap();
        assert_eq!(total, 1, "only turn 2's own denial: {kept}");
        assert_eq!(kept[0]["target"], "own", "{kept}");
    });
}

/// A late vendor terminal (C2 §4 `turn.late_terminal`) of `status`, whose
/// vendor stop reason is `reason`.
fn late_terminal(
    status: via_adapters::VendorTerminalStatus,
    reason: &str,
) -> via_adapters::VendorTerminal {
    via_adapters::VendorTerminal {
        at: tokio::time::Instant::now(),
        status,
        stop_reason: if status == via_adapters::VendorTerminalStatus::Interrupted {
            via_adapters::StopReason::Interrupted
        } else {
            via_adapters::StopReason::EndTurn
        },
        vendor_stop_reason: reason.to_owned(),
        vendor_code: None,
        class_hint: None,
        detail: None,
        structured_output: None,
        structured_output_unparsed: None,
        steps: None,
        usage: None,
        cost: None,
        vendor: None,
    }
}

/// Ends `session`'s running turn `n` `unknown` with no retained terminal,
/// as a stop or a lost transport leaves it: accepted as `fake-turn-<n>`,
/// its envelope's `cancel` being `cancel` and its `cancel_cause` `cause`,
/// with `extra`'s members over the stored envelope's. The slot's head is
/// read again first, as other writers of the test committed directly.
async fn end_unknown(
    engine: &Engine,
    (session, n): (&SessionId, u32),
    (cancel, cause): (Value, Option<via_store::CancelCause>),
    extra: Value,
) {
    let slot = engine.slot(session).unwrap();
    slot.head.lock(&engine.store, session).await.unwrap().lost();
    let head = slot.head.lock(&engine.store, session).await.unwrap();
    let at = rfc3339(std::time::SystemTime::now());
    let event = |seq, body| {
        Event {
            seq,
            session_id: session,
            turn: Some(n),
            late: false,
            at: &at,
            body,
        }
        .to_value()
        .unwrap()
    };
    let seq = head.next();
    engine
        .store
        .commit_acceptance(via_store::AcceptanceRecord {
            session_id: session.clone(),
            turn: turn(n),
            correlation: format!("v:fake-turn-{n}"),
            event: event(
                seq,
                EventBody::TurnStarted {
                    effective: json!({}),
                },
            ),
            adapter_version: None,
            instance: None,
        })
        .await
        .unwrap();
    let mut envelope = json!({
        "api_version":1,"session_id":session,"turn":n,
        "address":format!("{session}/{n}"),"revision":0,"state":"unknown",
        "failure":null,"stop_reason":"error","vendor_stop_reason":null,"cancel":cancel,
        "final_text":"","final_text_file":null,
        "structured_output":null,"structured_output_file":null,"steps":null,
        "usage":{"input_tokens":null,"cached_input_tokens":null,"output_tokens":null,
                 "reasoning_output_tokens":null,"total_tokens":null,"scope":"turn",
                 "provenance":"unavailable"},
        "cost":{"usd":null,"scope":"turn","provenance":"unavailable"},
        "events":{"first_seq":1,"last_seq":seq + 1,"count":seq + 1},
        "warnings":[],"vendor":{"turn_id":format!("fake-turn-{n}")}
    });
    for (member, value) in extra.as_object().unwrap() {
        envelope[member] = value.clone();
    }
    // A tree session's terminal carries its notice (ownership §5.1).
    let in_tree = engine
        .store
        .session_snapshot(session)
        .await
        .unwrap()
        .unwrap()
        .route
        .in_tree;
    let notice = in_tree.then(
        || json!({"child":session,"turn":format!("{session}/{n}"),"state":"unknown","revision":0}),
    );
    engine
        .store
        .commit_terminal_with(
            TerminalRecord {
                session_id: session.clone(),
                turn: turn(n),
                envelope,
                event: event(
                    seq + 1,
                    EventBody::TurnEnded {
                        state: "unknown",
                        failure: None,
                        stop_reason: "error",
                        cancel: None,
                    },
                ),
                steps: Vec::new(),
                link_released: false,
                notice,
            },
            via_store::TerminalExtras {
                cancel_cause: cause,
            },
        )
        .await
        .unwrap();
    head.committed(2);
}

/// A new session whose turn 1 ended `unknown` ([`end_unknown`]).
async fn unknown_session(
    engine: &Engine,
    stop: (Value, Option<via_store::CancelCause>),
    extra: Value,
) -> SessionId {
    let session = new_session(engine).await;
    end_turn_one(engine, &session, None).await;
    end_unknown(engine, (&session, 1), stop, extra).await;
    session
}

/// The stored envelope of `session`'s turn `n`.
async fn stored_envelope(engine: &Engine, session: &SessionId, n: u32) -> Value {
    let envelope = engine.result(&format!("{session}/{n}")).await.unwrap();
    serde_json::from_str(envelope.get()).unwrap()
}

/// The session's `turn.revised` events.
async fn revised_events(engine: &Engine, session: &SessionId) -> Vec<Value> {
    events_page(engine, session).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "turn.revised")
        .cloned()
        .collect()
}

/// A stored `cancel` object with `outcome`.
fn stored_cancel(outcome: &str) -> Value {
    json!({"outcome":outcome,"cleanup":"uncertain",
           "requested_at":"2026-01-01T00:00:00.000Z","settled_at":"2026-01-01T00:00:01.000Z"})
}

/// via-jm4.35, fix round 1 #2 (C1 §7.6, C2 §4 `turn.late_terminal`): the
/// running turn's own late terminal, met in its final drain, is kept only
/// when it names the vendor turn its acceptance mapped; one naming none is
/// never the running turn's to revise by. The kept one revises the turn
/// once its `unknown` terminal committed. One of an earlier turn that did
/// not end `unknown` (turn 1 here ended `failed`) commits nothing.
#[test]
fn the_running_turns_late_terminal_revises_it_after_its_terminal() {
    let Some(root) = child("the_running_turns_late_terminal_revises_it_after_its_terminal") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let before = event_types(&engine, &session).await;
        let completed = via_adapters::VendorTerminalStatus::Completed;
        let item = |vendor_turn: Option<&str>, reason: &str| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: vendor_turn
                .map(|id| via_adapters::VendorTurnId::try_from(id.to_owned()).unwrap()),
            observation: via_adapters::Observation::LateTerminal(late_terminal(completed, reason)),
        };
        let queued = vec![
            item(None, "anonymous"),
            item(Some("fake-turn-1"), "earlier"),
            item(Some("fake-turn-2"), "own"),
            item(Some("fake-turn-2"), "second"),
        ];
        let kept = engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert_eq!(
            kept.as_ref()
                .map(|terminal| terminal.vendor_stop_reason.as_str()),
            Some("own"),
            "the first of the running turn's own that names its vendor turn"
        );
        assert_eq!(event_types(&engine, &session).await, before);
        assert!(record.first_failure.is_none());
        end_unknown(&engine, (&session, 2), (Value::Null, None), json!({})).await;
        engine.revise_kept(&session, turn(2), kept).await;
        let revised = revised_events(&engine, &session).await;
        assert_eq!(revised.len(), 1, "{revised:?}");
        assert_eq!(
            (&revised[0]["turn"], &revised[0]["state"]),
            (&json!(2), &json!("completed"))
        );
        let envelope = stored_envelope(&engine, &session, 2).await;
        assert_eq!(
            (&envelope["revision"], &envelope["vendor_stop_reason"]),
            (&json!(1), &json!("own"))
        );
        assert!(!engine.store_failed());
    });
}

/// Fix round 1 #4, #5 (C1 §7.6 late row): a late `interrupted` terminal
/// makes the turn `cancelled` only when a caller `cancel` or `close`
/// stopped it (its recorded cause); a stored cancel without one, as a Core
/// deadline leaves, is a vendor terminal's failure. The stored outcome:
/// `requested` or `unknown` becomes `acknowledged` for an interrupted
/// terminal, `unknown` becomes `requested` for any other, and
/// `acknowledged` and `forced` stand. The cause is kept.
#[test]
fn a_late_terminal_settles_the_stored_cancel_by_its_origin() {
    let Some(root) = child("a_late_terminal_settles_the_stored_cancel_by_its_origin") else {
        return;
    };
    run(async {
        use via_adapters::VendorTerminalStatus::{Completed, Interrupted};
        use via_store::CancelCause::{Cancel, Close};
        let engine = open(&root);
        let rows = [
            (
                Some(Cancel),
                "requested",
                Interrupted,
                "cancelled",
                "acknowledged",
            ),
            (
                Some(Close),
                "unknown",
                Interrupted,
                "cancelled",
                "acknowledged",
            ),
            (Some(Cancel), "forced", Interrupted, "cancelled", "forced"),
            (Some(Cancel), "unknown", Completed, "completed", "requested"),
            (
                Some(Cancel),
                "requested",
                Completed,
                "completed",
                "requested",
            ),
            (
                Some(Cancel),
                "acknowledged",
                Completed,
                "completed",
                "acknowledged",
            ),
            (None, "requested", Interrupted, "failed", "acknowledged"),
        ];
        for (cause, stored, status, state, outcome) in rows {
            let session = unknown_session(&engine, (stored_cancel(stored), cause), json!({})).await;
            engine
                .revise(&session, turn(1), &late_terminal(status, "late"))
                .await;
            let envelope = stored_envelope(&engine, &session, 1).await;
            assert_eq!(
                (&envelope["state"], &envelope["cancel"]["outcome"]),
                (&json!(state), &json!(outcome)),
                "{cause:?} {stored} {status:?}: {envelope}"
            );
            assert_eq!(envelope["revision"], 1, "{envelope}");
            if state == "failed" {
                assert_eq!(envelope["failure"]["class"], "vendor_error", "{envelope}");
            }
            let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
            let kept: Option<String> = db
                .query_row(
                    "SELECT cancel_cause FROM turns WHERE session_id=?1 AND number=1",
                    [session.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(
                kept.as_deref(),
                cause.map(|cause| if cause == Cancel { "cancel" } else { "close" })
            );
        }
        assert!(!engine.store_failed());
    });
}

/// Fix round 1 #6 (C1 Q2, design §7.3): a revision's frozen inputs decode
/// strictly. A stored effective value that does not decode (a numeric
/// model) is a corrupt row: the revision is declined and reported
/// `corrupt_row`, never validated against absent inputs.
#[test]
fn a_corrupt_frozen_row_declines_the_revision() {
    let Some(root) = child("a_corrupt_frozen_row_declines_the_revision") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let changed = db
            .execute(
                "UPDATE turns SET effective=json_set(effective,'$.model',42) WHERE session_id=?1 AND number=1",
                [session.as_str()],
            )
            .unwrap();
        assert_eq!(changed, 1);
        let completed = via_adapters::VendorTerminalStatus::Completed;
        engine
            .revise(&session, turn(1), &late_terminal(completed, "late"))
            .await;
        assert!(revised_events(&engine, &session).await.is_empty());
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(
            (&envelope["state"], &envelope["revision"]),
            (&json!("unknown"), &json!(0))
        );
        let failure = engine.store_failure_status().unwrap();
        assert_eq!(
            (&failure["kind"], &failure["scope"]),
            (&json!("corrupt_row"), &json!("turn")),
            "{failure}"
        );
        assert!(!engine.store_failed());
    });
}

/// Fix round 1 #10 (C1 §5 as amended): a late usage aggregate supersedes
/// the stored usage and its warnings: an interval the ledger could not
/// verify is no longer warned.
#[test]
fn a_late_usage_aggregate_supersedes_the_interval_warning() {
    let Some(root) = child("a_late_usage_aggregate_supersedes_the_interval_warning") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let interval = json!({"input_tokens":null,"cached_input_tokens":null,
            "output_tokens":null,"reasoning_output_tokens":null,"total_tokens":9,
            "scope":"vendor_interval","provenance":"reported"});
        let warning = json!({"code":"usage_interval_unverified",
            "message":"the reported usage covers an interval VIA could not verify"});
        let extra = json!({"usage":interval,"warnings":[warning]});
        let session = unknown_session(&engine, (Value::Null, None), extra).await;
        let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
        late.usage = Some(via_adapters::UsageSample {
            key: None,
            input: Some(3),
            cached_input: None,
            output: Some(4),
            reasoning_output: None,
            total: Some(7),
            interval_unverified: false,
        });
        engine.revise(&session, turn(1), &late).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        assert_eq!(
            (
                &envelope["usage"]["total_tokens"],
                &envelope["usage"]["scope"]
            ),
            (&json!(7), &json!("turn")),
            "{envelope}"
        );
        assert_eq!(envelope["warnings"], json!([]), "{envelope}");
    });
}

/// C2 gap A8 (C2 §5 usage): a late usage aggregate whose interval the
/// vendor did not verify revises the stored usage as `vendor_interval`
/// and keeps `usage_interval_unverified`.
#[test]
fn a_late_unverified_aggregate_keeps_the_interval_warning() {
    let Some(root) = child("a_late_unverified_aggregate_keeps_the_interval_warning") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
        late.usage = Some(via_adapters::UsageSample {
            total: Some(7),
            interval_unverified: true,
            ..via_adapters::UsageSample::default()
        });
        engine.revise(&session, turn(1), &late).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        assert_eq!(
            (
                &envelope["usage"]["total_tokens"],
                &envelope["usage"]["scope"]
            ),
            (&json!(7), &json!("vendor_interval")),
            "{envelope}"
        );
        let codes: Vec<&Value> = envelope["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|warning| &warning["code"])
            .collect();
        assert_eq!(codes, [&json!("usage_interval_unverified")], "{envelope}");
    });
}

/// Picrit round 4: a late all-null aggregate is unavailable usage, which
/// covers no interval: marked unverified, it revises the stored usage to
/// scope `turn`, provenance `unavailable`, with no
/// `usage_interval_unverified`.
#[test]
fn a_late_unavailable_aggregate_raises_no_interval_warning() {
    let Some(root) = child("a_late_unavailable_aggregate_raises_no_interval_warning") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
        late.usage = Some(via_adapters::UsageSample {
            interval_unverified: true,
            ..via_adapters::UsageSample::default()
        });
        engine.revise(&session, turn(1), &late).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        assert_eq!(
            (
                &envelope["usage"]["scope"],
                &envelope["usage"]["provenance"]
            ),
            (&json!("turn"), &json!("unavailable")),
            "{envelope}"
        );
        assert!(
            !envelope["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "usage_interval_unverified"),
            "{envelope}"
        );
    });
}

/// C2 gap A6 (C1 §5 `cost.provenance`): a late terminal's estimated cost
/// revises the stored envelope's cost as `estimated`.
#[test]
fn a_late_estimated_cost_revises_as_estimated() {
    let Some(root) = child("a_late_estimated_cost_revises_as_estimated") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
        late.cost = Some(via_adapters::CostReport {
            usd: 0.25,
            scope: "turn".to_owned(),
            provenance: via_adapters::CostProvenance::Estimated,
        });
        engine.revise(&session, turn(1), &late).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        assert_eq!(
            envelope["cost"],
            json!({"usd":0.25,"scope":"turn","provenance":"estimated"}),
            "{envelope}"
        );
    });
}

/// Sol r1 #15 (C2 §2 `VendorTerminal`, C1 §5): a route's structured
/// output that is no value (`NotJson`, `OverLimit`) is present and
/// invalid. Against a frozen `output_schema`, a completed late terminal
/// carrying one fails `structured_output_invalid` with `data.reason`
/// `invalid` or `validation_limit`, no value stored and no
/// `structured_output_missing` warning; one carrying nothing completes with
/// that warning.
#[test]
fn an_unparsed_structured_output_is_invalid_not_missing() {
    let Some(root) = child("an_unparsed_structured_output_is_invalid_not_missing") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let cases = [
            (Some(via_adapters::UnparsedOutput::NotJson), Some("invalid")),
            (
                Some(via_adapters::UnparsedOutput::OverLimit),
                Some("validation_limit"),
            ),
            (None, None),
        ];
        for (unparsed, reason) in cases {
            let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
            let changed = db
                .execute(
                    "UPDATE turns SET effective=json_set(effective,'$.output_schema',json('{\"type\":\"object\"}')) WHERE session_id=?1 AND number=1",
                    [session.as_str()],
                )
                .unwrap();
            assert_eq!(changed, 1);
            let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
            late.structured_output_unparsed = unparsed;
            engine.revise(&session, turn(1), &late).await;
            let envelope = stored_envelope(&engine, &session, 1).await;
            assert_eq!(envelope["revision"], 1, "{envelope}");
            assert_eq!(envelope["structured_output"], Value::Null, "{envelope}");
            let missing = envelope["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "structured_output_missing");
            if let Some(reason) = reason {
                assert_eq!(envelope["state"], "failed", "{envelope}");
                assert_eq!(
                    envelope["failure"]["class"], "structured_output_invalid",
                    "{envelope}"
                );
                assert_eq!(
                    envelope["failure"]["data"],
                    json!({"reason": reason}),
                    "{envelope}"
                );
                assert!(!missing, "{envelope}");
            } else {
                assert_eq!(envelope["state"], "completed", "{envelope}");
                assert!(missing, "{envelope}");
            }
        }
        assert!(!engine.store_failed());
    });
}

/// Creates turn `n`'s evidence folder, as its launch would have.
fn evidence_folder(root: &Path, session: &SessionId, n: u32) {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(
            root.join("state")
                .join("evidence")
                .join(session.as_str())
                .join(n.to_string()),
        )
        .unwrap();
}

/// A late terminal with a structured output of `bytes` encoded, over the
/// inline limit.
fn spilling_terminal(bytes: usize) -> via_adapters::VendorTerminal {
    let mut late = late_terminal(via_adapters::VendorTerminalStatus::Completed, "late");
    let value = json!({"a":"x".repeat(bytes - 8)});
    late.structured_output =
        Some(serde_json::value::RawValue::from_string(value.to_string()).unwrap());
    late
}

/// The files of turn 1's evidence folder of `session` whose names start
/// with `structured_output`, sorted.
fn spills(root: &Path, session: &SessionId) -> Vec<String> {
    let folder = root
        .join("state")
        .join("evidence")
        .join(session.as_str())
        .join("1");
    let mut names: Vec<String> = fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("structured_output"))
        .collect();
    names.sort();
    names
}

/// Whether `name` is a revision spill's name for `revision`
/// (`structured_output.r<revision>-<8 hex>.json`, C1 §5 as amended).
fn revision_spill(name: &str, revision: u32) -> bool {
    name.strip_prefix(&format!("structured_output.r{revision}-"))
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|nonce| nonce.len() == 8 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

/// Fix round 1 #7, rounds 2 and 3 #2/#1 (C1 §5 as amended): the spill of
/// a revision known not to have committed after its retry is named by no
/// envelope, and is left in place: a later eligible revision spills under
/// a name of its own and commits. Nothing is deleted.
#[test]
fn a_revision_not_made_blocks_no_later_spill() {
    let Some(root) = child("a_revision_not_made_blocks_no_later_spill") else {
        return;
    };
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let command = dir.join("store.commit.revision.json");
    fs::write(
        &command,
        json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io","persist":true})
            .to_string(),
    )
    .unwrap();
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        evidence_folder(&root, &session, 1);
        let late = spilling_terminal(40_000);
        engine.revise(&session, turn(1), &late).await;
        assert!(dir.join("store.commit.revision.2.ack").exists(), "retried");
        assert!(revised_events(&engine, &session).await.is_empty());
        assert!(!engine.store_failed());
        let orphans = spills(&root, &session);
        assert_eq!(orphans.len(), 1, "{orphans:?}");
        assert!(revision_spill(&orphans[0], 1), "{orphans:?}");
        fs::remove_file(&command).unwrap();
        engine.revise(&session, turn(1), &late).await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        let file = &envelope["structured_output_file"];
        assert_eq!(file["bytes"], 40_000, "{envelope}");
        let named = Path::new(file["path"].as_str().unwrap());
        let name = named.file_name().unwrap().to_string_lossy().into_owned();
        assert!(revision_spill(&name, 1) && name != orphans[0], "{name}");
        assert_eq!(fs::metadata(named).unwrap().len(), 40_000);
        let after = spills(&root, &session);
        assert_eq!(after.len(), 2, "{after:?}");
        assert!(after.contains(&orphans[0]), "the orphan stays: {after:?}");
    });
}

/// Fix round 4 #2 (C1 §3.12 as amended): `logs` lists the structured-output
/// file the committed envelope names, a revision's own file included, and
/// no file no envelope names.
#[test]
fn logs_lists_the_revisions_own_file() {
    let Some(root) = child("logs_lists_the_revisions_own_file") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        evidence_folder(&root, &session, 1);
        let folder = root
            .join("state")
            .join("evidence")
            .join(session.as_str())
            .join("1");
        let orphan = "structured_output.r1-0badf00d.json";
        fs::write(folder.join(orphan), b"{\"orphan\":true}").unwrap();
        engine
            .revise(&session, turn(1), &spilling_terminal(40_000))
            .await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        let named = Path::new(envelope["structured_output_file"]["path"].as_str().unwrap());
        let name = named.file_name().unwrap().to_string_lossy().into_owned();
        assert!(revision_spill(&name, 1) && name != orphan, "{name}");
        let params = serde_json::from_value(json!({"turn": format!("{session}/1")})).unwrap();
        let logs = engine.logs(params).await.unwrap();
        assert_eq!(
            logs["folder"].as_str().map(Path::new),
            Some(folder.as_path()),
            "{logs}"
        );
        assert_eq!(
            logs["files"],
            json!([{"name": name, "bytes": 40_000}]),
            "{logs}"
        );
    });
}

/// Sol r5 #1 (C1 §3.12 as amended): a fixed-name `structured_output.json`
/// no committed envelope names, beside the revision's own file, is not
/// listed: `logs` states only the file the envelope names.
#[test]
fn logs_lists_no_unnamed_fixed_spill() {
    let Some(root) = child("logs_lists_no_unnamed_fixed_spill") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        evidence_folder(&root, &session, 1);
        let folder = root
            .join("state")
            .join("evidence")
            .join(session.as_str())
            .join("1");
        fs::write(folder.join("structured_output.json"), b"{\"orphan\":true}").unwrap();
        engine
            .revise(&session, turn(1), &spilling_terminal(40_000))
            .await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        let named = Path::new(envelope["structured_output_file"]["path"].as_str().unwrap());
        let name = named.file_name().unwrap().to_string_lossy().into_owned();
        assert!(revision_spill(&name, 1), "{name}");
        let params = serde_json::from_value(json!({"turn": format!("{session}/1")})).unwrap();
        let logs = engine.logs(params).await.unwrap();
        assert_eq!(
            logs["files"],
            json!([{"name": name, "bytes": 40_000}]),
            "{logs}"
        );
    });
}

/// Fix round 2 #2, round 3 #1 (C1 §5 as amended): files that no committed
/// envelope names, as a crash between a revision's spill and its commit
/// leaves, are not results and are never deleted: after a restart, the
/// next eligible revision commits its own file beside them.
#[test]
fn an_orphan_spill_blocks_no_revision_after_a_restart() {
    let Some(root) = child("an_orphan_spill_blocks_no_revision_after_a_restart") else {
        return;
    };
    let session = run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        evidence_folder(&root, &session, 1);
        shutdown(&engine).await;
        session
    });
    let folder = root
        .join("state")
        .join("evidence")
        .join(session.as_str())
        .join("1");
    let orphans = [
        "structured_output.json",
        "structured_output.r1-0badf00d.json",
    ];
    for orphan in orphans {
        fs::write(folder.join(orphan), b"{\"orphan\":true}").unwrap();
    }
    run(async {
        let engine = open(&root);
        engine
            .revise(&session, turn(1), &spilling_terminal(40_000))
            .await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        let file = &envelope["structured_output_file"];
        assert_eq!(file["bytes"], 40_000, "{envelope}");
        let named = Path::new(file["path"].as_str().unwrap());
        let name = named.file_name().unwrap().to_string_lossy().into_owned();
        assert!(revision_spill(&name, 1), "{name}");
        assert!(!orphans.contains(&name.as_str()), "{name}");
        assert_eq!(fs::metadata(named).unwrap().len(), 40_000);
        for orphan in orphans {
            assert_eq!(fs::read(folder.join(orphan)).unwrap(), b"{\"orphan\":true}");
        }
        assert!(!engine.store_failed());
    });
}

/// Fix round 1 #11 (runtime §7): a revision whose spill failed once and
/// was retried commits, and its first failure is reported, scoped to the
/// turn, as a retried terminal's is.
#[test]
fn a_retried_revision_spill_reports_its_first_failure() {
    let Some(root) = child("a_retried_revision_spill_reports_its_first_failure") else {
        return;
    };
    let _dir = fail_first(&root, "structured_output.write.fail");
    run(async {
        let engine = open(&root);
        let session = unknown_session(&engine, (Value::Null, None), json!({})).await;
        evidence_folder(&root, &session, 1);
        engine
            .revise(&session, turn(1), &spilling_terminal(40_000))
            .await;
        let envelope = stored_envelope(&engine, &session, 1).await;
        assert_eq!(envelope["revision"], 1, "{envelope}");
        let failure = engine.store_failure_status().unwrap();
        assert_eq!(
            (&failure["kind"], &failure["scope"], &failure["count"]),
            (&json!("commit_failed"), &json!("turn"), &json!(1)),
            "{failure}"
        );
        assert!(!engine.store_failed());
    });
}

/// Sol r1 F12 (C2 §2, H3): a session's lane opens its driver from the
/// session's stored route identity: its harness, its receipt's route and
/// its recorded adapter version, never a constant.
#[test]
fn a_lane_opens_from_the_sessions_stored_route_identity() {
    let Some(root) = child("a_lane_opens_from_the_sessions_stored_route_identity") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        let lane = super::lock(&engine.lanes).get(&session).cloned().unwrap();
        let reference = &lane.reference;
        assert_eq!(
            (
                reference.harness.as_str(),
                reference.route.as_str(),
                reference.adapter_version.as_str()
            ),
            ("fake", "fake", env!("CARGO_PKG_VERSION"))
        );
    });
}

/// Critical r1 #2 (C2 §2 `SessionSpec`, §6.2, AD13): the driver opens
/// with the session's frozen `inherit`: a session's first lane,
/// and the lane a later daemon reopens for a session spawned before the
/// restart, though that daemon's own plan would differ. (A dispatched
/// turn here ends `unknown`, since no anchor exists, which would cancel
/// its successors, so the reopened session's turn 1 ends `failed`.)
/// The driver's `spec()` is a test seam of the failpoint builds (critical
/// r2 #11). Critical r2 #5 (C2 §2, §6.2): the spec carries the frozen
/// request with the effective states; a session whose Store row froze a
/// request other than today's default (hooks `on`) reopens with it, its
/// `unknown` effective state keeping the requested direction.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_lane_opens_with_the_sessions_frozen_inherit() {
    let Some(root) = child("a_lane_opens_with_the_sessions_frozen_inherit") else {
        return;
    };
    let scenario = |profile: Value| {
        let path = env::var_os("VIA_FAKE_SCENARIO").unwrap();
        fs::write(path, json!({"profile": profile, "scripts": []}).to_string()).unwrap();
    };
    // Spawned under a profile whose switches leave hooks and plugins
    // `unknown` and agents `off`.
    scenario(json!({"categories": {
        "hooks": {"off": "unverified"},
        "plugins": {"on": "none"},
        "agents": {"on": "none", "observed": "off"},
    }}));
    let effective = json!({"hooks":"unknown","mcp_servers":"off","plugins":"unknown",
                           "skills":"on","agents":"off","instruction_files":"on"});
    let requested = json!({"hooks":"off","mcp_servers":"off","plugins":"on",
                           "skills":"on","agents":"on","instruction_files":"on"});
    let frozen = json!({"requested": requested, "effective": effective});
    let spec_inherit = |engine: &Engine, session: &SessionId| {
        let lane = super::lock(&engine.lanes).get(session).cloned();
        serde_json::to_value(lane.expect("the session's lane").driver.spec().inherit).unwrap()
    };
    let reopened = run(async {
        let engine = open(&root);
        let opened = new_session(&engine).await;
        dispatch(&engine, &opened).await;
        assert_eq!(spec_inherit(&engine, &opened), frozen);
        let reopened = new_session(&engine).await;
        end_turn_one(&engine, &reopened, Some("failed")).await;
        shutdown(&engine).await;
        reopened
    });
    let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE sessions SET params=json_set(params,'$.inherit.requested.hooks','on') \
             WHERE id=?1",
            [reopened.as_str()],
        )
        .unwrap(),
        1
    );
    drop(db);
    let mut frozen = frozen;
    frozen["requested"]["hooks"] = json!("on");
    // The next daemon's plan would request the OD2 default with every
    // switch verified: its lane still takes the frozen states.
    let both = json!({"on": "verified", "off": "verified"});
    scenario(
        json!({"categories": {"hooks": both, "mcp_servers": both, "plugins": both,
        "skills": both, "agents": both, "instruction_files": both}}),
    );
    run(async {
        let engine = open(&root);
        engine.recover().await.unwrap();
        resume(&engine, &reopened, None).await;
        dispatch(&engine, &reopened).await;
        assert_eq!(spec_inherit(&engine, &reopened), frozen);
        shutdown(&engine).await;
    });
}

/// Sol r1 F12 (C2 §2 Recover, AD9): restart recovery asks the adapter set
/// once per session with unfinished turns, from the session's stored
/// route identity and with Host's reconciled facts for it; the fake never
/// resumes, so without Host evidence its answer is `unknown`, and the turn
/// is recovered `unknown` as before.
#[test]
fn recovery_asks_the_adapter_per_session_with_the_reconciled_facts() {
    let Some(root) = child("recovery_asks_the_adapter_per_session_with_the_reconciled_facts")
    else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            // Turn 1 is submitted, then the daemon is gone.
            let submitted = Event {
                seq: 2,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &rfc3339(std::time::SystemTime::now()),
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let recoveries = super::lock(&engine.faults.recoveries).clone();
        assert_eq!(recoveries, [(session.clone(), 0, "unknown")]);
        let envelope = engine.result(&format!("{session}/1")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
    });
}

/// Sol r1 #12 (C1 §5): a recovered turn's envelope reads the recovering
/// turn's own frozen values: the resolved model, effort, bound and its
/// inheritance, and the vendor options, not the session's spawn request.
#[test]
fn a_recovered_envelope_reads_the_turns_own_frozen_values() {
    let Some(root) = child("a_recovered_envelope_reads_the_turns_own_frozen_values") else {
        return;
    };
    let unsupported = json!({"support":"unsupported","reason":"no"});
    let profile = json!({
        "models": [{"model":"fake-pro","aliases":["pro"]}],
        "efforts": ["high"],
        "capabilities": {
            "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                      "steer":unsupported,"cancel":{"support":"native"},
                      "close":{"support":"native"}},
            "params": {"instructions":unsupported,"output_schema":unsupported,
                       "effort":{"support":"native"},"max_steps":unsupported},
            "bounds": ["full"], "network_control": false, "recover": unsupported,
            "usage": {"tokens":"turn","cost":"unavailable"}
        },
    });
    fs::write(
        root.join("scenario.json"),
        json!({"profile":profile,"scripts":[]}).to_string(),
    )
    .unwrap();
    let bound = json!({"mode":"full","extra_write_dirs":[],"network":true});
    run(async {
        let session = {
            let earlier = open(&root);
            let raw = json!({"harness":"fake","model":"pro","prompt":"p","handle":HANDLE,
                             "effort":"high","bound":bound,"vendor":{"fake":{}}});
            let receipted = earlier
                .spawn(
                    serde_json::from_value(raw.clone()).unwrap(),
                    &raw.to_string(),
                )
                .await
                .unwrap();
            let session = receipted.enqueued.unwrap().0;
            let submitted = Event {
                seq: 2,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &rfc3339(std::time::SystemTime::now()),
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = engine.result(&format!("{session}/1")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        assert_eq!(
            envelope["model"],
            json!({"requested":"pro","resolved":"fake-pro"}),
            "{envelope}"
        );
        assert_eq!(
            envelope["effort"],
            json!({"requested":"high","resolved":"high"}),
            "{envelope}"
        );
        assert_eq!(
            envelope["bound"],
            json!({"requested":bound,"effective":bound,"inherited":false}),
            "{envelope}"
        );
        assert_eq!(envelope["vendor_options"], json!({"fake":{}}), "{envelope}");
    });
}

/// Critical r1 #10 (design §7.3): a running turn's frozen values that do
/// not decode are corrupt evidence, never absence. Recovery treats them as
/// it treats Store's other corrupt evidence of an unfinished turn (an
/// unknown `version_status`): startup fails `store_error`, and nothing is
/// committed in their place, so the turn stays `running` with no
/// fallback envelope. Each case: malformed JSON, valid JSON of the wrong
/// shape, and the session's frozen parameters of the wrong shape. Critical
/// r2 #10: the startup error names the turn and the decode's cause.
#[test]
fn recovery_refuses_malformed_frozen_turn_values() {
    let Some(root) = child("recovery_refuses_malformed_frozen_turn_values") else {
        return;
    };
    // Each corruption, and the cause its startup error names (critical r2
    // #10): with the session and turn, never a bare `store_error`.
    let cases = [
        (
            "UPDATE turns SET effective='{\"model\":' WHERE session_id=?1",
            "frozen effective values do not decode: EOF while parsing",
        ),
        (
            "UPDATE turns SET effective='{\"model\":7}' WHERE session_id=?1",
            "frozen effective values do not decode: invalid type: integer `7`",
        ),
        (
            "UPDATE sessions SET params=json_set(params,'$.allow_untested','yes') WHERE id=?1",
            "frozen session parameters do not decode: invalid type: string \"yes\"",
        ),
    ];
    for (index, (corruption, cause)) in cases.into_iter().enumerate() {
        let case = root.join(format!("case-{index}"));
        for part in ["state", "runtime", "runtime/anchors"] {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(case.join(part))
                .unwrap();
        }
        let session = run(async {
            let earlier = open(&case);
            let session = new_session(&earlier).await;
            end_turn_one(&earlier, &session, None).await;
            session
        });
        let db = rusqlite::Connection::open(case.join("state").join("store.sqlite3")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            db.execute(corruption, [session.as_str()]).unwrap(),
            1,
            "{corruption}"
        );
        let recovered = run(async { open(&case).recover().await });
        let error = recovered.expect_err(corruption);
        let named = format!("store_error: turn {session}/1: {cause}");
        assert!(error.starts_with(&named), "{corruption}: {error}");
        let (state, envelope): (String, Option<String>) = db
            .query_row(
                "SELECT state, envelope FROM turns WHERE session_id=?1 AND number=1",
                [session.as_str()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (state.as_str(), envelope),
            ("running", None),
            "{corruption}"
        );
    }
}

/// Sol r1 F2, F13, Sol r2 F13 (C2 §2 health, `TurnAbandoned`): a turn
/// whose run is dropped while pending abandons its `run_turn`, which fails
/// the driver's health. Under the lane actor only a test drops a turn's
/// run (Sol r3 N1). Once its claim is gone, the lane's actor, with no
/// observation and no dispatch, keeps that first cause and retires the
/// failed driver.
#[test]
fn the_lane_actor_retires_a_driver_whose_turn_was_abandoned() {
    let Some(root) = child("the_lane_actor_retires_a_driver_whose_turn_was_abandoned") else {
        return;
    };
    run(async {
        use via_adapters::{DriverFailure, DriverHealth, Prepared, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let lane = std::sync::Arc::clone(claim.lane());
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        let (_sender, receiver) = tokio::sync::mpsc::channel(4);
        let mut inbox = super::lane::Inbox::of(receiver);
        {
            let mut running = Box::pin(engine.execute_turn(
                (&slot, &claim),
                (&mut record, &effective),
                (orders, &mut inbox),
                (spec, cx),
            ));
            // One poll starts `run_turn`; dropping the run abandons it.
            tokio::select! {
                biased;
                () = &mut running => panic!("the turn ended before it was abandoned"),
                () = std::future::ready(()) => {}
            }
        }
        drop(claim);
        let mut health = lane.driver.health();
        tokio::time::timeout(
            Duration::from_secs(5),
            health.wait_for(|health| matches!(health, DriverHealth::Closed)),
        )
        .await
        .expect("the lane's actor retires the failed driver")
        .unwrap();
        assert_eq!(lane.first_cause(), Some(DriverFailure::TurnAbandoned));
        assert!(lane.claim().is_none(), "a retired lane is never claimed");
    });
}

/// Sol r1 F4 (C2 §2 observations before turns): between turns the lane's
/// actor drains the session channel: non-durable items (progress, a vendor
/// close) are dropped at once, returning their budget, and a durable one
/// is committed as it arrives, session-level, never the next turn's
/// (decision H3 as narrowed).
/// Without the drain, the channel fills and its sender blocks.
#[test]
fn between_turns_the_lane_monitor_drains_the_session_channel() {
    let Some(root) = child("between_turns_the_lane_monitor_drains_the_session_channel") else {
        return;
    };
    run(async {
        use via_adapters::{Observation, ProgressMarks};
        let engine = open(&root);
        let session = new_session(&engine).await;
        let (lane, sender) = adopt_test_lane(&engine, &root, &session).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let send = |observation| send_held(&sender, &budget, None, observation);
        // 32 items through a 4-item channel.
        for _ in 0..30 {
            let marks = ProgressMarks {
                model: true,
                ..ProgressMarks::default()
            };
            send(Observation::Progress(marks)).await;
        }
        send(denied("between")).await;
        send(Observation::VendorClosed("idle".to_owned())).await;
        until(|| budget.available_permits() == 1_000).await;
        assert_eq!(
            denials(&engine, &session).await,
            [(json!("between"), Value::Null, json!(false))],
            "session-level, committed as it arrived"
        );
        drop(lane);
    });
}

/// A lane adopted for `session` on the fake adapter, with the sending end
/// of its 4-item session channel.
async fn adopt_test_lane(
    engine: &Engine,
    root: &Path,
    session: &SessionId,
) -> (
    std::sync::Arc<super::lane::Lane>,
    tokio::sync::mpsc::Sender<via_adapters::Admitted>,
) {
    let (driver, reference, route) = open_test_driver(engine, root, session).await;
    let (sender, receiver) = tokio::sync::mpsc::channel(4);
    engine
        .adopt_lane(
            session,
            (driver, receiver, via_adapters::ObservationBudget::new()),
            (reference, &route),
        )
        .unwrap();
    let lane = super::lock(&engine.lanes).get(session).cloned().unwrap();
    (lane, sender)
}

/// A resident lane for a lane a test opens itself (runtime §8).
fn resident(engine: &Engine) -> tokio::sync::OwnedSemaphorePermit {
    std::sync::Arc::clone(&engine.resident)
        .try_acquire_owned()
        .unwrap()
}

/// A fake driver opened for `session` from its stored route, with that
/// route and its reference.
async fn open_test_driver(
    engine: &Engine,
    root: &Path,
    session: &SessionId,
) -> (
    via_adapters::SessionDriver,
    via_adapters::SessionRef,
    via_store::SessionRoute,
) {
    use via_adapters::{
        Inherit, InheritPlan, SessionCx, SessionSpec, VendorOptions, observation_channel,
    };
    let route = engine
        .store
        .session_snapshot(session)
        .await
        .unwrap()
        .unwrap()
        .route;
    let reference = super::lane::session_ref(&route);
    let (sink, _unused) = observation_channel();
    let driver = engine.adapter.open_session(
        &reference,
        SessionSpec {
            session_id: session.clone(),
            model: "fake".to_owned(),
            instructions: None,
            initial_bound: None,
            cwd: root.to_path_buf(),
            vendor: VendorOptions::new(),
            inherit: InheritPlan {
                requested: Inherit::OD2_DEFAULT,
                effective: Inherit::OD2_DEFAULT,
            },
            confirmed_vendor_session_id: None,
            allow_untested: false,
            vendor_args: via_adapters::VendorArgs::default(),
        },
        SessionCx {
            observations: sink,
            tracker: engine.tracker.clone(),
            cancel: engine.cancel.child_token(),
        },
    );
    (driver, reference, route)
}

/// The session's frozen `inherit`, read from its stored route.
fn frozen_inherit(route: &via_store::SessionRoute) -> via_adapters::InheritPlan {
    crate::intake::Frozen::of(route).inherit.unwrap()
}

/// Sends `observation`, naming `vendor_turn`, into a test lane's channel
/// with 10 permits of `budget`.
async fn send_held(
    sender: &tokio::sync::mpsc::Sender<via_adapters::Admitted>,
    budget: &std::sync::Arc<tokio::sync::Semaphore>,
    vendor_turn: Option<&str>,
    observation: via_adapters::Observation,
) {
    let permit = std::sync::Arc::clone(budget)
        .try_acquire_many_owned(10)
        .unwrap();
    let item = via_adapters::ObservationItem {
        at: tokio::time::Instant::now(),
        vendor_turn: vendor_turn
            .map(|turn| via_adapters::VendorTurnId::try_from(turn.to_owned()).unwrap()),
        observation,
    };
    tokio::time::timeout(
        Duration::from_secs(2),
        sender.send(via_adapters::Admitted { item, permit }),
    )
    .await
    .expect("the lane's actor drains the channel between turns")
    .unwrap();
}

/// A denial named `target`.
fn denied(target: &str) -> via_adapters::Observation {
    via_adapters::Observation::ActionDenied(via_adapters::Denial {
        kind: via_adapters::DenialKind::Network,
        target: target.to_owned(),
        reason: "r".to_owned(),
    })
}

/// The session's `action.denied` events as `(target, turn, late)`.
async fn denials(engine: &Engine, session: &SessionId) -> Vec<(Value, Value, Value)> {
    events_page(engine, session).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "action.denied")
        .map(|event| {
            (
                event["target"].clone(),
                event["turn"].clone(),
                event["late"].clone(),
            )
        })
        .collect()
}

/// Turn 1 of a new session has ended (its launch failed) and its slot is
/// retired; the session has an adopted lane with its earlier vendor turn
/// `vt-1` mapped to turn 1.
async fn idle_session_with_lane(
    engine: &Engine,
    root: &Path,
) -> (
    SessionId,
    std::sync::Arc<super::lane::Lane>,
    tokio::sync::mpsc::Sender<via_adapters::Admitted>,
) {
    let session = new_session(engine).await;
    dispatch(engine, &session).await;
    assert!(engine.slot(&session).is_none(), "retired");
    let (lane, sender) = adopt_test_lane(engine, root, &session).await;
    lane.map_vendor_turn("vt-1", TurnNumber::try_from(1).unwrap());
    (session, lane, sender)
}

/// Waits until the session's `action.denied` events are `expected`.
async fn until_denials(engine: &Engine, session: &SessionId, expected: &[(Value, Value, Value)]) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while denials(engine, session).await != expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the denials are committed");
}

/// Sol r1 #7 (C1 §3.4): a steer that arrives once its turn's submission
/// committed, while the lane opens and before the turn runs, waits for
/// the acceptance; here the launch fails (no anchor), so it ends
/// `no_active_turn` once the turn ended, never before.
#[test]
fn a_steer_in_the_submitting_window_waits_for_the_acceptance() {
    let Some(root) = child("a_steer_in_the_submitting_window_waits_for_the_acceptance") else {
        return;
    };
    let unsupported = json!({"support":"unsupported","reason":"no"});
    let profile = json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":{"support":"native"},"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": [], "network_control": false, "recover": unsupported,
        "usage": {"tokens":"turn","cost":"unavailable"}
    }});
    fs::write(
        root.join("scenario.json"),
        json!({"profile":profile,"scripts":[]}).to_string(),
    )
    .unwrap();
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_after_submit
            .store(true, Ordering::Release);
        let dispatching = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { dispatch(&engine, &session).await })
        };
        tokio::time::timeout(Duration::from_secs(10), engine.faults.granted.notified())
            .await
            .expect("the submission committed and holds");
        assert!(
            event_types(&engine, &session)
                .await
                .contains(&"turn.submitted".to_owned())
        );
        let steering = {
            let engine = std::sync::Arc::clone(&engine);
            let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"x"});
            tokio::spawn(async move { steer(&engine, &raw).await })
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_waiting.notified(),
        )
        .await
        .expect("the steer waits for the acceptance");
        assert!(!steering.is_finished(), "the steer waits");
        engine.faults.release.notify_one();
        let error = steering.await.unwrap().unwrap_err();
        assert_eq!(error.kind, "no_active_turn", "{error:?}");
        dispatching.await.unwrap();
    });
}

/// Sol r2 #5 (C1 §3.4): steer selection is serialized with the submission
/// commit and its publication, so a steer issued once `turn.submitted` is
/// durable, while the dispatcher holds between the commit and the
/// publication, waits for the publication and then for the acceptance;
/// it never answers `no_active_turn` from the gap. The launch then fails
/// (no anchor), so the steer ends `no_active_turn` after its wait.
#[test]
fn a_steer_between_the_submission_commit_and_its_publication_waits() {
    let Some(root) = child("a_steer_between_the_submission_commit_and_its_publication_waits")
    else {
        return;
    };
    let unsupported = json!({"support":"unsupported","reason":"no"});
    let profile = json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":{"support":"native"},"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": [], "network_control": false, "recover": unsupported,
        "usage": {"tokens":"turn","cost":"unavailable"}
    }});
    fs::write(
        root.join("scenario.json"),
        json!({"profile":profile,"scripts":[]}).to_string(),
    )
    .unwrap();
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_publish
            .store(true, Ordering::Release);
        let dispatching = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { dispatch(&engine, &session).await })
        };
        tokio::time::timeout(Duration::from_secs(10), engine.faults.granted.notified())
            .await
            .expect("the submission committed and holds before its publication");
        assert!(
            event_types(&engine, &session)
                .await
                .contains(&"turn.submitted".to_owned())
        );
        let steering = {
            let engine = std::sync::Arc::clone(&engine);
            let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"x"});
            tokio::spawn(async move { steer(&engine, &raw).await })
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_selecting.notified(),
        )
        .await
        .expect("the steer selects its turn");
        engine.faults.release.notify_one();
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_waiting.notified(),
        )
        .await
        .expect("the steer addresses the published turn and waits for its acceptance");
        let error = steering.await.unwrap().unwrap_err();
        assert_eq!(error.kind, "no_active_turn", "{error:?}");
        dispatching.await.unwrap();
    });
}

/// A workspace test build's sibling binary.
fn sibling(name: &str) -> PathBuf {
    let path = env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join(name);
    assert!(
        path.is_file(),
        "missing {}; build the workspace first",
        path.display()
    );
    path
}

/// Sol r1 #18: a steer issued while its turn awaits acceptance enters the
/// acceptance wait, observed through the `steer_waiting` hold rather than
/// by elapsed time, and is delivered into that turn once it is accepted.
/// The real anchor and fake agent run the turn; the agent holds its
/// acceptance behind a gate.
#[test]
fn a_steer_before_acceptance_waits_and_is_delivered() {
    let Some(root) = child("a_steer_before_acceptance_waits_and_is_delivered") else {
        return;
    };
    let unsupported = json!({"support":"unsupported","reason":"no"});
    let turn = "fake-turn-1";
    let scenario = json!({
        "profile": {"capabilities": {
            "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                      "steer":{"support":"native"},"cancel":{"support":"native"},
                      "close":{"support":"native"}},
            "params": {"instructions":unsupported,"output_schema":unsupported,
                       "effort":unsupported,"max_steps":unsupported},
            "bounds": [], "network_control": false, "recover": unsupported,
            "usage": {"tokens":"turn","cost":"unavailable"}
        }},
        "scripts": [{"expected_request":{"type":"start","prompt":"p"},"steps":[
            {"action":"gate","name":"submitting"},
            {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":turn}},
            {"action":"expect_request","expected":{"type":"steer","id":3}},
            {"action":"emit","message":{"type":"steer_delivered","id":3,"vendor_turn_id":turn}},
            {"action":"emit","message":{"type":"terminal","vendor_turn_id":turn,
             "status":"completed","final_text":"done","stop_reason":"end_turn"}},
        ]}],
    });
    fs::write(root.join("scenario.json"), scenario.to_string()).unwrap();
    let sync = root.join("sync");
    run(async {
        let config = AdapterConfig::load(
            BootstrapEnv::from_vars([
                ("VIA_FAKE_AGENT_BINARY", sibling("via-fake-agent")),
                ("VIA_FAKE_SCENARIO", root.join("scenario.json")),
                ("VIA_FAKE_SYNC_DIR", sync.clone()),
            ]),
            None,
        )
        .unwrap();
        let engine = Engine::open_with(
            &root.join("state"),
            &root.join("runtime"),
            config,
            sibling("via"),
            super::DAEMON_QUEUE_LIMIT,
            None,
        )
        .unwrap();
        let session = new_session(&engine).await;
        let dispatching = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { dispatch(&engine, &session).await })
        };
        until(|| sync.join("submitting.entered").exists()).await;
        let steering = {
            let engine = std::sync::Arc::clone(&engine);
            let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also"});
            tokio::spawn(async move { steer(&engine, &raw).await })
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_waiting.notified(),
        )
        .await
        .expect("the steer enters the acceptance wait");
        fs::write(sync.join("submitting.release"), b"").unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(20), steering)
            .await
            .expect("the steer returns once the turn is accepted")
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::to_value(&reply).unwrap(),
            json!({"turn":format!("{session}/1"),"delivery":"injected"})
        );
        dispatching.await.unwrap();
        assert_eq!(steers(&engine, &session).await, [(json!(1), json!(false))]);
    });
}

/// Critical r2 #2 (C2 `SteerInput.token`): a live steer caller's outcome
/// is its own. Its report commits, then more than 1,024 others, of
/// callers that went away, are consumed before it asks: it still learns
/// that its report committed.
#[test]
fn a_suspended_steer_keeps_its_outcome() {
    let Some(root) = child("a_suspended_steer_keeps_its_outcome") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1 << 20));
        let report = |token| via_adapters::Observation::SteerDelivered {
            delivery: via_adapters::observation::SteerDelivery::Injected,
            token: via_adapters::SteerToken::new(token),
        };
        let mut ticket = lane.steer_ticket();
        assert_eq!(lane.steer_tickets(), 1);
        send_held(&sender, &budget, Some("vt-1"), report(ticket.token().get())).await;
        for token in 1..=1025 {
            send_held(
                &sender,
                &budget,
                Some("vt-1"),
                report(1_000_000_000 + token),
            )
            .await;
        }
        let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
        db.busy_timeout(Duration::from_secs(10)).unwrap();
        let reports = || -> i64 {
            db.query_row(
                "SELECT count(*) FROM events WHERE session_id=?1 AND type='steer.delivered'",
                [session.as_str()],
                |row| row.get(0),
            )
            .unwrap()
        };
        tokio::time::timeout(Duration::from_secs(30), async {
            while reports() < 1026 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("every report commits");
        let committed = tokio::time::timeout(Duration::from_secs(5), ticket.committed()).await;
        assert_eq!(committed, Ok(true));
        assert_eq!(
            lane.steer_tickets(),
            0,
            "its consumption resolved the ticket"
        );
        let unanswered = lane.steer_ticket();
        assert_eq!(lane.steer_tickets(), 1);
        drop(unanswered);
        assert_eq!(
            lane.steer_tickets(),
            0,
            "a request's end retires its ticket"
        );
    });
}

/// K2 r4 #1: a keyed steer's ticket whose request still waits when its turn
/// settles stays that request's, which may yet take it back on the
/// driver's refusal; the request going away after the settlement releases
/// it, its ownership with it. One of a turn not settled stays the lane's
/// when its request goes away, and the settlement of its turn releases it.
#[test]
fn a_settled_turn_releases_its_keyed_steers_once_their_requests_are_gone() {
    let Some(root) = child("a_settled_turn_releases_its_keyed_steers_once_their_requests_are_gone")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, lane, _sender) = idle_session_with_lane(&engine, &root).await;
        let keyed = |op_key: &str, number: u32| {
            let key = (session.clone(), op_key.to_owned());
            let owner = engine.keyed_steers.begin(key.clone());
            let ticket = lane.keyed_steer_ticket(Some(super::lane::SteerKey {
                op_key: op_key.to_owned(),
                turn: format!("{session}/{number}"),
                number: turn(number),
                owner,
            }));
            (key, ticket)
        };
        let (waiting, ticket) = keyed("k-1", 1);
        lane.settle_steers(turn(1));
        assert_eq!(lane.steer_tickets(), 1, "its request still waits");
        assert!(engine.keyed_steers.in_flight(&waiting).is_some());
        drop(ticket);
        assert_eq!(lane.steer_tickets(), 0, "its request went away");
        assert!(engine.keyed_steers.in_flight(&waiting).is_none());
        let (later, ticket) = keyed("k-2", 2);
        drop(ticket);
        assert_eq!(lane.steer_tickets(), 1, "its turn has not settled");
        assert!(engine.keyed_steers.in_flight(&later).is_some());
        lane.settle_steers(turn(2));
        assert_eq!(lane.steer_tickets(), 0, "its turn settled");
        assert!(engine.keyed_steers.in_flight(&later).is_none());
    });
}

/// `steer` with the members `raw`, its retry identity their bytes.
async fn steer(engine: &Engine, raw: &Value) -> Result<Value, ApiError> {
    engine
        .steer(
            serde_json::from_value(raw.clone()).unwrap(),
            &raw.to_string(),
        )
        .await
}

/// A fake profile whose steer is native, plus `extra` profile members.
fn steer_profile(extra: &Value) -> Value {
    let unsupported = json!({"support":"unsupported","reason":"no"});
    let mut profile = json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":{"support":"native"},"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": [], "network_control": false, "recover": unsupported,
        "usage": {"tokens":"turn","cost":"unavailable"}
    }});
    for (member, value) in extra.as_object().unwrap() {
        profile[member] = value.clone();
    }
    profile
}

/// An Engine on `root` running the real anchor and the fake agent on
/// `scenario`.
fn open_fake(root: &Path, scenario: &Value) -> std::sync::Arc<Engine> {
    fs::write(root.join("scenario.json"), scenario.to_string()).unwrap();
    let config = AdapterConfig::load(
        BootstrapEnv::from_vars([
            ("VIA_FAKE_AGENT_BINARY", sibling("via-fake-agent")),
            ("VIA_FAKE_SCENARIO", root.join("scenario.json")),
            ("VIA_FAKE_SYNC_DIR", root.join("sync")),
        ]),
        None,
    )
    .unwrap();
    Engine::open_with(
        &root.join("state"),
        &root.join("runtime"),
        config,
        sibling("via"),
        super::DAEMON_QUEUE_LIMIT,
        None,
    )
    .unwrap()
}

/// K2 (via-jm4.36, C1 §3.4): a repeat of a keyed steer whose first attempt
/// is still in flight, its input with the vendor and unacknowledged, waits
/// for that attempt and is answered with its outcome. The driver is asked
/// once; one `steer.delivered` is committed.
#[test]
fn a_keyed_steer_repeat_while_in_flight_waits_for_its_outcome() {
    let Some(root) = child("a_keyed_steer_repeat_while_in_flight_waits_for_its_outcome") else {
        return;
    };
    let turn = "fake-turn-1";
    let scenario = json!({
        "profile": steer_profile(&json!({})),
        "scripts": [{"expected_request":{"type":"start","prompt":"p"},"steps":[
            {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":turn}},
            {"action":"expect_request","expected":{"type":"steer","id":3}},
            {"action":"gate","name":"delivering"},
            {"action":"emit","message":{"type":"steer_delivered","id":3,"vendor_turn_id":turn}},
            {"action":"emit","message":{"type":"terminal","vendor_turn_id":turn,
             "status":"completed","final_text":"done","stop_reason":"end_turn"}},
        ]}],
    });
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { dispatch(&engine, &session).await })
        };
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let first = {
            let engine = std::sync::Arc::clone(&engine);
            let raw = raw.clone();
            tokio::spawn(async move { steer(&engine, &raw).await })
        };
        until(|| sync.join("delivering.entered").exists()).await;
        let repeat = {
            let engine = std::sync::Arc::clone(&engine);
            let raw = raw.clone();
            tokio::spawn(async move { steer(&engine, &raw).await })
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_key_waiting.notified(),
        )
        .await
        .expect("the repeat waits for the first attempt");
        assert!(!first.is_finished() && !repeat.is_finished());
        fs::write(sync.join("delivering.release"), b"").unwrap();
        let delivered = json!({"turn":format!("{session}/1"),"delivery":"injected"});
        assert_eq!(first.await.unwrap().unwrap(), delivered);
        assert_eq!(repeat.await.unwrap().unwrap(), delivered);
        dispatching.await.unwrap();
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(steers(&engine, &session).await, [(json!(1), json!(false))]);
    });
}

/// K2 (via-jm4.36, C1 §3.4): a keyed steer the driver answers
/// `NotDelivered` stores that refusal; a repeat replays it and never asks
/// the driver again, while a new key does.
#[test]
fn a_keyed_steer_repeat_after_not_delivered_replays_the_refusal() {
    let Some(root) = child("a_keyed_steer_repeat_after_not_delivered_replays_the_refusal") else {
        return;
    };
    let turn = "fake-turn-1";
    let scenario = json!({
        "profile": steer_profile(&json!({"steer_refusal":"not_delivered"})),
        "scripts": [{"expected_request":{"type":"start","prompt":"p"},"steps":[
            {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":turn}},
            {"action":"gate","name":"running"},
            {"action":"emit","message":{"type":"terminal","vendor_turn_id":turn,
             "status":"completed","final_text":"done","stop_reason":"end_turn"}},
        ]}],
    });
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = {
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            tokio::spawn(async move { dispatch(&engine, &session).await })
        };
        until(|| sync.join("running.entered").exists()).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":"k-1"});
        let not_delivered = |error: ApiError| {
            let data = error.data();
            (error.kind, data["reason"].clone(), data["delivery"].clone())
        };
        let expected = ("steer_failed", json!("not_delivered"), json!("uncertain"));
        assert_eq!(
            not_delivered(steer(&engine, &raw).await.unwrap_err()),
            expected
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            not_delivered(steer(&engine, &raw).await.unwrap_err()),
            expected
        );
        assert_eq!(
            engine.faults.steer_calls.load(Ordering::Acquire),
            1,
            "a repeat never reaches the driver"
        );
        let other = json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":"k-2"});
        assert_eq!(
            not_delivered(steer(&engine, &other).await.unwrap_err()),
            expected
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 2);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
        assert!(steers(&engine, &session).await.is_empty());
    });
}

/// A steer report (C2 §4 `steer.delivered`).
fn steered() -> via_adapters::Observation {
    via_adapters::Observation::SteerDelivered {
        delivery: via_adapters::observation::SteerDelivery::Injected,
        token: via_adapters::SteerToken::new(1),
    }
}

/// The session's `steer.delivered` events as `(turn, late)`.
async fn steers(engine: &Engine, session: &SessionId) -> Vec<(Value, Value)> {
    events_page(engine, session).await["events"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|event| event["type"] == "steer.delivered")
        .map(|event| (event["turn"].clone(), event["late"].clone()))
        .collect()
}

/// Sol r1 #9 (C1 §6, C2 §2): a steer report that is not the running
/// turn's own is still durable. While turn 2 runs, one naming turn 1's
/// vendor turn commits `steer.delivered` with `turn: 1, late: true`, one
/// naming an unseen vendor turn `turn: null`, and turn 2's own `turn: 2`.
#[test]
fn a_steer_report_of_another_turn_is_committed_during_a_turn() {
    let Some(root) = child("a_steer_report_of_another_turn_is_committed_during_a_turn") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let item = |vendor_turn: &str| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(
                via_adapters::VendorTurnId::try_from(vendor_turn.to_owned()).unwrap(),
            ),
            observation: steered(),
        };
        let queued = vec![item("fake-turn-1"), item("stranger"), item("fake-turn-2")];
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert!(record.first_failure.is_none());
        assert_eq!(
            steers(&engine, &session).await,
            [
                (json!(1), json!(true)),
                (Value::Null, json!(false)),
                (json!(2), json!(false)),
            ]
        );
    });
}

/// Sol r1 #9 (C1 §6, C2 §2 session drain): a steer report received
/// between turns is committed as it arrives, with its own attribution:
/// `turn: null` with no vendor turn, and `turn: 1, late: true` naming turn
/// 1's.
#[test]
fn a_between_turn_steer_report_is_committed() {
    let Some(root) = child("a_between_turn_steer_report_is_committed") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, steered()).await;
        send_held(&sender, &budget, Some("vt-1"), steered()).await;
        let expected = [(Value::Null, json!(false)), (json!(1), json!(true))];
        tokio::time::timeout(Duration::from_secs(10), async {
            while steers(&engine, &session).await != expected {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the steer reports are committed");
    });
}

/// S-CORE c4 r2 item 1b (C2 §2 session drain, decision H3 as narrowed):
/// a durable observation received between turns is committed as it
/// arrives, with its own attribution and no next turn: a session-level
/// denial `turn: null`, and a late one naming an earlier vendor turn with
/// that turn and `late: true`. No slot is left behind.
#[test]
fn a_between_turn_denial_is_committed_before_any_next_turn() {
    let Some(root) = child("a_between_turn_denial_is_committed_before_any_next_turn") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, denied("session")).await;
        send_held(&sender, &budget, Some("vt-1"), denied("late")).await;
        until_denials(
            &engine,
            &session,
            &[
                (json!("session"), Value::Null, json!(false)),
                (json!("late"), json!(1), json!(true)),
            ],
        )
        .await;
        until(|| budget.available_permits() == 1_000).await;
        assert!(engine.slot(&session).is_none(), "the write's slot is gone");
        // No next turn was queued or run.
        let page = events_page(&engine, &session).await;
        assert!(
            page["events"]
                .as_array()
                .unwrap()
                .iter()
                .all(|event| event["turn"] != 2),
            "{page}"
        );
    });
}

/// S-CORE c4 r2 items 1a and 5 (decision H3 as narrowed, C1 §6.1): an
/// identity confirmed between turns commits `session.opened` with C1's
/// members, the handshake's `vendor_version` included, and writes the
/// session's identity columns in the same transaction, from which
/// `status` and the lane's recovery read it.
#[test]
fn a_between_turn_identity_commits_its_open_event_and_the_columns() {
    let Some(root) = child("a_between_turn_identity_commits_its_open_event_and_the_columns") else {
        return;
    };
    run(async {
        let engine = open(&root);
        // The lane the session's dispatch opened, its driver on generation 1.
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        let lane = super::lock(&engine.lanes)
            .get(&session)
            .cloned()
            .expect("the session's lane");
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let identity = via_adapters::observation::Identity {
            vendor_session_id: "vs-1".to_owned(),
            connection_id: lane.driver.connection_id().expect("a generation"),
            transcript: Some(PathBuf::from("/t/vs-1.jsonl")),
            vendor_version: Some("9.9.9".to_owned()),
        };
        let item = via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: None,
            observation: via_adapters::Observation::IdentityConfirmed(identity),
        };
        let permit = std::sync::Arc::clone(&budget).try_acquire_owned().unwrap();
        lane.dispose(via_adapters::Admitted { item, permit }).await;
        assert!(lane.verified());
        let page = events_page(&engine, &session).await;
        let opened: Vec<&Value> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|event| event["type"] == "session.opened")
            .collect();
        assert_eq!(opened.len(), 1, "{page}");
        let mut members: Vec<&str> = opened[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        members.sort_unstable();
        assert_eq!(
            members,
            [
                "at",
                "late",
                "route",
                "seq",
                "session_id",
                "turn",
                "type",
                "vendor_session_id",
                "vendor_version"
            ],
            "{page}"
        );
        assert_eq!(opened[0]["vendor_version"], "9.9.9");
        assert_eq!(opened[0]["vendor_session_id"], "vs-1");
        assert!(opened[0]["turn"].is_null());
        let route = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap()
            .route;
        assert_eq!(route.vendor_session_id.as_deref(), Some("vs-1"));
        assert_eq!(route.transcript.as_deref(), Some("/t/vs-1.jsonl"));
    });
}

/// How many `session.opened`/`session.reopened` the session committed.
async fn opens(engine: &Engine, session: &SessionId) -> usize {
    event_types(engine, session)
        .await
        .into_iter()
        .filter(|kind| kind == "session.opened" || kind == "session.reopened")
        .count()
}

/// The session's identity columns.
async fn identity_columns(
    engine: &Engine,
    session: &SessionId,
) -> (Option<String>, Option<String>) {
    let route = engine
        .store
        .session_snapshot(session)
        .await
        .unwrap()
        .unwrap()
        .route;
    (route.vendor_session_id, route.transcript)
}

/// Sol r2 #5 (C2 §4.1: retained tombstones cannot be reassigned;
/// exhaustion escalates to connection failure): a lane whose vendor turns
/// overflow its tombstones fails. The running turn keeps its claim; once
/// it ends, the lane's actor retires it (`ObservationOverflow`), and the
/// session's next turn opens a successor with no inherited vendor turns.
#[test]
fn tombstone_exhaustion_fails_and_retires_the_lane() {
    let Some(root) = child("tombstone_exhaustion_fails_and_retires_the_lane") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        let (lane, _sender) = adopt_test_lane(&engine, &root, &session).await;
        let claim = lane.claim().expect("an idle lane is claimed");
        let bound = u32::try_from(super::lane::VENDOR_TURNS + 1024).unwrap();
        for number in 1..=bound + 1 {
            lane.map_vendor_turn(&format!("v{number}"), turn(number));
        }
        assert!(lane.failed(), "the overflow fails the lane");
        // The actor's health read kept the failure, and its claim check
        // follows with no await between them.
        until(|| lane.first_cause().is_some()).await;
        assert_eq!(
            *lane.driver.health().borrow(),
            via_adapters::DriverHealth::Open,
            "a claimed lane is not retired"
        );
        drop(claim);
        tokio::time::timeout(Duration::from_secs(5), lane.retired())
            .await
            .expect("the lane's actor retires the overflowed lane");
        assert_eq!(
            lane.first_cause(),
            Some(via_adapters::DriverFailure::ObservationOverflow)
        );
        assert!(lane.claim().is_none());
        assert!(engine.claim_lane(&session).await.is_none());
        let route = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap()
            .route;
        let successor = engine
            .open_lane(
                &session,
                (
                    (&route, &plain_effective(), frozen_inherit(&route)),
                    root.clone(),
                ),
                resident(&engine),
            )
            .await;
        assert!(!successor.failed());
        assert_eq!(
            successor.attribute(Some("v1"), None),
            super::lane::Attribution::Session
        );
    });
}

/// Sol r2 #4 (C2 §2 delayed identity, C1 §3.7): an identity confirmation
/// counts only for the driver's current connection generation. A stale
/// one commits nothing; the current one commits one `session.opened` and
/// the columns, and verifies; the same generation confirming again with a
/// new transcript hint writes the columns with no event. (A reopen's reset
/// is `core_identity_verification_follows_the_connection_generation`.)
#[test]
fn identity_counts_only_for_the_current_connection_generation() {
    let Some(root) = child("identity_counts_only_for_the_current_connection_generation") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        let lane = super::lock(&engine.lanes)
            .get(&session)
            .cloned()
            .expect("the session's lane");
        let current = lane
            .driver
            .connection_id()
            .expect("a connection generation");
        assert!(!lane.verified());
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let confirm = |connection: &str, transcript: Option<&str>| {
            let permit = std::sync::Arc::clone(&budget).try_acquire_owned().unwrap();
            via_adapters::Admitted {
                item: via_adapters::ObservationItem {
                    at: tokio::time::Instant::now(),
                    vendor_turn: None,
                    observation: via_adapters::Observation::IdentityConfirmed(
                        via_adapters::observation::Identity {
                            vendor_session_id: "vs-1".to_owned(),
                            connection_id: connection.to_owned(),
                            transcript: transcript.map(PathBuf::from),
                            vendor_version: None,
                        },
                    ),
                },
                permit,
            }
        };
        // A stale generation's confirmation commits nothing.
        lane.dispose(confirm("fake-999", Some("/t/stale.jsonl")))
            .await;
        assert_eq!(opens(&engine, &session).await, 0);
        assert_eq!(identity_columns(&engine, &session).await, (None, None));
        assert!(lane.identity().is_none());
        assert!(!lane.verified());
        // The current generation's: one open event and the columns.
        lane.dispose(confirm(&current, Some("/t/a.jsonl"))).await;
        assert_eq!(opens(&engine, &session).await, 1);
        assert_eq!(
            identity_columns(&engine, &session).await,
            (Some("vs-1".to_owned()), Some("/t/a.jsonl".to_owned()))
        );
        assert!(lane.verified());
        // The same generation again, with a new hint: the columns only.
        lane.dispose(confirm(&current, Some("/t/b.jsonl"))).await;
        lane.dispose(confirm(&current, None)).await;
        assert_eq!(opens(&engine, &session).await, 1);
        assert_eq!(
            identity_columns(&engine, &session).await,
            (Some("vs-1".to_owned()), Some("/t/b.jsonl".to_owned()))
        );
        assert!(lane.verified());
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// S-CORE c4 r2 item 1b: final shutdown waits for each lane's actor,
/// which commits what its channel still has before the lane goes; a denial
/// received after the final-shutdown fence is still committed.
#[test]
fn a_between_turn_denial_at_final_shutdown_is_committed() {
    let Some(root) = child("a_between_turn_denial_at_final_shutdown_is_committed") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        engine.enter_final_shutdown().await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, denied("at shutdown")).await;
        drop(lane);
        let report = shutdown(&engine).await;
        assert_eq!(report.unstarted_dispatchers, 0);
        assert_eq!(
            denials(&engine, &session).await,
            [(json!("at shutdown"), Value::Null, json!(false))]
        );
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// S-CORE c4 r2 item 1b: a denial received between turns and followed by
/// the session's close is committed before `session.closed`; nothing
/// commits after it.
#[test]
fn a_between_turn_denial_followed_by_close_is_still_in_events() {
    let Some(root) = child("a_between_turn_denial_followed_by_close_is_still_in_events") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, denied("before close")).await;
        let (closed, ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session)
        );
        closed.unwrap();
        let page = events_page(&engine, &session).await;
        let types: Vec<&str> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect();
        let denied_at = types.iter().position(|kind| *kind == "action.denied");
        let closed_at = types.iter().position(|kind| *kind == "session.closed");
        assert!(denied_at.is_some() && denied_at < closed_at, "{types:?}");
        assert_eq!(*types.last().unwrap(), "session.closed", "{types:?}");
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Sol r3 N9 (design §7.5): a between-turn session write that did not
/// commit is the session's failure: `store_failure.scope` is `session`,
/// addressed to the session, and nothing latches.
#[test]
fn a_failed_between_turn_write_is_the_sessions_failure() {
    let Some(root) = child("a_failed_between_turn_write_is_the_sessions_failure") else {
        return;
    };
    let _points = fail_first(&root, "store.commit.session_event");
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, denied("lost")).await;
        until(|| engine.store_failure_status().is_some()).await;
        assert!(!engine.store_failed(), "not committed: nothing latches");
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["scope"], "session", "{status}");
        assert_eq!(status["affected"]["addresses"], json!([session.as_str()]));
    });
}

/// Sol r2 #3, Sol r3 N1: a turn's claim never takes the session channel
/// from the lane's actor, which keeps draining it until the turn is
/// handed over: a dispatch that claims the lane and never runs strands no
/// durable item.
#[test]
fn a_claimed_lane_keeps_draining_its_channel() {
    let Some(root) = child("a_claimed_lane_keeps_draining_its_channel") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let claim = lane.claim().expect("an idle lane is claimed");
        for target in ["first", "second", "third"] {
            send_held(&sender, &budget, None, denied(target)).await;
        }
        until_denials(
            &engine,
            &session,
            &[
                (json!("first"), Value::Null, json!(false)),
                (json!("second"), Value::Null, json!(false)),
                (json!("third"), Value::Null, json!(false)),
            ],
        )
        .await;
        until(|| budget.available_permits() == 1_000).await;
        drop(claim);
    });
}

/// Sol r2 #2, #3, #9: replacing a retired lane waits for its actor's end,
/// which commits what its channel still has, before the successor exists,
/// and keeps the session's one byte budget for the successor's channel.
#[test]
fn replacing_a_retired_lane_keeps_its_items_and_the_budget() {
    let Some(root) = child("replacing_a_retired_lane_keeps_its_items_and_the_budget") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        for target in ["one", "two"] {
            send_held(&sender, &budget, None, denied(target)).await;
        }
        assert!(lane.begin_retire(), "an idle lane retires");
        assert!(lane.claim().is_none(), "a retiring lane is never claimed");
        let route = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap()
            .route;
        let successor = engine
            .open_lane(
                &session,
                (
                    (&route, &plain_effective(), frozen_inherit(&route)),
                    root.clone(),
                ),
                resident(&engine),
            )
            .await;
        // Committed before the successor was made.
        assert_eq!(
            denials(&engine, &session).await,
            [
                (json!("one"), Value::Null, json!(false)),
                (json!("two"), Value::Null, json!(false)),
            ]
        );
        assert_eq!(budget.available_permits(), 1_000);
        assert!(
            successor.budget().shares(lane.budget()),
            "one session budget"
        );
        assert!(
            matches!(
                *lane.driver.health().borrow(),
                via_adapters::DriverHealth::Closed
            ),
            "retired before it was replaced"
        );
    });
}

/// S-CORE c4 r2 item 4 (C1 §5: adapter-reported warnings "reach the
/// envelope only as these codes"): the running turn's own adapter warning
/// whose code is in C1's closed list adds that code to the envelope's
/// `warnings` once, with VIA's own message and the data within 4 KiB;
/// another code, and a late one of an earlier turn, stay events only.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one turn's warnings and the envelope built from them"
)]
fn closed_list_adapter_warnings_reach_the_envelope_once_per_code() {
    let Some(root) = child("closed_list_adapter_warnings_reach_the_envelope_once_per_code") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let warning = |vendor_turn: &str, code: &'static str, data: Option<Value>| {
            via_adapters::ObservationItem {
                at: tokio::time::Instant::now(),
                vendor_turn: Some(
                    via_adapters::VendorTurnId::try_from(vendor_turn.to_owned()).unwrap(),
                ),
                observation: via_adapters::Observation::Warning(via_adapters::Warning {
                    code,
                    message: "the vendor's own words".to_owned(),
                    data,
                }),
            }
        };
        let categories = json!({"categories":[{"category":"c","requested":"r","effective":"e"}]});
        let queued = vec![
            warning("fake-turn-2", "vendor_specific", None),
            warning(
                "fake-turn-2",
                "config_switch_unverified",
                Some(categories.clone()),
            ),
            warning(
                "fake-turn-2",
                "config_switch_unverified",
                Some(json!({"second":true})),
            ),
            warning("fake-turn-1", "structured_output_missing", None),
            warning(
                "fake-turn-2",
                "deprecated",
                Some(json!({"big":"d".repeat(5000)})),
            ),
            // C2 gap A5: a route raises `credential_state_unchecked` the
            // same way (OpenCode §4.3, every turn of the server generation).
            warning("fake-turn-2", "credential_state_unchecked", None),
        ];
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert!(record.first_failure.is_none());
        // Sol r3 N8: the record retains each listed warning already within
        // its caps, not the adapter's data the envelope would drop.
        let kept = serde_json::to_value(&record.vendor.warnings).unwrap();
        assert!(
            kept.as_array().unwrap().iter().all(|warning| warning
                .get("data")
                .is_none_or(|data| data.to_string().len() <= 4096)),
            "{kept}"
        );
        let page = events_page(&engine, &session).await;
        let events = page["events"].as_array().unwrap();
        // Turn 1's own `launch_failed` (its absent anchor) is not the
        // adapter's.
        let codes: Vec<&Value> = events
            .iter()
            .filter(|event| event["type"] == "warning" && event["code"] != "launch_failed")
            .map(|event| &event["code"])
            .collect();
        assert_eq!(codes.len(), 6, "every one is an event: {page}");
        assert!(codes.contains(&&json!("vendor_specific")), "{page}");
        let at = "2026-01-01T00:00:00.000Z".to_owned();
        let envelope = super::terminal::turn_envelope(
            (&session, record.turn, &crate::intake::TurnPlan::default()),
            super::terminal::blank("completed", "end_turn", None),
            None,
            (None, None),
            (
                crate::api::Timestamps {
                    queued_at: at.clone(),
                    submitted_at: None,
                    accepted_at: None,
                    ended_at: at,
                },
                None,
            ),
            (1, 1),
            record.vendor.clone(),
        );
        let envelope = serde_json::to_value(&envelope).unwrap();
        let adapter: Vec<&Value> = envelope["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|warning| warning["code"] != "vendor_version_untested")
            .collect();
        let listed: Vec<&Value> = adapter.iter().map(|warning| &warning["code"]).collect();
        assert_eq!(
            listed,
            [
                &json!("config_switch_unverified"),
                &json!("deprecated"),
                &json!("credential_state_unchecked"),
            ],
            "{envelope}"
        );
        assert_eq!(adapter[0]["data"], categories, "the first one's data");
        for warning in &adapter {
            let message = warning["message"].as_str().unwrap();
            assert!(!message.is_empty() && message != "the vendor's own words");
            assert!(message.len() <= 1024);
        }
        assert!(
            adapter[1].get("data").is_none(),
            "over 4 KiB: {}",
            adapter[1]
        );
    });
}

/// Sol r1 F4 (C1 §6.1, §5): adapter warnings while a turn runs commit
/// `warning` events with their own attribution, the running turn's or an
/// earlier turn's `late: true`, within C1 §5's caps: `message` cut to
/// 1 KiB encoded, `data` over 4 KiB encoded left out.
#[test]
fn adapter_warnings_commit_warning_events_within_the_caps() {
    let Some(root) = child("adapter_warnings_commit_warning_events_within_the_caps") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let warning = |vendor_turn: &str, message: String, data: Option<Value>| {
            via_adapters::ObservationItem {
                at: tokio::time::Instant::now(),
                vendor_turn: Some(
                    via_adapters::VendorTurnId::try_from(vendor_turn.to_owned()).unwrap(),
                ),
                observation: via_adapters::Observation::Warning(via_adapters::Warning {
                    code: "deprecated",
                    message,
                    data,
                }),
            }
        };
        let queued = vec![
            warning("fake-turn-2", "own".to_owned(), Some(json!({"k":"v"}))),
            warning("fake-turn-1", "late".to_owned(), None),
            warning(
                "fake-turn-2",
                "w".repeat(2048),
                Some(json!({"big":"d".repeat(5000)})),
            ),
        ];
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                queued,
            )
            .await;
        assert!(record.first_failure.is_none());
        let page = events_page(&engine, &session).await;
        let warnings: Vec<&Value> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            // Turn 1's own `launch_failed` (its absent anchor) is not the
            // adapter's.
            .filter(|event| event["type"] == "warning" && event["code"] != "launch_failed")
            .collect();
        assert_eq!(warnings.len(), 3, "{page}");
        assert_eq!(
            (
                &warnings[0]["turn"],
                &warnings[0]["late"],
                &warnings[0]["message"]
            ),
            (&json!(2), &json!(false), &json!("own")),
        );
        assert_eq!(warnings[0]["code"], "deprecated");
        assert_eq!(warnings[0]["data"], json!({"k":"v"}));
        assert_eq!(
            (
                &warnings[1]["turn"],
                &warnings[1]["late"],
                &warnings[1]["message"]
            ),
            (&json!(1), &json!(true), &json!("late")),
        );
        assert_eq!(warnings[2]["message"], "w".repeat(1022));
        assert!(warnings[2].get("data").is_none(), "{}", warnings[2]);
    });
}

/// The session's `action.denied` targets, in commit order.
#[cfg(feature = "test-failpoints")]
async fn denied_targets(engine: &Engine, session: &SessionId) -> Vec<String> {
    denials(engine, session)
        .await
        .into_iter()
        .map(|(target, _, _)| target.as_str().unwrap_or_default().to_owned())
        .collect()
}

/// Sends the denials `targets`, session-level, into a test lane's channel
/// with permits of `budget`.
#[cfg(feature = "test-failpoints")]
async fn send_denials(
    sender: &tokio::sync::mpsc::Sender<via_adapters::Admitted>,
    budget: &std::sync::Arc<tokio::sync::Semaphore>,
    targets: &[&str],
) {
    for target in targets {
        send_held(sender, budget, None, denied(target)).await;
    }
}

/// Releases the paused hit `n` of `point` in `dir`.
fn release_point(dir: &Path, point: &str, n: u64) {
    fs::write(dir.join(format!("{point}.{n}.release")), b"").unwrap();
}

/// Waits for the lane's completion, failing after 10 s.
#[cfg(feature = "test-failpoints")]
async fn retired_within(lane: &super::lane::Lane) {
    tokio::time::timeout(Duration::from_secs(10), lane.retired())
        .await
        .expect("the lane's completion is published");
}

/// Sol r3 N4 (lane actor ruling): a session close whose caller is dropped
/// mid-close, while the lane commits a between-turn item and two more
/// wait, still closes the driver and commits every one; the lane's
/// completion is published only after.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_dropped_close_still_closes_and_drains_the_lane() {
    let Some(root) = child("a_dropped_close_still_closes_and_drains_the_lane") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one", "two", "three"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        let deadline = Deadline::at(tokio::time::Instant::now() + Duration::from_secs(5));
        // The close is under way, then its caller is dropped.
        let closing = engine.close_lane(&session, via_adapters::CloseMode::Graceful, deadline);
        assert!(
            tokio::time::timeout(Duration::from_millis(100), closing)
                .await
                .is_err(),
            "the close waits for the commit in flight"
        );
        release_point(&points, "core.lane.dispose", 1);
        retired_within(&lane).await;
        assert_eq!(
            denied_targets(&engine, &session).await,
            ["one", "two", "three"]
        );
        assert!(matches!(
            *lane.driver.health().borrow(),
            via_adapters::DriverHealth::Closed
        ));
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Sol r3 N4 (lane actor ruling): a daemon force while the close pass
/// closes the lane ends the close pass, never the close: the driver
/// closes and every durable item the lane had is committed.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_force_during_close_still_closes_and_drains_the_lane() {
    let Some(root) = child("a_force_during_close_still_closes_and_drains_the_lane") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    // Acknowledged only: the close asked the lane's actor for its end.
    arm_point(
        &points,
        "core.lane.close_requested",
        1,
        &json!({"action":"delay","value":0}),
    );
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one", "two", "three"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        let forcing = async {
            // The close pass asked for the lane's close, which waits for
            // the item in flight; then the daemon is forced.
            until(|| acked(&points, "core.lane.close_requested", 1)).await;
            engine.request_stop(&force()).await.unwrap();
        };
        let (_closed, (), ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session),
            forcing
        );
        release_point(&points, "core.lane.dispose", 1);
        retired_within(&lane).await;
        assert_eq!(
            denied_targets(&engine, &session).await,
            ["one", "two", "three"]
        );
        assert!(matches!(
            *lane.driver.health().borrow(),
            via_adapters::DriverHealth::Closed
        ));
    });
}

/// Sol r3 N4 (lane actor ruling): a replacement whose caller is dropped
/// while the old lane is still disposing leaves that lane registered and
/// owning its work: it retires and commits every durable item it had.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_dropped_replacement_leaves_the_old_lane_owning_its_work() {
    let Some(root) = child("a_dropped_replacement_leaves_the_old_lane_owning_its_work") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one", "two", "three"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        let route = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap()
            .route;
        let effective = plain_effective();
        {
            let replacing = engine.open_lane(
                &session,
                ((&route, &effective, frozen_inherit(&route)), root.clone()),
                resident(&engine),
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), replacing)
                    .await
                    .is_err(),
                "the replacement waits for the old lane's disposal"
            );
        }
        let registered = super::lock(&engine.lanes).get(&session).cloned();
        assert!(
            registered.is_some_and(|kept| std::sync::Arc::ptr_eq(&kept, &lane)),
            "the old lane stays registered until its disposal completes"
        );
        release_point(&points, "core.lane.dispose", 1);
        retired_within(&lane).await;
        assert_eq!(
            denied_targets(&engine, &session).await,
            ["one", "two", "three"]
        );
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Sol r3 N5 (lane actor ruling): final shutdown whose lane drain does not
/// finish within its bound reports the shutdown incomplete, and the lane
/// keeps owning what it had: once its commit in flight returns, the rest
/// is committed, never silently dropped.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_shutdown_with_an_unfinished_drain_is_incomplete_and_loses_nothing() {
    let Some(root) = child("a_shutdown_with_an_unfinished_drain_is_incomplete_and_loses_nothing")
    else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one", "two", "three"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        let report = shutdown(&engine).await;
        assert!(!report.is_clean(), "{report:?}");
        assert!(report.pending_tasks >= 1, "{report:?}");
        release_point(&points, "core.lane.dispose", 1);
        until_denials(
            &engine,
            &session,
            &[
                (json!("one"), Value::Null, json!(false)),
                (json!("two"), Value::Null, json!(false)),
                (json!("three"), Value::Null, json!(false)),
            ],
        )
        .await;
    });
}

/// Sol r3 N3 (lane actor ruling): a driver whose health fails between
/// turns, with durable items still in the lane's channel, is retired only
/// after every one is committed: the lane's completion follows them.
#[cfg(feature = "test-failpoints")]
#[test]
fn health_retirement_commits_the_items_it_finds_first() {
    let Some(root) = child("health_retirement_commits_the_items_it_finds_first") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        use via_adapters::{Prepared, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        send_denials(&sender, &budget, &["two", "three"]).await;
        // An abandoned `run_turn` fails the driver's health.
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        {
            let mut running = Box::pin(lane.driver.run_turn(spec, cx));
            tokio::select! {
                biased;
                _ = &mut running => panic!("the turn ended before it was abandoned"),
                () = std::future::ready(()) => {}
            }
        }
        let mut health = lane.driver.health();
        tokio::time::timeout(
            Duration::from_secs(5),
            health.wait_for(|health| !matches!(health, via_adapters::DriverHealth::Open)),
        )
        .await
        .expect("the abandoned turn fails the driver")
        .unwrap();
        release_point(&points, "core.lane.dispose", 1);
        retired_within(&lane).await;
        assert_eq!(
            denied_targets(&engine, &session).await,
            ["one", "two", "three"],
            "committed before the completion"
        );
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Sol r3 N7 (C2 §2 delayed identity, C1 §5): an identity the session
/// channel still has when a turn begins is committed by the turn's
/// pre-turn drain, and the turn's record takes it: its envelope reports
/// the identity Store has, not the one the lane had before the drain.
#[test]
fn an_identity_drained_before_a_turn_is_the_turns() {
    let Some(root) = child("an_identity_drained_before_a_turn_is_the_turns") else {
        return;
    };
    run(async {
        use via_adapters::{Prepared, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let session = new_session(&engine).await;
        // Turn 1's dispatch opens the lane, whose driver connects
        // (generation 1) before the absent anchor fails its launch.
        dispatch(&engine, &session).await;
        let claim = super::lock(&engine.lanes).get(&session).cloned().unwrap();
        let (slot, mut record, effective, orders) = turn_2_running(&engine, &session).await;
        // The test committed turn 2's submission past the slot's head.
        slot.head
            .lock(&engine.store, &session)
            .await
            .unwrap()
            .lost();
        assert!(claim.identity().is_none());
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let identity = via_adapters::observation::Identity {
            vendor_session_id: "vs-n7".to_owned(),
            connection_id: claim.driver.connection_id().expect("turn 1 connected"),
            transcript: Some(PathBuf::from("/t/vs-n7.jsonl")),
            vendor_version: None,
        };
        let confirmed = via_adapters::Observation::IdentityConfirmed(identity);
        send_held(&sender, &budget, None, confirmed).await;
        let mut inbox = super::lane::Inbox::of(receiver);
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        engine
            .execute_turn(
                (&slot, &claim),
                (&mut record, &effective),
                (orders, &mut inbox),
                (spec, cx),
            )
            .await;
        assert_eq!(
            identity_columns(&engine, &session).await,
            (Some("vs-n7".to_owned()), Some("/t/vs-n7.jsonl".to_owned())),
            "the pre-turn drain committed it"
        );
        let kept = record
            .vendor
            .identity
            .as_ref()
            .expect("the turn's identity");
        assert_eq!(kept.vendor_session_id, "vs-n7");
        assert_eq!(kept.transcript.as_deref(), Some("/t/vs-n7.jsonl"));
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Arms hit `occurrence` of `point` in `dir` with `action`'s members.
#[cfg(feature = "test-failpoints")]
fn arm_point(dir: &Path, point: &str, occurrence: u64, action: &Value) {
    let mut command = json!({"token":FAILPOINT_TOKEN,"occurrence":occurrence});
    for (member, value) in action.as_object().into_iter().flatten() {
        command[member] = value.clone();
    }
    fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
}

/// Sol r4 R1 (lane actor ruling): a turn whose lane ended before the
/// handover, at the drivers' cancellation, is never run by its caller:
/// aborting the dispatcher while the turn runs leaves it running to its
/// terminal.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_turn_its_ended_lane_gave_back_outlives_its_aborted_dispatcher() {
    let Some(root) = child("a_turn_its_ended_lane_gave_back_outlives_its_aborted_dispatcher")
    else {
        return;
    };
    let points = pause_first(&root, "core.run.settling");
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        let (lane, _sender) = adopt_test_lane(&engine, &root, &session).await;
        engine
            .faults
            .hold_before_grant
            .store(true, Ordering::Release);
        let dispatcher = tokio::spawn({
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            async move {
                let _ = engine.dispatcher(session).await;
            }
        });
        engine.faults.grant_paused.notified().await;
        // The turn holds the lane's claim; the drivers' cancellation ends
        // the lane before the turn is handed over.
        engine.cancel.cancel();
        retired_within(&lane).await;
        engine.faults.grant_release.notify_one();
        until(|| acked(&points, "core.run.settling", 1)).await;
        dispatcher.abort();
        let _ = dispatcher.await;
        release_point(&points, "core.run.settling", 1);
        tokio::time::timeout(Duration::from_secs(10), async {
            while engine.result(&format!("{session}/1")).await.is_err() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the turn reaches its terminal");
    });
}

/// Sol r4 R2 (lane actor ruling): a turn handed over while the lane
/// disposes of its channel at the drivers' cancellation runs before the
/// lane's completion is published: whoever waits for that completion
/// finds the turn ended.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_lane_completes_only_after_a_turn_handed_over_in_its_final_disposal() {
    let Some(root) = child("a_lane_completes_only_after_a_turn_handed_over_in_its_final_disposal")
    else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let engine = open(&root);
        let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let claim = lane.claim().expect("an open lane");
        send_denials(&sender, &budget, &["one"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        // The lane ends at the drivers' cancellation; its final disposal
        // takes "two".
        engine.cancel.cancel();
        send_denials(&sender, &budget, &["two"]).await;
        arm_point(&points, "core.lane.dispose", 2, &json!({"action":"pause"}));
        release_point(&points, "core.lane.dispose", 1);
        until(|| acked(&points, "core.lane.dispose", 2)).await;
        let ended = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let job = super::lane::turn_job({
            let ended = std::sync::Arc::clone(&ended);
            move |_inbox| {
                Box::pin(async move {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    ended.store(true, Ordering::Release);
                    drop(claim);
                })
            }
        });
        assert!(lane.hand_over(job).is_ok(), "the lane has not ended");
        release_point(&points, "core.lane.dispose", 2);
        retired_within(&lane).await;
        assert!(
            ended.load(Ordering::Acquire),
            "the turn ended before the lane's completion"
        );
        assert_eq!(denied_targets(&engine, &session).await, ["one", "two"]);
    });
}

/// Sol r4 R3 (lane actor ruling): an item the channel admits after the
/// lane's last empty read, before its admission closes, is committed
/// before the lane's completion, never dropped with the channel.
#[cfg(feature = "test-failpoints")]
#[test]
fn an_item_admitted_as_the_lane_ends_is_committed_before_its_end() {
    let Some(root) = child("an_item_admitted_as_the_lane_ends_is_committed_before_its_end") else {
        return;
    };
    let points = pause_first(&root, "core.lane.admission_close");
    run(async {
        let engine = open(&root);
        // No turn is dispatched: the session's only lane is this one.
        let session = new_session(&engine).await;
        let (lane, sender) = adopt_test_lane(&engine, &root, &session).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        assert!(lane.begin_retire(), "an unclaimed lane retires");
        until(|| acked(&points, "core.lane.admission_close", 1)).await;
        send_denials(&sender, &budget, &["late"]).await;
        release_point(&points, "core.lane.admission_close", 1);
        retired_within(&lane).await;
        assert_eq!(denied_targets(&engine, &session).await, ["late"]);
        assert_eq!(budget.available_permits(), 1_000);
    });
}

/// Sol r4 R4 (design §6.8 step 3): under force, a session whose lane is
/// still disposing of durable items past its drain's bound is never
/// closed: neither the force's last queued cancellation nor the closure
/// pass commits `session.closed`. Shutdown is incomplete, and every item
/// is committed once the lane goes on, none refused by a closed session.
#[cfg(feature = "test-failpoints")]
#[test]
fn force_never_closes_a_session_whose_lane_drain_is_unfinished() {
    let Some(root) = child("force_never_closes_a_session_whose_lane_drain_is_unfinished") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        send_denials(&sender, &budget, &["two", "three"]).await;
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        dispatch(&engine, &session).await;
        let report = shutdown(&engine).await;
        assert!(!report.is_clean(), "{report:?}");
        let snapshot = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot.closed, "the session stays open for restart");
        release_point(&points, "core.lane.dispose", 1);
        until_denials(
            &engine,
            &session,
            &[
                (json!("one"), Value::Null, json!(false)),
                (json!("two"), Value::Null, json!(false)),
                (json!("three"), Value::Null, json!(false)),
            ],
        )
        .await;
    });
}

/// A backlog of `count` denials, `d0` onwards, naming no vendor turn.
fn denial_backlog(count: usize) -> Vec<via_adapters::ObservationItem> {
    (0..count)
        .map(|n| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: None,
            observation: denied(&format!("d{n}")),
        })
        .collect()
}

/// How many of the session's `action.denied` events precede its
/// `cancel.requested`, and how many there are.
async fn denials_before_the_order(engine: &Engine, session: &SessionId) -> (usize, usize) {
    let types = event_types(engine, session).await;
    let at = types
        .iter()
        .position(|kind| kind == "cancel.requested")
        .expect("the drain serviced the order");
    let denied = |kinds: &[String]| kinds.iter().filter(|kind| *kind == "action.denied").count();
    (denied(&types[..at]), denied(&types))
}

/// Sol r4 R5 (runtime §8): a turn's final drain over a large ready backlog
/// services the turn's pending stop order within 128 items: its
/// `cancel.requested` commits before the backlog's 129th denial, and
/// every denial is still committed.
#[test]
fn a_final_drain_services_a_pending_order_within_128_items() {
    let Some(root) = child("a_final_drain_services_a_pending_order_within_128_items") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (session, slot, lane, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        slot.idle_order(turn(2));
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                denial_backlog(300),
            )
            .await;
        let (before, all) = denials_before_the_order(&engine, &session).await;
        assert!(before <= 128, "{before} denials before the order");
        assert_eq!(all, 300);
    });
}

/// Sol r4 R5 (runtime §8): a turn's pre-turn drain over a large ready
/// backlog services the turn's pending stop order within 128 items, before
/// the turn starts.
#[test]
fn a_pre_turn_drain_services_a_pending_order_within_128_items() {
    let Some(root) = child("a_pre_turn_drain_services_a_pending_order_within_128_items") else {
        return;
    };
    run(async {
        use via_adapters::{Prepared, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let (session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        // The test committed turn 2's submission past the slot's head; the
        // turn writes at the slot's head, as a dispatched turn does.
        slot.head
            .lock(&engine.store, &session)
            .await
            .unwrap()
            .lost();
        record.head = std::sync::Arc::clone(&slot.head);
        slot.idle_order(turn(2));
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(10_000));
        let (sender, receiver) = tokio::sync::mpsc::channel(512);
        for n in 0..300 {
            send_held(&sender, &budget, None, denied(&format!("d{n}"))).await;
        }
        let mut inbox = super::lane::Inbox::of(receiver);
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        engine
            .execute_turn(
                (&slot, &claim),
                (&mut record, &effective),
                (orders, &mut inbox),
                (spec, cx),
            )
            .await;
        let (before, all) = denials_before_the_order(&engine, &session).await;
        assert!(before <= 128, "{before} denials before the order");
        assert_eq!(all, 300);
        assert_eq!(budget.available_permits(), 10_000);
    });
}

/// Sol r5 R8 (design §6.8 step 3): force's last queued cancellation that
/// meets final shutdown while it waits for the lanes' actors, with an
/// actor still holding a durable item past its drain's bound, commits no
/// `session.closed`: the lane stays the session's until its actor ended.
/// Shutdown is incomplete, and every item is committed once the actor
/// goes on, none refused by a closed session.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_cancellation_during_the_lane_drain_wait_never_closes_the_session() {
    let Some(root) = child("a_cancellation_during_the_lane_drain_wait_never_closes_the_session")
    else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    arm_point(
        &points,
        "core.lane.drain_wait",
        1,
        &json!({"action":"pause"}),
    );
    run(async {
        let engine = open(&root);
        let (session, _lane, sender) = idle_session_with_lane(&engine, &root).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_denials(&sender, &budget, &["one"]).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        send_denials(&sender, &budget, &["two"]).await;
        resume(&engine, &session, None).await;
        engine.request_stop(&force()).await.unwrap();
        // The force's last queued cancellation holds before its close check.
        engine
            .faults
            .hold_before_close
            .store(true, Ordering::Release);
        let dispatcher = tokio::spawn({
            let engine = std::sync::Arc::clone(&engine);
            let session = session.clone();
            async move { dispatch(&engine, &session).await }
        });
        engine.faults.granted.notified().await;
        let shutting = tokio::spawn({
            let engine = std::sync::Arc::clone(&engine);
            async move { shutdown(&engine).await }
        });
        // Final shutdown waits for the lanes' actors; the cancellation then
        // decides its close and commits.
        until(|| acked(&points, "core.lane.drain_wait", 1)).await;
        engine.faults.release.notify_one();
        dispatcher.await.unwrap();
        release_point(&points, "core.lane.drain_wait", 1);
        let report = shutting.await.unwrap();
        assert!(!report.is_clean(), "{report:?}");
        let snapshot = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot.closed, "the session stays open for restart");
        release_point(&points, "core.lane.dispose", 1);
        until_denials(
            &engine,
            &session,
            &[
                (json!("one"), Value::Null, json!(false)),
                (json!("two"), Value::Null, json!(false)),
            ],
        )
        .await;
    });
}

/// Critical r1 #1 (runtime §8): a producer that keeps the session channel
/// non-empty holds neither the turn's start nor its end. The pre-turn
/// drain takes only what the channel held when the turn was handed over,
/// and the final drain only what it held when the driver returned; later
/// items are the running turn's, or the lane's between turns.
#[test]
fn a_never_empty_channel_holds_neither_the_turn_nor_its_end() {
    let Some(root) = child("a_never_empty_channel_holds_neither_the_turn_nor_its_end") else {
        return;
    };
    run(async {
        use via_adapters::{Observation, Prepared, ProgressMarks, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let (sender, receiver) = tokio::sync::mpsc::channel(1024);
        // Each time it runs, the producer fills the channel to the brim.
        let producer = tokio::spawn(async move {
            let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1 << 20));
            let item = || {
                let permit = std::sync::Arc::clone(&budget)
                    .try_acquire_many_owned(10)
                    .unwrap();
                let item = via_adapters::ObservationItem {
                    at: tokio::time::Instant::now(),
                    vendor_turn: None,
                    observation: Observation::Progress(ProgressMarks {
                        model: true,
                        ..ProgressMarks::default()
                    }),
                };
                via_adapters::Admitted { item, permit }
            };
            loop {
                let Ok(slot) = sender.reserve().await else {
                    break;
                };
                slot.send(item());
                while let Ok(slot) = sender.try_reserve() {
                    slot.send(item());
                }
            }
        });
        let mut inbox = super::lane::Inbox::of(receiver);
        // The channel is full before the turn is handed over.
        until(|| inbox.len() == 1024).await;
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.execute_turn(
                (&slot, &claim),
                (&mut record, &effective),
                (orders, &mut inbox),
                (spec, cx),
            ),
        )
        .await
        .expect("the turn started and its end was reached");
        drop(inbox);
        producer.await.unwrap();
    });
}

/// Critical r1 #7 (Task 4 design §2.6, C2 §2): only the running turn's own
/// meaningful progress resets its idle deadline. Progress of an earlier
/// turn (late), of an expired vendor turn, or of a genuinely unseen one
/// (session-level) does not; the turn's own, and its acceptance, do.
#[test]
fn only_the_running_turns_progress_resets_its_idle_deadline() {
    let Some(root) = child("only_the_running_turns_progress_resets_its_idle_deadline") else {
        return;
    };
    run(async {
        use via_adapters::{Observation, ProgressMarks};
        let engine = open(&root);
        let (_session, _slot, lane, _record, _effective, _orders) =
            running_turn_2(&engine, &root).await;
        let item = |vendor_turn: Option<&str>, observation| via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: vendor_turn
                .map(|turn| via_adapters::VendorTurnId::try_from(turn.to_owned()).unwrap()),
            observation,
        };
        let tool = || {
            Observation::Progress(ProgressMarks {
                tools_started: vec![("t".to_owned(), "bash".to_owned())],
                ..ProgressMarks::default()
            })
        };
        let resets = |vendor_turn| {
            super::drive::current_progress(&lane, turn(2), &item(vendor_turn, tool()))
        };
        assert!(!resets(Some("fake-turn-1")), "late");
        assert!(!resets(Some("gone")), "expired");
        assert!(!resets(Some("unseen")), "session-level");
        assert!(resets(Some("fake-turn-2")), "the running turn's");
        assert!(resets(None), "the running turn's, naming none");
        let accepted = Observation::Accepted(via_adapters::observation::Acceptance {
            correlation: via_adapters::AcceptanceToken::FIRST,
            vendor_turn_id: None,
            instance: None,
        });
        assert!(super::drive::current_progress(
            &lane,
            turn(2),
            &item(Some("next"), accepted)
        ));
    });
}

/// Critical r1 #5 (C2 §2: ownership is scoped per connection generation):
/// a turn that opens a new connection generation (`NeedsConnection`) may
/// take a vendor turn ID an earlier generation mapped or tombstoned: the
/// new generation's acceptance of a tombstoned ID is the turn's, with no
/// protocol stop. Until then the older ID keeps its late attribution (AD4).
#[test]
fn a_new_connection_generation_starts_with_no_old_ownership() {
    let Some(root) = child("a_new_connection_generation_starts_with_no_old_ownership") else {
        return;
    };
    run(async {
        use via_adapters::{Prepared, TurnActivity, TurnCx, TurnSpec};
        let engine = open(&root);
        let (_session, slot, lane, mut record, effective, orders) =
            running_turn_2_with(&engine, &root, false).await;
        let probe = orders.clone();
        let now = tokio::time::Instant::now();
        let (_stop, stop) = tokio::sync::watch::channel(None);
        let (_force, force) = tokio::sync::watch::channel(None);
        let cx = TurnCx {
            turn: turn(2),
            prepared: Prepared::NeedsConnection,
            capacity: None,
            activity: TurnActivity::new(now),
            wall: Deadline::at(now + Duration::from_secs(60)),
            tool_grace: Duration::from_secs(60),
            stop,
            force,
            stop_ack: via_adapters::StopAck::new(),
        };
        let spec = TurnSpec {
            prompt: "p".to_owned(),
            ..TurnSpec::default()
        };
        let (_sender, receiver) = tokio::sync::mpsc::channel(4);
        let mut inbox = super::lane::Inbox::of(receiver);
        engine
            .execute_turn(
                (&slot, &lane),
                (&mut record, &effective),
                (orders.clone(), &mut inbox),
                (spec, cx),
            )
            .await;
        assert_eq!(
            lane.attribute(Some("gone"), Some(turn(2))),
            super::lane::Attribution::Expired,
            "the older generation's tombstone"
        );
        let accepted = via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(via_adapters::VendorTurnId::try_from("gone".to_owned()).unwrap()),
            observation: via_adapters::Observation::Accepted(
                via_adapters::observation::Acceptance {
                    correlation: via_adapters::AcceptanceToken::FIRST,
                    vendor_turn_id: None,
                    instance: None,
                },
            ),
        };
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                vec![accepted],
            )
            .await;
        assert!(record.accepted.is_some(), "the new generation's acceptance");
        assert!(probe.borrow().is_none(), "no protocol stop");
    });
}

/// Critical r1 #6 (C2 §4.1: exhaustion escalates to connection failure):
/// an acceptance whose mapping finds every tombstone of the generation
/// taken is the turn's, but the lane overflowed, and the running turn is
/// stopped at once, not when its vendor next reports or its deadline
/// passes; its terminal reads `overflow`.
#[test]
fn tombstone_exhaustion_stops_the_running_turn_at_once() {
    let Some(root) = child("tombstone_exhaustion_stops_the_running_turn_at_once") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (_session, slot, lane, mut record, effective, orders) =
            running_turn_2_with(&engine, &root, false).await;
        let probe = orders.clone();
        // The helper left every mapping and one tombstone taken.
        for filler in 1..super::lane::TOMBSTONES {
            lane.map_vendor_turn(&format!("exhaust-{filler}"), turn(1));
        }
        assert!(!lane.failed(), "the bound itself is not exhausted");
        let accepted = via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: Some(via_adapters::VendorTurnId::try_from("fresh".to_owned()).unwrap()),
            observation: via_adapters::Observation::Accepted(
                via_adapters::observation::Acceptance {
                    correlation: via_adapters::AcceptanceToken::FIRST,
                    vendor_turn_id: None,
                    instance: None,
                },
            ),
        };
        engine
            .drain_queued(
                (&slot, Some(&*lane)),
                &mut record,
                &effective,
                orders,
                vec![accepted],
            )
            .await;
        assert!(record.accepted.is_some(), "the acceptance is the turn's");
        let cause = probe.borrow().as_ref().map(|order| order.cause);
        assert!(cause.is_some(), "the running turn is stopped at once");
        assert!(record.vendor.overflowed, "its terminal reads overflow");
    });
}

/// Critical r1 #10 (C2 reserves no vendor turn ID prefix): the Store keeps
/// an acceptance's correlation tagged, so a vendor turn ID that reads like
/// the synthetic token form, `token:1`, is still the vendor's after a
/// restart: the recovered envelope names it.
#[test]
fn a_token_like_vendor_turn_id_survives_a_restart() {
    let Some(root) = child("a_token_like_vendor_turn_id_survives_a_restart") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let (session, slot, lane, mut record, effective, orders) =
                running_turn_2_with(&earlier, &root, false).await;
            let vendor_turn =
                || via_adapters::VendorTurnId::try_from("token:1".to_owned()).unwrap();
            let accepted = via_adapters::ObservationItem {
                at: tokio::time::Instant::now(),
                vendor_turn: Some(vendor_turn()),
                observation: via_adapters::Observation::Accepted(
                    via_adapters::observation::Acceptance {
                        correlation: via_adapters::AcceptanceToken::FIRST,
                        vendor_turn_id: Some(vendor_turn()),
                        instance: None,
                    },
                ),
            };
            earlier
                .drain_queued(
                    (&slot, Some(&*lane)),
                    &mut record,
                    &effective,
                    orders,
                    vec![accepted],
                )
                .await;
            assert!(record.accepted.is_some(), "turn 2 accepted");
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        let envelope = engine.result(&format!("{session}/2")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        assert_eq!(envelope["vendor"]["turn_id"], "token:1", "{envelope}");
    });
}

/// Critical r1 #11 (C1 §5: the envelope's transcript matches `logs`): a
/// turn recovered after its session's identity was committed carries the
/// stored vendor session ID and transcript hint, as `logs` reports them;
/// no measurement is invented.
#[test]
fn a_recovered_envelope_keeps_the_stored_identity() {
    let Some(root) = child("a_recovered_envelope_keeps_the_stored_identity") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            earlier
                .store
                .commit_identity(via_store::SessionEventRecord {
                    session_id: session.clone(),
                    event: Some(
                        Event {
                            seq: 2,
                            session_id: &session,
                            turn: None,
                            late: false,
                            at: &rfc3339(std::time::SystemTime::now()),
                            body: EventBody::SessionOpened {
                                route: "fake".to_owned(),
                                vendor_session_id: "vs-1".to_owned(),
                                vendor_version: None,
                            },
                        }
                        .to_value()
                        .unwrap(),
                    ),
                    identity: Some(via_store::SessionIdentity {
                        vendor_session_id: "vs-1".to_owned(),
                        transcript: Some("/t/vs-1.jsonl".to_owned()),
                    }),
                    steer: None,
                })
                .await
                .unwrap();
            let submitted = Event {
                seq: 3,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &rfc3339(std::time::SystemTime::now()),
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        let envelope = engine.result(&format!("{session}/1")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        let params = serde_json::from_value(json!({"turn": format!("{session}/1")})).unwrap();
        let logs = engine.logs(params).await.unwrap();
        assert_eq!(logs["vendor_session_id"], "vs-1", "{logs}");
        assert_eq!(
            (
                &envelope["vendor_session_id"],
                &envelope["evidence"]["transcript"]
            ),
            (&logs["vendor_session_id"], &logs["transcript"]),
            "{envelope}"
        );
        assert!(envelope["usage"]["total_tokens"].is_null(), "{envelope}");
        assert!(envelope["duration_ms"].is_null(), "{envelope}");
    });
}

/// Sol r2 #6 (C1 §3.7): a turn accepted on a tested instance keeps that
/// instance's version across a restart: its recovered envelope reports the
/// recorded `vendor_version` and `tested`, with no untested warning.
#[test]
fn a_recovered_envelope_keeps_the_turns_instance() {
    let Some(root) = child("a_recovered_envelope_keeps_the_turns_instance") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            let at = rfc3339(std::time::SystemTime::now());
            let submitted = Event {
                seq: 2,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &at,
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            let started = Event {
                seq: 3,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &at,
                body: EventBody::TurnStarted {
                    effective: json!({}),
                },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_acceptance(via_store::AcceptanceRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    correlation: "t:vt-1".to_owned(),
                    event: started,
                    adapter_version: None,
                    instance: Some(via_store::InstanceRecord {
                        vendor_version: Some("1.0".to_owned()),
                        tested: true,
                    }),
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = engine.result(&format!("{session}/1")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        assert_eq!(
            (&envelope["vendor_version"], &envelope["version_status"]),
            (&json!("1.0"), &json!("tested")),
            "{envelope}"
        );
        assert!(
            !envelope["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| warning["code"] == "vendor_version_untested"),
            "{envelope}"
        );
    });
}

/// Slice A critical review #1 (C2 §4, C1 §5): a turn whose own adapter
/// warning of C1's closed list committed before the daemon crashed, ahead
/// of its `turn.ended`, keeps that code on its recovered envelope, once,
/// with VIA's message and the event's data. A code outside the list, a
/// Core-owned code, a late warning and another turn's warning stay events
/// only (slice A critical r2, minor).
#[test]
fn a_recovered_envelope_keeps_the_turns_closed_list_warnings() {
    let Some(root) = child("a_recovered_envelope_keeps_the_turns_closed_list_warnings") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            // Turn 2, queued behind turn 1: the other turn of a warning.
            resume(&earlier, &session, None).await;
            let at = rfc3339(std::time::SystemTime::now());
            let submitted = Event {
                seq: 3,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &at,
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            // (code, data, the event's turn, late)
            let warnings = [
                ("credential_state_unchecked", None, 1, false),
                (
                    "credential_state_unchecked",
                    Some(json!({"second": true})),
                    1,
                    false,
                ),
                ("vendor_specific", None, 1, false),
                ("deprecated", Some(json!({"k": "v"})), 1, false),
                // Core raises this one itself, never from an adapter.
                ("observations_lost", None, 1, false),
                // Closed-list codes, but late or another turn's.
                ("structured_output_missing", None, 1, true),
                ("instructions_partial", None, 2, false),
            ];
            for (seq, (code, data, owner, late)) in (4..).zip(warnings) {
                let event = Event {
                    seq,
                    session_id: &session,
                    turn: Some(owner),
                    late,
                    at: &at,
                    body: EventBody::warning(code, "the vendor's own words", data),
                }
                .to_value()
                .unwrap();
                earlier
                    .store
                    .commit_event(via_store::EventRecord {
                        session_id: session.clone(),
                        turn: turn(1),
                        event,
                        steer: None,
                    })
                    .await
                    .unwrap();
            }
            session
        };
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = engine.result(&format!("{session}/1")).await.unwrap();
        let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        let adapter: Vec<&Value> = envelope["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|warning| {
                warning["code"] != "vendor_version_untested"
                    && warning["code"] != "cancel_cleanup_uncertain"
            })
            .collect();
        let codes: Vec<&Value> = adapter.iter().map(|warning| &warning["code"]).collect();
        assert_eq!(
            codes,
            [&json!("credential_state_unchecked"), &json!("deprecated")],
            "{envelope}"
        );
        assert!(
            adapter[0].get("data").is_none(),
            "the first one's: {envelope}"
        );
        assert_eq!(adapter[1]["data"], json!({"k": "v"}), "{envelope}");
        for warning in &adapter {
            assert_ne!(warning["message"], "the vendor's own words", "{envelope}");
        }
    });
}

/// Critical r1 #2 (runtime §8: one owner of a session's sequence): a
/// session whose recovery resumes its driver gets its lane only after
/// recovery committed that session's writes. A durable observation the
/// resumed driver delivers while recovery holds its history read is not
/// committed under recovery's sequence: recovery succeeds, and the
/// observation commits afterwards.
#[test]
fn a_resumed_session_has_one_sequence_owner_during_recovery() {
    let Some(root) = child("a_resumed_session_has_one_sequence_owner_during_recovery") else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            let submitted = Event {
                seq: 2,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &rfc3339(std::time::SystemTime::now()),
                body: EventBody::TurnSubmitted { attempt: 1 },
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_submission(SubmissionRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event: submitted,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        let (driver, _, _) = open_test_driver(&engine, &root, &session).await;
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        *super::lock(&engine.faults.resume) = Some((driver, receiver));
        engine
            .faults
            .hold_after_history
            .store(true, Ordering::Release);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let between = [(json!("between"), Value::Null, json!(false))];
        let (recovered, ()) = tokio::join!(engine.recover(), async {
            engine.faults.granted.notified().await;
            send_held(&sender, &budget, None, denied("between")).await;
            if super::lock(&engine.lanes).contains_key(&session) {
                // A lane serving during recovery commits it at once.
                until_denials(&engine, &session, &between).await;
            }
            engine.faults.release.notify_one();
        });
        assert_eq!(recovered, Ok(1), "recovery owns the session's sequence");
        // Committed once the lane is the session's.
        until_denials(&engine, &session, &between).await;
        until(|| budget.available_permits() == 1_000).await;
    });
}

/// Critical r1 #3 (design §6.8 step 3: the lane drain barrier): the
/// restart handoff closes a durably `closing` session's lane and waits for
/// its end, by the close allowance, before `Closed`. A lane whose drain
/// has not finished by then leaves the session `closing`, so the durable
/// observation it still holds commits afterwards.
#[cfg(feature = "test-failpoints")]
#[test]
fn an_undrained_lane_keeps_a_restart_closing_session_open() {
    let Some(root) = child("an_undrained_lane_keeps_a_restart_closing_session_open") else {
        return;
    };
    let points = pause_first(&root, "core.lane.dispose");
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            earlier
                .store
                .commit_closing(via_store::ClosingRecord {
                    session_id: session.clone(),
                    operation: None,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        // The session's resumed lane holds a durable observation.
        let (_lane, sender) = adopt_test_lane(&engine, &root, &session).await;
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        send_held(&sender, &budget, None, denied("held")).await;
        until(|| acked(&points, "core.lane.dispose", 1)).await;
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(handoff.closed, 0, "{handoff:?}");
        let snapshot = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap();
        assert!(
            snapshot.closing && !snapshot.closed,
            "the session stays closing"
        );
        release_point(&points, "core.lane.dispose", 1);
        until_denials(
            &engine,
            &session,
            &[(json!("held"), Value::Null, json!(false))],
        )
        .await;
    });
}

/// The lanes registered and the tasks on the daemon's tracker (each
/// lane's actor and journal consumer, and its driver's owned tasks).
fn lane_census(engine: &Engine) -> (usize, usize) {
    (super::lock(&engine.lanes).len(), engine.tracker.len())
}

/// Critical r1b #8 (runtime §8 idle session lanes, C2 §3 idle lanes):
/// sessions run one after another to the end of their turns keep at most
/// `IDLE_LANES` lanes registered and their actors live. Here each turn
/// fails at launch (no anchor), which retires its lane: a lane that ended
/// leaves the registry too, and the latest session's stays. Live idle
/// lanes past the bound are `a_claimed_or_queued_lane_is_never_taken_past_the_bound`'s
/// and `conformance_core.rs`'s.
#[test]
fn sequential_sessions_keep_the_idle_lanes_bounded() {
    use super::lane::IDLE_LANES;
    let Some(root) = child("sequential_sessions_keep_the_idle_lanes_bounded") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut sessions = Vec::new();
        for _ in 0..IDLE_LANES + 8 {
            let session = new_session(&engine).await;
            dispatch(&engine, &session).await;
            sessions.push(session);
        }
        let census = || lane_census(&engine);
        let bounded = tokio::time::timeout(Duration::from_secs(10), async {
            while census().0 > IDLE_LANES || census().1 > 2 * IDLE_LANES {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(
            bounded.is_ok(),
            "{} sessions leave (lanes, tracked tasks) {:?} past the bound {IDLE_LANES}",
            sessions.len(),
            census()
        );
        let lanes = super::lock(&engine.lanes);
        assert!(!lanes.contains_key(&sessions[0]), "the least recently used");
        assert!(lanes.contains_key(sessions.last().unwrap()), "the latest");
    });
}

/// Critical r1b #8 (C2 §3 idle lanes): a lane that is claimed, or whose
/// session has a turn queued, is never taken past the bound; the least
/// recently used idle one is, through its actor's live close: its driver
/// closed, its end published and the registry left.
#[test]
fn a_claimed_or_queued_lane_is_never_taken_past_the_bound() {
    use super::lane::IDLE_LANES;
    let Some(root) = child("a_claimed_or_queued_lane_is_never_taken_past_the_bound") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (_claimed_session, claimed, _sender) = idle_session_with_lane(&engine, &root).await;
        let claim = claimed.claim().expect("an open lane is claimed");
        // A queued turn, its dispatcher not run.
        let queued_session = new_session(&engine).await;
        let (queued, _queued_sender) = adopt_test_lane(&engine, &root, &queued_session).await;
        let mut idle = Vec::new();
        for _ in 0..=IDLE_LANES {
            let (session, lane, sender) = idle_session_with_lane(&engine, &root).await;
            idle.push((session, lane, sender));
        }
        // The bound's one more took the oldest idle lane.
        tokio::time::timeout(Duration::from_secs(10), idle[0].1.retired())
            .await
            .expect("the oldest idle lane ends");
        until(|| !super::lock(&engine.lanes).contains_key(&idle[0].0)).await;
        assert!(!claimed.failed(), "a claimed lane is kept");
        assert!(!queued.failed(), "a queued session's lane is kept");
        for (_, lane, _) in &idle[1..] {
            assert!(!lane.failed(), "within the bound");
        }
        drop(claim);
    });
}

/// One admitted denial `target` naming no vendor turn, on `budget`.
#[cfg(feature = "test-failpoints")]
fn admitted_denial(
    budget: &std::sync::Arc<tokio::sync::Semaphore>,
    target: &str,
) -> via_adapters::Admitted {
    via_adapters::Admitted {
        item: via_adapters::ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: None,
            observation: denied(target),
        },
        permit: std::sync::Arc::clone(budget)
            .try_acquire_many_owned(10)
            .unwrap(),
    }
}

/// A turn context for turn 2, opening a connection, with a 60 s wall.
#[cfg(feature = "test-failpoints")]
fn turn_2_cx() -> (via_adapters::TurnSpec, via_adapters::TurnCx) {
    use via_adapters::{Prepared, TurnActivity, TurnCx, TurnSpec};
    let now = tokio::time::Instant::now();
    let (_stop, stop) = tokio::sync::watch::channel(None);
    let (_force, force) = tokio::sync::watch::channel(None);
    let cx = TurnCx {
        turn: turn(2),
        prepared: Prepared::NeedsConnection,
        capacity: None,
        activity: TurnActivity::new(now),
        wall: Deadline::at(now + Duration::from_secs(60)),
        tool_grace: Duration::from_secs(60),
        stop,
        force,
        stop_ack: via_adapters::StopAck::new(),
    };
    let spec = TurnSpec {
        prompt: "p".to_owned(),
        ..TurnSpec::default()
    };
    (spec, cx)
}

/// Critical r2 F2 (critical r1 #1: the final drain is what the driver
/// delivered by its return): the driver's turn returns while Core is held
/// in an observation's commit, and another item is admitted after. The
/// final drain's watermark is captured with the driver's result, at its
/// first `Ready`, so that item is left for the lane between turns.
#[cfg(feature = "test-failpoints")]
#[test]
fn an_item_admitted_after_the_driver_returned_is_left_for_the_lane() {
    let Some(root) = child("an_item_admitted_after_the_driver_returned_is_left_for_the_lane")
    else {
        return;
    };
    let (intent, pause, returned) = (
        "store.journal.anchor_intent",
        "core.observations.pause",
        "core.run.returned",
    );
    let points = count_points(&root, &[intent, pause, returned]);
    run(async {
        let engine = open(&root);
        let (session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let held_item = arm_next_with(&points, pause, &json!({"action":"pause"}));
        let returned_at = arm_next_with(&points, returned, &json!({"action":"delay","value":0}));
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let ((), ()) = tokio::join!(
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                    ),
                )
                .await
                .expect("the turn ends");
            },
            async {
                until(|| acked(&points, intent, held_launch)).await;
                sender
                    .send(admitted_denial(&budget, "first"))
                    .await
                    .unwrap();
                until(|| acked(&points, pause, held_item)).await;
                release_point(&points, intent, held_launch);
                until(|| acked(&points, returned, returned_at)).await;
                sender
                    .send(admitted_denial(&budget, "after"))
                    .await
                    .unwrap();
                release_point(&points, pause, held_item);
            }
        );
        assert_eq!(
            inbox.len(),
            1,
            "the item admitted after the return is not the final drain's"
        );
        assert_eq!(denied_targets(&engine, &session).await, ["first"]);
    });
}

/// Critical r2 F1 (Task 4 design §5, runtime §8): the turn's own progress
/// decoded before its idle deadline is reconciled before the deadline
/// expires, by the observation's own `at`, even when Core reads it only
/// after the deadline passed. Core is held in another item's commit
/// across the deadline while that progress waits in the channel; once
/// released, the progress moves the deadline and the turn does not
/// expire.
#[cfg(feature = "test-failpoints")]
#[test]
fn timely_progress_read_after_the_idle_deadline_keeps_the_turn() {
    let Some(root) = child("timely_progress_read_after_the_idle_deadline_keeps_the_turn") else {
        return;
    };
    let (intent, pause) = ("store.journal.anchor_intent", "core.observations.pause");
    let points = count_points(&root, &[intent, pause]);
    run(async {
        use via_adapters::{Observation, ProgressMarks};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let probe = orders.clone();
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let held_item = arm_next_with(&points, pause, &json!({"action":"pause"}));
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let idle = Duration::from_millis(1_000);
        let start = tokio::time::Instant::now();
        let ((), ()) = tokio::join!(
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn_idle(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                        Some(idle),
                    ),
                )
                .await
                .expect("the turn ends");
            },
            async {
                until(|| acked(&points, intent, held_launch)).await;
                // A final text piece: its handling writes nothing.
                let held = via_adapters::Admitted {
                    item: via_adapters::ObservationItem {
                        at: tokio::time::Instant::now(),
                        vendor_turn: None,
                        observation: Observation::FinalText("t".to_owned()),
                    },
                    permit: std::sync::Arc::clone(&budget)
                        .try_acquire_many_owned(10)
                        .unwrap(),
                };
                sender.send(held).await.unwrap();
                until(|| acked(&points, pause, held_item)).await;
                // The turn's own progress, decoded well before the deadline.
                tokio::time::sleep_until(start + idle * 6 / 10).await;
                let progress = via_adapters::Admitted {
                    item: via_adapters::ObservationItem {
                        at: tokio::time::Instant::now(),
                        vendor_turn: None,
                        observation: Observation::Progress(ProgressMarks {
                            model: true,
                            ..ProgressMarks::default()
                        }),
                    },
                    permit: std::sync::Arc::clone(&budget)
                        .try_acquire_many_owned(10)
                        .unwrap(),
                };
                sender.send(progress).await.unwrap();
                // Core is held past the deadline.
                tokio::time::sleep_until(start + idle * 12 / 10).await;
                release_point(&points, pause, held_item);
                // Both items handled, or the deadline expired.
                until(|| budget.available_permits() == 1_000 || probe.borrow().is_some()).await;
                release_point(&points, intent, held_launch);
            }
        );
        assert!(
            probe.borrow().is_none(),
            "the idle deadline expired: {:?}",
            probe.borrow().as_ref().map(|order| order.cause)
        );
    });
}

/// Bead via-mnx (runtime §8, C2 §4): the turn's progress moves its idle
/// deadline by the progress's own decode time, even when the session
/// channel admits an item another producer stamped later ahead of it (a
/// retirement's, beside a pinned next turn); the channel never rewrites
/// `at`. The progress decoded at 0.0
/// is read after an item stamped at 0.8, both before the deadline at 1.0;
/// the deadline moves to 1.0 + ε, not to 1.8, so the turn expires by 1.5.
#[cfg(feature = "test-failpoints")]
#[test]
fn progress_admitted_behind_a_later_stamp_keeps_its_decode_time() {
    let Some(root) = child("progress_admitted_behind_a_later_stamp_keeps_its_decode_time") else {
        return;
    };
    let intent = "store.journal.anchor_intent";
    let points = count_points(&root, &[intent]);
    run(async {
        use via_adapters::{Observation, ObservationItem, ProgressMarks};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let probe = orders.clone();
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let (sink, receiver) =
            via_adapters::observation_channel_in(&via_adapters::ObservationBudget::new());
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let idle = Duration::from_millis(1_000);
        let stall = Duration::from_secs(10);
        let start = tokio::time::Instant::now();
        let at = |tenths: u32| start + idle * tenths / 10;
        let (expired, ()) = tokio::join!(
            async {
                until(|| acked(&points, intent, held_launch)).await;
                // The turn's own progress, decoded now; its sender is slow.
                let progress = ObservationItem {
                    at: tokio::time::Instant::now(),
                    vendor_turn: None,
                    observation: Observation::Progress(ProgressMarks {
                        model: true,
                        ..ProgressMarks::default()
                    }),
                };
                tokio::time::sleep_until(at(8)).await;
                // Another producer's item, stamped at 0.8, is admitted first.
                let other = ObservationItem {
                    at: tokio::time::Instant::now(),
                    vendor_turn: None,
                    observation: Observation::FinalText("t".to_owned()),
                };
                assert!(sink.clone().deliver(other, stall).await);
                assert!(sink.deliver(progress, stall).await);
                tokio::time::sleep_until(at(15)).await;
                let expired = probe.borrow().as_ref().map(|order| order.cause);
                release_point(&points, intent, held_launch);
                expired
            },
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn_idle(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                        Some(idle),
                    ),
                )
                .await
                .expect("the turn ends");
            }
        );
        assert!(
            matches!(expired, Some(via_adapters::StopCause::IdleDeadline)),
            "the idle deadline did not expire by its decode time: {expired:?}"
        );
    });
}

/// Bead via-mnx (C2 §4, runtime §8): concurrent producers' items may be
/// admitted out of `at` order. The turn's progress decoded at 0.6 moves
/// the idle deadline to 1.6; progress decoded at 0.2, admitted after it,
/// leaves it there: the turn is live at 1.4 and expired by 2.0.
#[cfg(feature = "test-failpoints")]
#[test]
fn older_progress_admitted_after_newer_leaves_the_idle_deadline() {
    let Some(root) = child("older_progress_admitted_after_newer_leaves_the_idle_deadline") else {
        return;
    };
    let intent = "store.journal.anchor_intent";
    let points = count_points(&root, &[intent]);
    run(async {
        use via_adapters::{Observation, ObservationItem, ProgressMarks};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let probe = orders.clone();
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let (sink, receiver) =
            via_adapters::observation_channel_in(&via_adapters::ObservationBudget::new());
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let idle = Duration::from_millis(1_000);
        let stall = Duration::from_secs(10);
        let start = tokio::time::Instant::now();
        let at = |tenths: u32| start + idle * tenths / 10;
        let progress = || ObservationItem {
            at: tokio::time::Instant::now(),
            vendor_turn: None,
            observation: Observation::Progress(ProgressMarks {
                model: true,
                ..ProgressMarks::default()
            }),
        };
        let ((live, expired), ()) = tokio::join!(
            async {
                until(|| acked(&points, intent, held_launch)).await;
                tokio::time::sleep_until(at(2)).await;
                let older = progress();
                tokio::time::sleep_until(at(6)).await;
                assert!(sink.clone().deliver(progress(), stall).await);
                assert!(sink.deliver(older, stall).await);
                tokio::time::sleep_until(at(14)).await;
                let live = probe.borrow().is_none();
                tokio::time::sleep_until(at(20)).await;
                let expired = probe.borrow().as_ref().map(|order| order.cause);
                release_point(&points, intent, held_launch);
                (live, expired)
            },
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn_idle(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                        Some(idle),
                    ),
                )
                .await
                .expect("the turn ends");
            }
        );
        assert!(live, "the older progress moved the idle deadline back");
        assert!(
            matches!(expired, Some(via_adapters::StopCause::IdleDeadline)),
            "the idle deadline moved past the newer progress's: {expired:?}"
        );
    });
}

/// Bead via-mnx r3 (C2 §4, runtime §8): concurrent producers' items may
/// be admitted out of `at` order, so an item decoded after the deadline
/// at the head of the channel does not prove the turn idle. Core is held
/// across the deadline (1.0) while another producer's item stamped 1.1
/// is queued ahead of the turn's progress decoded at 0.8; once released,
/// that progress moves the deadline to 1.8 before any idle order.
#[cfg(feature = "test-failpoints")]
#[test]
fn timely_progress_behind_a_late_stamp_keeps_the_turn() {
    let Some(root) = child("timely_progress_behind_a_late_stamp_keeps_the_turn") else {
        return;
    };
    let (intent, pause) = ("store.journal.anchor_intent", "core.observations.pause");
    let points = count_points(&root, &[intent, pause]);
    run(async {
        use via_adapters::{Observation, ProgressMarks};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let probe = orders.clone();
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let held_item = arm_next_with(&points, pause, &json!({"action":"pause"}));
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let idle = Duration::from_millis(1_000);
        let start = tokio::time::Instant::now();
        let at = |tenths: u32| start + idle * tenths / 10;
        let admitted = |observation: Observation| via_adapters::Admitted {
            item: via_adapters::ObservationItem {
                at: tokio::time::Instant::now(),
                vendor_turn: None,
                observation,
            },
            permit: std::sync::Arc::clone(&budget)
                .try_acquire_many_owned(10)
                .unwrap(),
        };
        let (live, ()) = tokio::join!(
            async {
                until(|| acked(&points, intent, held_launch)).await;
                // A final text piece holds Core across the deadline.
                sender
                    .send(admitted(Observation::FinalText("a".to_owned())))
                    .await
                    .unwrap();
                until(|| acked(&points, pause, held_item)).await;
                // The turn's progress, decoded at 0.8; its sender is slow.
                tokio::time::sleep_until(at(8)).await;
                let progress = admitted(Observation::Progress(ProgressMarks {
                    model: true,
                    ..ProgressMarks::default()
                }));
                // Another producer's item, stamped at 1.1, is admitted first.
                tokio::time::sleep_until(at(11)).await;
                sender
                    .send(admitted(Observation::FinalText("r".to_owned())))
                    .await
                    .unwrap();
                sender.send(progress).await.unwrap();
                tokio::time::sleep_until(at(12)).await;
                release_point(&points, pause, held_item);
                tokio::time::sleep_until(at(15)).await;
                let live = probe.borrow().as_ref().map(|order| order.cause);
                release_point(&points, intent, held_launch);
                live
            },
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn_idle(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                        Some(idle),
                    ),
                )
                .await
                .expect("the turn ends");
            }
        );
        assert!(live.is_none(), "the idle deadline expired: {live:?}");
    });
}

/// Critical r3 #1 (Task 4 design §5, runtime §8): idle expiry is decided
/// at the item frontier. Reconciliation at the fired deadline is itself
/// held in an item's handling while more of the turn's progress, decoded
/// before the moved deadline, is admitted; that progress is handled in
/// order and moves the deadline again, so the turn does not expire at the
/// deadline the first reconciled items gave.
#[cfg(feature = "test-failpoints")]
#[test]
fn progress_admitted_while_reconciliation_commits_keeps_the_turn() {
    let Some(root) = child("progress_admitted_while_reconciliation_commits_keeps_the_turn") else {
        return;
    };
    let (intent, pause) = ("store.journal.anchor_intent", "core.observations.pause");
    let points = count_points(&root, &[intent, pause]);
    run(async {
        use via_adapters::{Observation, ProgressMarks};
        let engine = open(&root);
        let (_session, slot, claim, mut record, effective, orders) =
            running_turn_2(&engine, &root).await;
        let probe = orders.clone();
        // The turn's launch is held, so its driver has not returned.
        let held_launch = arm_next_with(&points, intent, &json!({"action":"pause"}));
        let first = arm_next_with(&points, pause, &json!({"action":"pause"}));
        let (sender, receiver) = tokio::sync::mpsc::channel(16);
        let budget = std::sync::Arc::new(tokio::sync::Semaphore::new(1_000));
        let mut inbox = super::lane::Inbox::of(receiver);
        let (spec, cx) = turn_2_cx();
        let idle = Duration::from_millis(1_000);
        let start = tokio::time::Instant::now();
        let item = |observation: Observation| via_adapters::Admitted {
            item: via_adapters::ObservationItem {
                at: tokio::time::Instant::now(),
                vendor_turn: None,
                observation,
            },
            permit: std::sync::Arc::clone(&budget)
                .try_acquire_many_owned(10)
                .unwrap(),
        };
        let progress = || {
            Observation::Progress(ProgressMarks {
                model: true,
                ..ProgressMarks::default()
            })
        };
        let at = |tenths: u32| start + idle * tenths / 10;
        let (expired, ()) = tokio::join!(
            async {
                until(|| acked(&points, intent, held_launch)).await;
                // A final text piece holds Core across the first deadline (1.0).
                sender
                    .send(item(Observation::FinalText("a".to_owned())))
                    .await
                    .unwrap();
                until(|| acked(&points, pause, first)).await;
                // Progress at 0.6 moves the deadline to 1.6; the text piece
                // after it holds reconciliation's handling.
                tokio::time::sleep_until(at(6)).await;
                sender.send(item(progress())).await.unwrap();
                sender
                    .send(item(Observation::FinalText("b".to_owned())))
                    .await
                    .unwrap();
                let reconciling = first + 2;
                let command =
                    json!({"token":FAILPOINT_TOKEN,"occurrence":reconciling,"action":"pause"});
                fs::write(points.join(format!("{pause}.json")), command.to_string()).unwrap();
                tokio::time::sleep_until(at(12)).await;
                release_point(&points, pause, first);
                until(|| acked(&points, pause, reconciling)).await;
                // Admitted while reconciliation is held: progress at 1.4
                // (before 1.6) moves the deadline to 2.4, and at 2.2 to 3.2.
                tokio::time::sleep_until(at(14)).await;
                sender.send(item(progress())).await.unwrap();
                tokio::time::sleep_until(at(22)).await;
                sender.send(item(progress())).await.unwrap();
                tokio::time::sleep_until(at(25)).await;
                release_point(&points, pause, reconciling);
                // Every item handled, or the deadline expired.
                until(|| budget.available_permits() == 1_000 || probe.borrow().is_some()).await;
                let expired = probe.borrow().as_ref().map(|order| order.cause);
                release_point(&points, intent, held_launch);
                expired
            },
            async {
                tokio::time::timeout(
                    Duration::from_secs(20),
                    engine.execute_turn_idle(
                        (&slot, &claim),
                        (&mut record, &effective),
                        (orders, &mut inbox),
                        (spec, cx),
                        Some(idle),
                    ),
                )
                .await
                .expect("the turn ends");
            }
        );
        assert!(expired.is_none(), "the idle deadline expired: {expired:?}");
    });
}

/// Critical r2 F3 (runtime §7, C2 §2 `journal_uncertain`): the driver's
/// journal report has its own consumer, apart from the lane's turn jobs.
/// Reported while a turn job runs, it latches Store failure before that
/// job ends: phase one at once, even while `admission` is held, so no new
/// receipt passes; phase two once `admission` is free.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_journal_report_latches_while_a_turn_job_runs() {
    let Some(root) = child("a_journal_report_latches_while_a_turn_job_runs") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let (_session, lane, _sender) = idle_session_with_lane(&engine, &root).await;
        let claim = lane.claim().expect("an open lane is claimed");
        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        let job = super::lane::turn_job(move |_inbox| {
            Box::pin(async move {
                let _ = finished.await;
                drop(claim);
            })
        });
        assert!(lane.hand_over(job).is_ok());
        let admission = engine.admission.lock().await;
        lane.driver.report_journal_uncertain();
        let latched = tokio::time::timeout(Duration::from_secs(5), async {
            while !engine.store_failed() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        assert!(
            latched.is_ok(),
            "phase one waits for the turn job or for admission"
        );
        drop(admission);
        until(|| engine.latch_finalized()).await;
        assert!(spawn(&engine, None).await.is_err(), "no new receipt passes");
        let _ = finish.send(());
    });
}

/// Critical r2 F7 (design §4 "Restart", O1.D9; runtime §7): the restart
/// close checks the Store-failure latch under `admission` before any
/// write of its own. A resumed lane whose driver close reports an
/// uncertain journal write fails startup, and `Closed` is not committed.
#[cfg(feature = "test-failpoints")]
#[test]
fn an_uncertain_journal_in_a_restart_close_fails_startup() {
    let Some(root) = child("an_uncertain_journal_in_a_restart_close_fails_startup") else {
        return;
    };
    let points = pause_first(&root, "core.lane.admission_close");
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            earlier
                .store
                .commit_closing(via_store::ClosingRecord {
                    session_id: session.clone(),
                    operation: None,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        let (lane, _sender) = adopt_test_lane(&engine, &root, &session).await;
        let (handoff, ()) = tokio::join!(engine.hand_off_queued(), async {
            // The driver's close is done; it reports an uncertain journal.
            until(|| acked(&points, "core.lane.admission_close", 1)).await;
            lane.driver.report_journal_uncertain();
            release_point(&points, "core.lane.admission_close", 1);
        });
        assert!(handoff.is_err(), "{handoff:?}");
        assert!(engine.store_failed());
        let snapshot = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot.closed, "Closed was committed");
    });
}

/// Critical r3 #5 (runtime §7, design §4): restart close holds `admission`
/// from its last latch check through `commit_closed`. A Store failure the
/// lane's driver reports after the first check, while the absence check
/// ran, fails startup and commits no `Closed`.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_latch_published_before_the_restart_closed_commit_fails_startup() {
    let Some(root) = child("a_latch_published_before_the_restart_closed_commit_fails_startup")
    else {
        return;
    };
    run(async {
        let session = {
            let earlier = open(&root);
            let session = new_session(&earlier).await;
            earlier
                .store
                .commit_closing(via_store::ClosingRecord {
                    session_id: session.clone(),
                    operation: None,
                })
                .await
                .unwrap();
            session
        };
        let engine = open(&root);
        engine.recover().await.unwrap();
        let (lane, _sender) = adopt_test_lane(&engine, &root, &session).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let (handoff, ()) = tokio::join!(engine.hand_off_queued(), async {
            // Past the first check and the absence check, before `Closed`.
            engine.faults.granted.notified().await;
            lane.driver.report_journal_uncertain();
            until(|| engine.store_failed()).await;
            engine.faults.release.notify_one();
        });
        assert!(handoff.is_err(), "{handoff:?}");
        let snapshot = engine
            .store
            .session_snapshot(&session)
            .await
            .unwrap()
            .unwrap();
        assert!(!snapshot.closed, "Closed was committed");
    });
}

/// Critical r2 F5 (runtime §8 idle session lanes): the bound is enforced
/// whenever a lane becomes idle, its channel drained included. Lanes past
/// the bound are adopted each holding an admitted item, so none is idle at
/// its adoption's check; once their actors drain them, with no dispatch
/// or adoption after, exactly `IDLE_LANES` idle lanes remain.
#[cfg(feature = "test-failpoints")]
#[test]
fn lanes_idle_only_by_draining_come_back_to_the_bound() {
    use super::lane::IDLE_LANES;
    let Some(root) = child("lanes_idle_only_by_draining_come_back_to_the_bound") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut opened = Vec::new();
        for _ in 0..IDLE_LANES + 2 {
            let session = new_session(&engine).await;
            dispatch(&engine, &session).await;
            let (driver, reference, route) = open_test_driver(&engine, &root, &session).await;
            opened.push((session, driver, reference, route));
        }
        let mut senders = Vec::new();
        // Adopted with no await between them: no actor drains meanwhile.
        for (session, driver, reference, route) in opened {
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            let budget = via_adapters::ObservationBudget::new();
            let item = via_adapters::Admitted {
                item: via_adapters::ObservationItem {
                    at: tokio::time::Instant::now(),
                    vendor_turn: None,
                    observation: denied("held"),
                },
                permit: budget.charge(10).unwrap(),
            };
            assert!(sender.try_send(item).is_ok());
            engine
                .adopt_lane(&session, (driver, receiver, budget), (reference, &route))
                .unwrap();
            senders.push(sender);
        }
        assert_eq!(super::lock(&engine.lanes).len(), IDLE_LANES + 2);
        let bounded = tokio::time::timeout(Duration::from_secs(10), async {
            while super::lock(&engine.lanes).len() > IDLE_LANES {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let lanes = super::lock(&engine.lanes).len();
        assert!(bounded.is_ok(), "{lanes} lanes stay registered");
        assert_eq!(lanes, IDLE_LANES, "exactly the bound remains");
        drop(senders);
    });
}

/// Critical r2b (runtime §8 idle session lanes): the bound is enforced
/// where a session's slot becomes unoccupied, not only at a claim's
/// release, an adoption or a drain. Lanes past the bound are adopted
/// while each session holds a queued turn, so none counts at its
/// adoption's check; cancelling those queued turns, with no claim, drain
/// or adoption after, leaves exactly `IDLE_LANES` idle lanes.
#[test]
fn lanes_idle_only_by_a_queued_cancel_come_back_to_the_bound() {
    use super::lane::IDLE_LANES;
    let Some(root) = child("lanes_idle_only_by_a_queued_cancel_come_back_to_the_bound") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut sessions = Vec::new();
        let mut senders = Vec::new();
        for _ in 0..IDLE_LANES + 2 {
            let session = new_session(&engine).await;
            dispatch(&engine, &session).await;
            let (driver, reference, route) = open_test_driver(&engine, &root, &session).await;
            // Queued, with no dispatcher to claim it.
            resume(&engine, &session, None).await;
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            engine
                .adopt_lane(
                    &session,
                    (driver, receiver, via_adapters::ObservationBudget::new()),
                    (reference, &route),
                )
                .unwrap();
            senders.push(sender);
            sessions.push(session);
        }
        assert_eq!(super::lock(&engine.lanes).len(), IDLE_LANES + 2);
        for session in &sessions {
            cancel(&engine, session, 2).await.unwrap();
        }
        let bounded = tokio::time::timeout(Duration::from_secs(10), async {
            while super::lock(&engine.lanes).len() > IDLE_LANES {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let lanes = super::lock(&engine.lanes).len();
        assert!(bounded.is_ok(), "{lanes} lanes stay registered");
        assert_eq!(lanes, IDLE_LANES, "exactly the bound remains");
        drop(senders);
    });
}

/// Critical r3 #2 (runtime §8 idle session lanes): a session's original
/// spawn slot enforces the bound when it empties too. With `IDLE_LANES`
/// lanes idle, a spawned session's lane is adopted while its first turn
/// is still queued in that slot, so it does not count; cancelling the turn
/// empties the spawn slot, and exactly `IDLE_LANES` idle lanes remain.
#[test]
fn a_spawn_slot_emptied_by_a_queued_cancel_comes_back_to_the_bound() {
    use super::lane::IDLE_LANES;
    let Some(root) = child("a_spawn_slot_emptied_by_a_queued_cancel_comes_back_to_the_bound")
    else {
        return;
    };
    run(async {
        let engine = open(&root);
        let mut senders = Vec::new();
        for _ in 0..IDLE_LANES {
            let session = new_session(&engine).await;
            dispatch(&engine, &session).await;
            let (driver, reference, route) = open_test_driver(&engine, &root, &session).await;
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            engine
                .adopt_lane(
                    &session,
                    (driver, receiver, via_adapters::ObservationBudget::new()),
                    (reference, &route),
                )
                .unwrap();
            senders.push(sender);
        }
        assert_eq!(super::lock(&engine.lanes).len(), IDLE_LANES);
        // Its first turn queued in the spawn slot, with no dispatcher.
        let session = new_session(&engine).await;
        let (driver, reference, route) = open_test_driver(&engine, &root, &session).await;
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        engine
            .adopt_lane(
                &session,
                (driver, receiver, via_adapters::ObservationBudget::new()),
                (reference, &route),
            )
            .unwrap();
        senders.push(sender);
        assert_eq!(super::lock(&engine.lanes).len(), IDLE_LANES + 1);
        cancel(&engine, &session, 1).await.unwrap();
        let bounded = tokio::time::timeout(Duration::from_secs(10), async {
            while super::lock(&engine.lanes).len() > IDLE_LANES {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let lanes = super::lock(&engine.lanes).len();
        assert!(bounded.is_ok(), "{lanes} lanes stay registered");
        assert_eq!(lanes, IDLE_LANES, "exactly the bound remains");
        drop(senders);
    });
}

/// Critical r3 #3 (runtime §8 session lanes): resident lanes have a fixed
/// count, lowered here to two by explicit test config. With both held, a
/// dispatch that needs a new lane waits with its turn still queued
/// (`core.dispatch.awaiting_lane`), and a cancel during that wait is
/// honoured promptly; a later one waits until a lane has ended, then
/// opens its own. The resident count never exceeds the cap.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_dispatch_past_the_resident_lanes_waits_queued() {
    use super::lane::RESIDENT_LANES;
    const CAP: usize = 2;
    let Some(root) = child("a_dispatch_past_the_resident_lanes_waits_queued") else {
        return;
    };
    let waiting = "core.dispatch.awaiting_lane";
    let points = count_points(&root, &[waiting]);
    run(async {
        use via_adapters::CloseMode;
        let engine = open(&root);
        assert_eq!(
            engine.resident.forget_permits(RESIDENT_LANES - CAP),
            RESIDENT_LANES - CAP
        );
        let resident = || CAP - engine.resident.available_permits();
        let mut senders = Vec::new();
        let mut held = Vec::new();
        for _ in 0..CAP {
            // Each lane's session keeps a turn queued, undispatched: the
            // lane is not idle, so nothing evicts it.
            let session = new_session(&engine).await;
            let (driver, reference, route) = open_test_driver(&engine, &root, &session).await;
            let (sender, receiver) = tokio::sync::mpsc::channel(4);
            engine
                .adopt_lane(
                    &session,
                    (driver, receiver, via_adapters::ObservationBudget::new()),
                    (reference, &route),
                )
                .unwrap();
            senders.push(sender);
            held.push(session);
        }
        assert_eq!(resident(), CAP);
        // A dispatch past the cap waits, its turn queued; a cancel ends it.
        let third = new_session(&engine).await;
        let first_wait = arm_next_with(&points, waiting, &json!({"action":"delay","value":0}));
        let (dispatched, cancelled) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(20), engine.dispatcher(third.clone())),
            async {
                until(|| acked(&points, waiting, first_wait) || engine.lane_census().1 > CAP).await;
                let census = engine.lane_census();
                let queued = engine
                    .slot(&third)
                    .is_some_and(|slot| slot.waiting_head(turn(1)));
                let at = tokio::time::Instant::now();
                let cancelled = cancel(&engine, &third, 1).await;
                (census, queued, cancelled, at)
            }
        );
        let (census, queued, cancelled, at) = cancelled;
        assert!(
            census.1 <= CAP,
            "{} live lanes past the cap of {CAP}",
            census.1
        );
        assert!(
            acked(&points, waiting, first_wait),
            "the dispatch did not wait"
        );
        assert!(queued, "the waiting turn left the queue");
        assert!(cancelled.is_ok(), "{cancelled:?}");
        assert!(dispatched.is_ok(), "the cancelled wait did not end");
        assert!(at.elapsed() < Duration::from_secs(2), "{:?}", at.elapsed());
        assert!(resident() <= CAP);
        // A later dispatch waits until a lane has ended, then opens its own.
        let fourth = new_session(&engine).await;
        let second_wait = arm_next_with(&points, waiting, &json!({"action":"delay","value":0}));
        let (dispatched, ()) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(20), engine.dispatcher(fourth.clone())),
            async {
                until(|| acked(&points, waiting, second_wait)).await;
                assert!(resident() <= CAP);
                let by = Deadline::at(tokio::time::Instant::now() + Duration::from_secs(3));
                let _report = engine.close_lane(&held[0], CloseMode::Force, by).await;
            }
        );
        assert!(dispatched.is_ok(), "the dispatch never opened its lane");
        let result = engine
            .result(&format!("{}/1", fourth.as_str()))
            .await
            .unwrap();
        let result: Value = serde_json::from_str(result.get()).unwrap();
        assert!(
            !result["timestamps"]["submitted_at"].is_null(),
            "the waiting turn ran: {result}"
        );
        assert!(resident() <= CAP);
        drop(senders);
    });
}

/// Critical r4 #2 (runtime §8 session lanes): capacity pressure reclaims
/// an idle lane. With the resident lanes lowered to one by explicit test
/// config and held by an idle lane, well within the idle bound, a dispatch
/// that needs a new lane retires that least recently used idle lane,
/// waits for its end and proceeds, with no external close.
#[test]
fn a_blocked_dispatch_reclaims_an_idle_lane() {
    use super::lane::RESIDENT_LANES;
    let Some(root) = child("a_blocked_dispatch_reclaims_an_idle_lane") else {
        return;
    };
    run(async {
        let engine = open(&root);
        engine.resident.forget_permits(RESIDENT_LANES - 1);
        let idle = new_session(&engine).await;
        dispatch(&engine, &idle).await;
        // The dispatch's lane, retired at its failed launch, has ended.
        until(|| engine.lane_drained(&idle)).await;
        let (driver, reference, route) = open_test_driver(&engine, &root, &idle).await;
        let (_sender, receiver) = tokio::sync::mpsc::channel(4);
        engine
            .adopt_lane(
                &idle,
                (driver, receiver, via_adapters::ObservationBudget::new()),
                (reference, &route),
            )
            .unwrap();
        assert_eq!(
            engine.resident.available_permits(),
            0,
            "the idle lane holds the one"
        );
        let next = new_session(&engine).await;
        let dispatched =
            tokio::time::timeout(Duration::from_secs(5), engine.dispatcher(next.clone())).await;
        assert!(dispatched.is_ok(), "the dispatch never got a resident lane");
        let result = engine
            .result(&format!("{}/1", next.as_str()))
            .await
            .unwrap();
        let result: Value = serde_json::from_str(result.get()).unwrap();
        assert!(
            !result["timestamps"]["submitted_at"].is_null(),
            "the waiting turn ran: {result}"
        );
        assert!(engine.lane_drained(&idle), "the idle lane was retired");
    });
}

/// The default resident-lane ceiling (runtime §8): 320 daemon-wide, above
/// the unresolved turns plus the idle lanes, and the Engine starts with
/// every one free.
#[test]
fn resident_lanes_default_to_320() {
    use super::lane::{IDLE_LANES, RESIDENT_LANES};
    let Some(root) = child("resident_lanes_default_to_320") else {
        return;
    };
    assert_eq!(RESIDENT_LANES, 320);
    const { assert!(RESIDENT_LANES > super::journal::UNRESOLVED_LIMIT + IDLE_LANES) };
    run(async {
        let engine = open(&root);
        assert_eq!(engine.resident.available_permits(), RESIDENT_LANES);
    });
}

/// Critical r2 F6 (C2 §3 idle lanes, C1 §3.6): a C1 close that arrives
/// after an eviction was chosen, before the lane's actor started its
/// driver close, replaces the eviction's mode and deadline with its own.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_close_joining_a_chosen_eviction_takes_its_mode_and_deadline() {
    let Some(root) = child("a_close_joining_a_chosen_eviction_takes_its_mode_and_deadline") else {
        return;
    };
    run(async {
        use via_adapters::CloseMode;
        let engine = open(&root);
        let (session, lane, _sender) = idle_session_with_lane(&engine, &root).await;
        let by = tokio::time::Instant::now() + Duration::from_millis(700);
        // Chosen, and the C1 close requested, before the actor runs.
        assert!(lane.begin_evict());
        let closing = engine.close_lane(&session, CloseMode::Force, Deadline::at(by));
        tokio::pin!(closing);
        tokio::select! {
            biased;
            _ = &mut closing => panic!("the close waits for the lane's end"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(lane.close_order(), Some((CloseMode::Force, by)));
        let report = tokio::time::timeout(Duration::from_secs(10), closing)
            .await
            .expect("the lane ends");
        assert!(
            report.is_some(),
            "the close that took it over owns its report"
        );
    });
}

/// Critical r2 F6, r3 #7 (C2 §3 idle lanes, C1 §3.6): a C1 close that
/// joins an eviction whose driver close already started waits for it, and
/// that driver close stays an idle-lane close with no destination: the C1
/// close gets no report (`leftovers` null).
#[cfg(feature = "test-failpoints")]
#[test]
fn a_close_joining_a_started_eviction_waits_and_owns_no_report() {
    let Some(root) = child("a_close_joining_a_started_eviction_waits_and_owns_no_report") else {
        return;
    };
    let point = "core.lane.admission_close";
    let points = count_points(&root, &[point]);
    run(async {
        use via_adapters::CloseMode;
        let engine = open(&root);
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        // The dispatch's lane, retired at its failed launch, has ended.
        until(|| engine.lane_drained(&session)).await;
        let (lane, _sender) = adopt_test_lane(&engine, &root, &session).await;
        let held = arm_next_with(&points, point, &json!({"action":"pause"}));
        assert!(lane.begin_evict());
        // The eviction's driver close is done; its drain is held.
        until(|| acked(&points, point, held)).await;
        let by = tokio::time::Instant::now() + Duration::from_secs(5);
        let (report, ()) = tokio::join!(
            engine.close_lane(&session, CloseMode::Force, Deadline::at(by)),
            async { release_point(&points, point, held) }
        );
        assert!(
            report.is_none(),
            "the joined close got the idle close's report"
        );
        assert!(
            matches!(lane.close_order(), Some((CloseMode::Graceful, _))),
            "the started close keeps its mode: {:?}",
            lane.close_order()
        );
    });
}

/// A turn's frozen values with C1's defaults and a 30 s wall budget.
fn plain_effective() -> crate::intake::Effective {
    serde_json::from_value(json!({
        "model":"fake","effort":null,"bound":null,
        "deadlines":{"wall_ms":30_000,"idle_ms":600_000},"max_steps":null
    }))
    .unwrap()
}

/// x.3.2 G8 (C2 §2 `ParamSizes`): Core fills the encoded sizes of the
/// session's instructions and the turn's schema at intake. Spawn's plan
/// and `check_turn` carry the instructions' UTF-8 bytes and the schema's
/// compact JSON bytes, and `check_turn` the `cwd` and model; a resume
/// inherits the frozen instructions and the latest schema, a set schema
/// replaces it, and a null one clears it. x.3.2 X5 (via-5lr.6):
/// `check_turn` also carries the JSON string encodings' lengths of the
/// cwd and of the turn's prompt, inline or read back from a prompt
/// file's copy, escapes included. C2 gap A1: both also carry the
/// instructions' JSON string encoding's length, quotes included.
#[cfg(feature = "test-failpoints")]
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one session's spawn and every resume form, checked in order"
)]
fn core_fills_param_sizes_on_spawn_and_resume() {
    let Some(root) = child("core_fills_param_sizes_on_spawn_and_resume") else {
        return;
    };
    let profile = json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":{"support":"native"},"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":{"support":"native"},"output_schema":{"support":"native"},
                   "effort":{"support":"unsupported","reason":"no"},
                   "max_steps":{"support":"unsupported","reason":"no"}},
        "bounds": [], "network_control": false,
        "recover": {"support":"unsupported","reason":"no"},
        "usage": {"tokens":"turn","cost":"unavailable"}
    }});
    fs::write(
        root.join("scenario.json"),
        json!({"profile":profile,"scripts":[]}).to_string(),
    )
    .unwrap();
    run(async {
        let engine = open(&root);
        // "be brief é" is 11 UTF-8 bytes, and 13 as a JSON string (A1).
        let planned = |instructions, output_schema| via_adapters::ParamSizes {
            instructions,
            instructions_json: 13,
            output_schema,
            ..via_adapters::ParamSizes::default()
        };
        // Critical r1 #1: `check_turn` also carries the session's `cwd`
        // (the daemon's here) and resolved model ("fake"), in bytes; both
        // carry the prompt's and cwd's JSON encodings (x.3.2 X5).
        let cwd = engine.cwd.to_str().unwrap();
        let sizes = |instructions, output_schema| via_adapters::ParamSizes {
            cwd: cwd.len(),
            cwd_json: serde_json::to_string(cwd).unwrap().len(),
            // "p" and "q" encode as 3 bytes.
            prompt_json: 3,
            model: 4,
            ..planned(instructions, output_schema)
        };
        // "é" is two UTF-8 bytes; the schema's compact encoding is 17.
        let instructions = "be brief é";
        let schema = json!({"type": "object"});
        let raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":HANDLE,
            "instructions":{"text":instructions},"output_schema":schema});
        let session = engine
            .spawn(
                serde_json::from_value(raw.clone()).unwrap(),
                &raw.to_string(),
            )
            .await
            .unwrap()
            .enqueued
            .unwrap()
            .0;
        let spawned = via_adapters::ParamSizes {
            cwd_json: serde_json::to_string(cwd).unwrap().len(),
            prompt_json: 3,
            ..planned(11, 17)
        };
        assert_eq!(
            engine.adapter.param_sizes_seen(),
            [spawned, sizes(11, 17)],
            "spawn's plan and check_turn"
        );
        let resume = |extra: Value| {
            let mut raw = json!({"session":session.as_str(),"handle":HANDLE,"prompt":"q"});
            raw.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            raw
        };
        for (extra, expected) in [
            (json!({}), sizes(11, 17)),
            (
                json!({"output_schema":{"type":"object","required":[]}}),
                sizes(11, 31),
            ),
            (json!({"output_schema":null}), sizes(11, 0)),
        ] {
            let raw = resume(extra.clone());
            let before = engine.adapter.param_sizes_seen().len();
            engine
                .resume(
                    serde_json::from_value(raw.clone()).unwrap(),
                    &raw.to_string(),
                )
                .await
                .unwrap();
            // The resume's `check_turn` comes first; the plan behind its
            // version warning carries neither value.
            let seen = engine.adapter.param_sizes_seen();
            assert_eq!(seen.get(before), Some(&expected), "{extra}: {seen:?}");
        }
        // "é\n\u{1}\"" encodes as 2 + 2 + 2 + 6 + 2 bytes, inline or as
        // a prompt file, and a 300 KiB inline prompt (a blob) as its
        // bytes and quotes.
        let text = "é\n\u{1}\"";
        let file = root.join("prompt.txt");
        fs::write(&file, text).unwrap();
        let long = "x".repeat(300 * 1024);
        for (member, value, expected) in [
            ("prompt", text, 14),
            ("prompt_file", file.to_str().unwrap(), 14),
            ("prompt", long.as_str(), long.len() + 2),
        ] {
            let mut raw = resume(json!({}));
            raw.as_object_mut().unwrap().remove("prompt");
            raw[member] = json!(value);
            let before = engine.adapter.param_sizes_seen().len();
            engine
                .resume(
                    serde_json::from_value(raw.clone()).unwrap(),
                    &raw.to_string(),
                )
                .await
                .unwrap();
            let seen = engine.adapter.param_sizes_seen();
            let expected = via_adapters::ParamSizes {
                prompt_json: expected,
                ..sizes(11, 0)
            };
            assert_eq!(seen.get(before), Some(&expected), "{member}: {seen:?}");
        }
    });
}

/// x.3.2 X0 item 0: every harness-process slot, held by the test.
#[cfg(feature = "test-failpoints")]
fn hold_slots(engine: &Engine) -> tokio::sync::OwnedSemaphorePermit {
    let available = u32::try_from(engine.slots.available_permits()).unwrap();
    std::sync::Arc::clone(&engine.slots)
        .try_acquire_many_owned(available)
        .unwrap()
}

/// Runs the session's dispatcher for up to 5 s: whether it returned with
/// turn `n` submitted.
#[cfg(feature = "test-failpoints")]
async fn dispatched(engine: &Engine, session: &SessionId, n: u32) -> bool {
    let returned =
        tokio::time::timeout(Duration::from_secs(5), engine.dispatcher(session.clone())).await;
    if returned.is_err() {
        return false;
    }
    let result = engine
        .result(&format!("{}/{n}", session.as_str()))
        .await
        .unwrap();
    let result: Value = serde_json::from_str(result.get()).unwrap();
    !result["timestamps"]["submitted_at"].is_null()
}

/// x.3.2 X0 item 0 (C2 §3 connection admission): a session with no lane
/// opens its driver before admission, so a `Pinned` answer, as an
/// equal-key server another session started, needs no slot: the turn
/// dispatches while every slot is held. The stand-in's pin names no live
/// connection, so the fake refuses it, launching nothing.
#[cfg(feature = "test-failpoints")]
#[test]
fn pinned_join_needs_no_slot() {
    let Some(root) = child("pinned_join_needs_no_slot") else {
        return;
    };
    run(async {
        let engine = open(&root);
        engine.adapter.stand_in().pin();
        let slots = hold_slots(&engine);
        let session = new_session(&engine).await;
        assert!(
            dispatched(&engine, &session, 1).await,
            "a pinned turn waited for a slot"
        );
        drop(slots);
        let report = shutdown(&engine).await;
        assert_eq!(report.anchors, 0, "nothing launched: {report:?}");
    });
}

/// x.3.2 X0 item 0: a turn waiting for a slot keeps its driver's
/// readiness receiver; a change re-prepares it, and `Pinned` ends the
/// wait with no slot.
#[cfg(feature = "test-failpoints")]
#[test]
fn queued_turn_reprepares_on_readiness() {
    let Some(root) = child("queued_turn_reprepares_on_readiness") else {
        return;
    };
    let point = "core.dispatch.awaiting_slot";
    let dir = count_points(&root, &[point]);
    run(async {
        let engine = open(&root);
        let stand_in = engine.adapter.stand_in();
        let slots = hold_slots(&engine);
        let session = new_session(&engine).await;
        let (submitted, ()) = tokio::join!(dispatched(&engine, &session, 1), async {
            until(|| dir.join(format!("{point}.1.refused")).exists()).await;
            stand_in.pin();
            stand_in.bump();
        });
        assert!(submitted, "the waiting turn was not re-prepared");
        drop(slots);
        let report = shutdown(&engine).await;
        assert_eq!(report.anchors, 0, "nothing launched: {report:?}");
    });
}

/// x.3.2 X0 item 0: the receiver is taken before the first `prepare()`,
/// so a server published between that `prepare()` and the slot wait's
/// registration (the test hook) is seen: with every slot held the turn
/// dispatches `Pinned`.
#[cfg(feature = "test-failpoints")]
#[test]
fn readiness_insert_between_prepare_and_wait() {
    let Some(root) = child("readiness_insert_between_prepare_and_wait") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let stand_in = engine.adapter.stand_in();
        let slots = hold_slots(&engine);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_after_prepare
            .store(true, Ordering::Release);
        let (submitted, ()) = tokio::join!(dispatched(&engine, &session, 1), async {
            engine.faults.granted.notified().await;
            stand_in.pin();
            stand_in.bump();
            engine.faults.release.notify_one();
        });
        assert!(submitted, "the publication before the wait was missed");
        drop(slots);
        let report = shutdown(&engine).await;
        assert_eq!(report.anchors, 0, "nothing launched: {report:?}");
    });
}

/// x.3.2 X0 item 0: a lane opened before admission for a turn that is
/// then not submitted (here force refuses its grant) is retired before
/// the dispatch returns; its driver did no vendor I/O, and the queued-only
/// session still closes.
#[cfg(feature = "test-failpoints")]
#[test]
fn unsubmitted_lane_is_retired() {
    let Some(root) = child("unsubmitted_lane_is_retired") else {
        return;
    };
    run(async {
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .faults
            .hold_before_grant
            .store(true, Ordering::Release);
        let ((), ()) = tokio::join!(dispatch(&engine, &session), async {
            engine.faults.grant_paused.notified().await;
            engine.request_stop(&force()).await.unwrap();
            engine.faults.grant_release.notify_one();
        });
        assert_eq!(
            engine.faults.lanes_opened.load(Ordering::Acquire),
            1,
            "the lane opened before admission"
        );
        assert_eq!(engine.lane_census().1, 0, "the unsubmitted lane is live");
        assert_eq!(
            event_types(&engine, &session).await,
            ["turn.queued", "turn.ended", "session.closed"]
        );
        let report = shutdown(&engine).await;
        assert!(report.is_clean(), "{report:?}");
    });
}

/// x.3.2 X0 item 6: the server ID of [`server_anchor`]'s anchors.
const SERVER: &str = "v_000000000001";

fn server_owner() -> via_store::ProcessOwner {
    via_store::ProcessOwner::Server {
        server_id: via_store::ServerId::try_from(SERVER).unwrap(),
    }
}

/// Commits `owner`'s anchor `id` through `journal`, `identified`: in this
/// boot and namespace with a group id above any `pid_max` when `provable`,
/// so a probe proves it absent; otherwise of this boot in another PID
/// namespace, which no probe proves.
async fn identified_anchor(
    journal: &via_store::ProcessJournal,
    root: &Path,
    (id, owner): (&str, via_store::ProcessOwner),
    provable: bool,
) {
    use std::os::unix::fs::MetadataExt;
    // An earlier boot's group is proved absent by the boot change (bead
    // via-joc): an unprovable one is of this boot, in another namespace.
    let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .unwrap()
        .trim()
        .to_owned();
    let pid_namespace = if provable {
        fs::read_link("/proc/self/ns/pid")
            .unwrap()
            .to_string_lossy()
            .into_owned()
    } else {
        "another-namespace".to_owned()
    };
    let uid = fs::metadata("/proc/self").unwrap().uid();
    let generation = format!("g-{id}");
    let intent = via_store::AnchorIntent {
        anchor_id: id.to_owned(),
        generation: generation.clone(),
        marker: "marker".to_owned(),
        socket_path: root.join(format!("runtime/anchors/{id}.sock")),
        owner,
        uid,
        boot_id: boot_id.clone(),
        pid_namespace: pid_namespace.clone(),
    };
    let via_store::CommitOutcome::Committed(receipt) = journal.commit_anchor_intent(intent).await
    else {
        panic!("the anchor intent did not commit");
    };
    let identity = via_store::AnchorIdentity {
        pid: 4_194_305,
        pgid: 4_194_305,
        uid,
        boot_id,
        pid_namespace,
        start_ticks: 1,
        marker: "marker".to_owned(),
    };
    let identified = journal
        .commit_anchor_identified(id, &generation, receipt.record_version, identity)
        .await;
    assert!(matches!(identified, via_store::CommitOutcome::Committed(_)));
}

/// x.3.2 X0 item 6: through a second Store handle, a server anchor `id`
/// ([`identified_anchor`]), and each of `links`, a running turn, linked to
/// it (runtime §6 `server_turns`).
async fn server_anchor(root: &Path, id: &str, provable: bool, links: &[(&SessionId, u32)]) {
    let store = via_store::Store::open(&root.join("state")).unwrap();
    let (_evidence, journal) = store.runtime_resources().into_wire_parts();
    identified_anchor(&journal, root, (id, server_owner()), provable).await;
    for (session, n) in links {
        let linked = journal.commit_server_turn(id, session, turn(*n)).await;
        assert!(
            matches!(linked, via_store::CommitOutcome::Committed(())),
            "the link did not commit"
        );
    }
}

/// x.3.2 X0 item 6: the links of `turns` that remain.
async fn links_of(root: &Path, turns: &[(&SessionId, u32)]) -> usize {
    let store = via_store::Store::open(&root.join("state")).unwrap();
    let (_evidence, journal) = store.runtime_resources().into_wire_parts();
    let turns = turns
        .iter()
        .map(|(session, n)| ((*session).clone(), turn(*n)))
        .collect();
    journal.server_links(turns).await.unwrap().len()
}

/// An earlier daemon's session whose turn 1 is submitted (running), and,
/// with `settled`, has a durable `cancel.requested` and `cancel.settled`
/// (`requested`, `quiescent`) and no terminal.
async fn running_turn_one(root: &Path, settled: bool) -> SessionId {
    let earlier = open(root);
    let session = new_session(&earlier).await;
    end_turn_one(&earlier, &session, None).await;
    if settled {
        let at = rfc3339(std::time::SystemTime::now());
        for (seq, body) in [
            (3, EventBody::CancelRequested {}),
            (
                4,
                EventBody::CancelSettled {
                    outcome: "requested",
                    cleanup: "quiescent",
                },
            ),
        ] {
            let event = Event {
                seq,
                session_id: &session,
                turn: Some(1),
                late: false,
                at: &at,
                body,
            }
            .to_value()
            .unwrap();
            earlier
                .store
                .commit_event(via_store::EventRecord {
                    session_id: session.clone(),
                    turn: turn(1),
                    event,
                    steer: None,
                })
                .await
                .unwrap();
        }
    }
    session
}

/// The stored envelope of `session`'s turn 1.
async fn envelope_one(engine: &Engine, session: &SessionId) -> Value {
    let envelope = engine.result(&format!("{session}/1")).await.unwrap();
    serde_json::from_str(envelope.get()).unwrap()
}

/// x.3.2 X0 item 6.1: a recovered turn linked to a server anchor Host
/// proves absent ends `unknown` with `quiescent` cleanup from that
/// anchor's facts, and its terminal's commit releases the link (item 6.5);
/// the proved group holds no slot.
#[test]
fn recovery_server_anchor_proved_absent() {
    let Some(root) = child("recovery_server_anchor_proved_absent") else {
        return;
    };
    run(async {
        let session = running_turn_one(&root, false).await;
        server_anchor(&root, "0-server", true, &[(&session, 1)]).await;
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = envelope_one(&engine, &session).await;
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        assert_eq!(envelope["cancel"]["cleanup"], "quiescent", "{envelope}");
        assert_eq!(engine.adapter.held_unproven(), 0);
        drop(engine);
        assert_eq!(links_of(&root, &[(&session, 1)]).await, 0, "the link stays");
    });
}

/// x.3.2 X0 item 6.1: the linked server anchor's absence is not proved:
/// the turn's cleanup is `uncertain`, its link stays, and the group holds
/// a slot by its server owner, never a session's.
#[test]
fn recovery_server_anchor_unproven() {
    let Some(root) = child("recovery_server_anchor_unproven") else {
        return;
    };
    run(async {
        let session = running_turn_one(&root, false).await;
        server_anchor(&root, "0-server", false, &[(&session, 1)]).await;
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = envelope_one(&engine, &session).await;
        assert_eq!(envelope["state"], "unknown", "{envelope}");
        assert_eq!(envelope["cancel"]["outcome"], "requested", "{envelope}");
        assert_eq!(envelope["cancel"]["cleanup"], "uncertain", "{envelope}");
        assert_eq!(
            engine.adapter.held_unproven(),
            1,
            "the server holds no slot"
        );
        drop(engine);
        assert_eq!(links_of(&root, &[(&session, 1)]).await, 1, "the link went");
    });
}

/// x.3.2 X0 item 6.1: a server-route turn with no link sent nothing: an
/// unproven server anchor is never attributed to it, so its cleanup is
/// today's rule (`quiescent`, no own anchor), while the server group
/// still holds its slot.
#[test]
fn recovery_unlinked_server_turn_sent_nothing() {
    let Some(root) = child("recovery_unlinked_server_turn_sent_nothing") else {
        return;
    };
    run(async {
        let session = running_turn_one(&root, false).await;
        server_anchor(&root, "0-server", false, &[]).await;
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = envelope_one(&engine, &session).await;
        assert_eq!(envelope["cancel"]["cleanup"], "quiescent", "{envelope}");
        assert_eq!(
            engine.adapter.held_unproven(),
            1,
            "the server holds no slot"
        );
    });
}

/// x.3.2 X0 item 6.2: a linked turn's durable settlement (`quiescent`)
/// without its terminal: the recovered terminal's cleanup is the meet with
/// the linked anchor's absence, here unproven, so `uncertain`; the
/// settlement stays the turn's one, and its link stays.
#[test]
fn recovery_partial_settlement_rechecks_server_anchor() {
    let Some(root) = child("recovery_partial_settlement_rechecks_server_anchor") else {
        return;
    };
    run(async {
        let session = running_turn_one(&root, true).await;
        server_anchor(&root, "0-server", false, &[(&session, 1)]).await;
        let engine = open(&root);
        assert_eq!(engine.recover().await.unwrap(), 1);
        let envelope = envelope_one(&engine, &session).await;
        assert_eq!(envelope["cancel"]["outcome"], "requested", "{envelope}");
        assert_eq!(envelope["cancel"]["cleanup"], "uncertain", "{envelope}");
        assert_eq!(
            event_types(&engine, &session).await,
            [
                "turn.queued",
                "turn.submitted",
                "cancel.requested",
                "cancel.settled",
                "turn.ended"
            ]
        );
        drop(engine);
        assert_eq!(links_of(&root, &[(&session, 1)]).await, 1, "the link went");
    });
}

/// x.3.2 X0 item 6.1: a held server anchor's absence proof that did not
/// commit is no session's: `store_failure` scope `daemon` with no address,
/// no latch, and the token stays held until the next pass proves it.
#[test]
fn reprobe_ownerless_not_committed() {
    let Some(root) = child("reprobe_ownerless_not_committed") else {
        return;
    };
    let points = fail_first(&root, "store.journal.absence");
    run(async {
        server_anchor(&root, "0-server", true, &[]).await;
        let engine = open(&root);
        engine
            .adapter
            .hold_capacity("0-server".to_owned(), server_owner(), Box::new(()));
        let stop = force();
        let ((), ()) = tokio::join!(engine.reprobe(), async {
            until(|| engine.store_failure_status().is_some()).await;
            assert!(acked(&points, "store.journal.absence", 1));
            let status = engine.store_failure_status().unwrap();
            assert_eq!(status["scope"], "daemon", "{status}");
            assert_eq!(status["affected"]["count"], 0, "{status}");
            assert!(!engine.store_failed(), "a not-committed proof latched");
            assert_eq!(engine.adapter.held_unproven(), 1, "the token went");
            until(|| engine.adapter.held_unproven() == 0).await;
            engine.request_stop(&stop).await.unwrap();
        });
    });
}

/// x.3.2 X0 item 6.5: close and status cleanup come from the session's own
/// turns' links, never from the shared server's state: two sessions'
/// turns linked to one unproven server anchor; the one whose terminal kept
/// its link (cleanup not known quiescent) reads `uncertain`, the one whose
/// terminal released it `quiescent`, and neither reads alive.
#[test]
fn shared_close_cleanup_from_turn_facts() {
    let Some(root) = child("shared_close_cleanup_from_turn_facts") else {
        return;
    };
    run(async {
        let (kept, released) = {
            let earlier = open(&root);
            let kept = new_session(&earlier).await;
            let released = new_session(&earlier).await;
            end_turn_one(&earlier, &kept, None).await;
            end_turn_one(&earlier, &released, None).await;
            (kept, released)
        };
        server_anchor(&root, "0-server", false, &[(&kept, 1), (&released, 1)]).await;
        {
            let store = via_store::Store::open(&root.join("state")).unwrap();
            for (session, link_released) in [(&kept, false), (&released, true)] {
                let event = Event {
                    seq: 3,
                    session_id: session,
                    turn: Some(1),
                    late: false,
                    at: &rfc3339(std::time::SystemTime::now()),
                    body: EventBody::TurnEnded {
                        state: "failed",
                        failure: None,
                        stop_reason: "error",
                        cancel: None,
                    },
                }
                .to_value()
                .unwrap();
                store
                    .client()
                    .commit_terminal(TerminalRecord {
                        session_id: session.clone(),
                        turn: turn(1),
                        envelope: json!({"state":"failed","cancel":null}),
                        event,
                        steps: Vec::new(),
                        link_released,
                        notice: None,
                    })
                    .await
                    .unwrap();
            }
        }
        let engine = open(&root);
        engine.recover().await.unwrap();
        engine.hand_off_queued().await.unwrap();
        for (session, cleanup) in [(&kept, "uncertain"), (&released, "quiescent")] {
            let params = serde_json::from_value(json!({"session": session})).unwrap();
            let status = engine.status(params).await.unwrap();
            assert_eq!(status["process"]["cleanup"], cleanup, "{status}");
            assert_eq!(status["process"]["alive"], false, "{status}");
            let (closed, ()) = tokio::join!(
                close(&engine, session, None),
                dispatch_closing(&engine, session)
            );
            let closed = closed.unwrap();
            assert_eq!(closed["cleanup"], cleanup, "{closed}");
        }
    });
}

/// x.3.2 X0 item 6.1 (C1 §3.6 close): the close's absence check re-probes
/// only the session's own groups; a held shared server group, unprovable,
/// is never waited on, so the check ends at once and the close is
/// `quiescent`.
#[test]
fn close_absence_check_ignores_server() {
    let Some(root) = child("close_absence_check_ignores_server") else {
        return;
    };
    run(async {
        server_anchor(&root, "0-server", false, &[]).await;
        let engine = open(&root);
        let session = new_session(&engine).await;
        engine
            .adapter
            .hold_capacity("0-server".to_owned(), server_owner(), Box::new(()));
        let started = tokio::time::Instant::now();
        let (closed, ()) = tokio::join!(
            close(&engine, &session, None),
            dispatch_closing(&engine, &session)
        );
        let closed = closed.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the check waited on the server: {:?}",
            started.elapsed()
        );
        assert_eq!(closed["cleanup"], "quiescent", "{closed}");
        assert_eq!(engine.adapter.held_unproven(), 1);
    });
}

/// x.3.2 X0 item 2.6: an uncertain Host journal write no driver owns (here
/// a re-probe's absence proof Core did not ask for) latches Store failure
/// through the adapter set's watch, subscribed at `watch_force`.
#[test]
fn daemon_journal_uncertainty_latches() {
    let Some(root) = child("daemon_journal_uncertainty_latches") else {
        return;
    };
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    for point in ["store.journal.absence", "store.rollback.fail"] {
        let command = json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io"});
        fs::write(dir.join(format!("{point}.json")), command.to_string()).unwrap();
    }
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    run(async {
        server_anchor(&root, "0-server", true, &[]).await;
        let engine = open(&root);
        engine.watch_force();
        engine
            .adapter
            .hold_capacity("0-server".to_owned(), server_owner(), Box::new(()));
        let deadline = Deadline::at(tokio::time::Instant::now() + Duration::from_secs(3));
        let pass = engine.adapter.reprobe_held(deadline, None).await;
        assert!(pass.is_err(), "the proof was not uncertain: {pass:?}");
        until(|| engine.store_failed()).await;
        let status = engine.store_failure_status().unwrap();
        assert_eq!(status["scope"], "daemon", "{status}");
    });
}

/// x.3.2 X0 item 6.5: a terminal's record releases the turn's server link
/// exactly when its cleanup is known `quiescent`; otherwise it keeps it.
#[test]
fn terminal_link_release_follows_its_cleanup() {
    let session = SessionId::try_from("s_000000000001").unwrap();
    for quiescent in [true, false] {
        let mut terminal = store_terminal();
        terminal.quiescent = quiescent;
        let record = super::drive::ended_record(
            &started_one(&session),
            turn_one(&session, false),
            terminal,
            2,
        )
        .unwrap();
        assert_eq!(record.link_released, quiescent);
    }
}

/// x.3.2 X0 item 6.5 (X2 r1 #7): harness-free, the real chain from a
/// `TurnEnd`'s cleanup to the link. Its evidence goes through disposition
/// and the terminal record; the terminal's first commit is known not
/// committed (`store.commit.terminal`), so the same-sequence retry's copy
/// commits it. A `quiescent` turn's link is released with it; an
/// `uncertain` one's stays.
#[test]
fn turn_end_cleanup_reaches_the_link_through_the_retry() {
    let Some(root) = child("turn_end_cleanup_reaches_the_link_through_the_retry") else {
        return;
    };
    let dir = root.join("failpoints");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    via_store::failpoint::activate(&dir, FAILPOINT_TOKEN).unwrap();
    run(async {
        let quiet = running_turn_one(&root, false).await;
        let unsure = running_turn_one(&root, false).await;
        server_anchor(&root, "0-server", false, &[(&quiet, 1), (&unsure, 1)]).await;
        // Each terminal takes two hits: the failed first attempt, then the
        // retry.
        for (first, session, cleanup) in [
            (1, &quiet, via_adapters::Cleanup::Quiescent),
            (3, &unsure, via_adapters::Cleanup::Uncertain),
        ] {
            let store = via_store::Store::open(&root.join("state")).unwrap();
            let client = store.client();
            let evidence = via_adapters::TurnEvidence {
                exit: None,
                cleanup,
                journal_uncertain: false,
            };
            let disposed = super::terminal::dispose(
                false,
                (None, Ok(evidence)),
                None,
                tokio::time::Instant::now(),
            );
            let seq = client.next_seq(session).await.unwrap().unwrap();
            let record = super::drive::ended_record(
                &started_one(session),
                turn_one(session, false),
                disposed.terminal,
                seq,
            )
            .unwrap();
            assert_eq!(
                record.link_released,
                cleanup == via_adapters::Cleanup::Quiescent
            );
            let command = json!({"token":FAILPOINT_TOKEN,"occurrence":first,"action":"fail_io"});
            fs::write(dir.join("store.commit.terminal.json"), command.to_string()).unwrap();
            let durable = super::journal::commit_terminal_with(
                &client,
                record,
                None,
                via_store::TerminalExtras::default(),
                (true, None),
            )
            .await
            .unwrap();
            assert!(durable.retried, "the first attempt committed: {durable:?}");
            assert!(
                dir.join(format!("store.commit.terminal.{first}.ack"))
                    .exists()
            );
            drop(client);
            drop(store);
        }
        assert_eq!(links_of(&root, &[(&quiet, 1)]).await, 0, "the link stays");
        assert_eq!(links_of(&root, &[(&unsure, 1)]).await, 1, "the link went");
    });
}

/// K2 r1: the keyed operation row `key` of `session`, its result: `None`
/// with no row, `Some(None)` for an open intent.
async fn steer_result(engine: &Engine, session: &SessionId, key: &str) -> Option<Option<Value>> {
    engine
        .store
        .keyed_operation(session, key)
        .await
        .unwrap()
        .map(|row| row.result)
}

/// A delivered steer's answer on turn `turn` of `session`.
fn delivered_on(session: &SessionId, turn: u32) -> Value {
    json!({"turn":format!("{session}/{turn}"),"delivery":"injected"})
}

/// `steer` with the params text `raw`, byte for byte.
async fn steer_text(engine: &Engine, raw: &str) -> Result<Value, ApiError> {
    engine.steer(serde_json::from_str(raw).unwrap(), raw).await
}

/// [`steer`] on its own task, so the test can drop the request.
fn steer_task(
    engine: &std::sync::Arc<Engine>,
    raw: &Value,
) -> tokio::task::JoinHandle<Result<Value, ApiError>> {
    let engine = std::sync::Arc::clone(engine);
    let raw = raw.clone();
    tokio::spawn(async move { steer(&engine, &raw).await })
}

/// The session's dispatcher on its own task.
fn dispatch_task(
    engine: &std::sync::Arc<Engine>,
    session: &SessionId,
) -> tokio::task::JoinHandle<()> {
    let engine = std::sync::Arc::clone(engine);
    let session = session.clone();
    tokio::spawn(async move { dispatch(&engine, &session).await })
}

/// Loses the reply of the Store mutation paused at its first hit of
/// `paused`, which has committed by then: every later reply is lost until
/// the first lost one is acknowledged, then the point is disarmed.
async fn lose_reply_of_paused(dir: &Path, paused: &str) {
    until(|| acked(dir, paused, 1)).await;
    // The writer is held at `paused`, so the next reply is that write's.
    let command = json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io",
                         "persist":true});
    fs::write(
        dir.join("store.commit.reply_lost.json"),
        command.to_string(),
    )
    .unwrap();
    release_point(dir, paused, 1);
    let lost = || {
        fs::read_dir(dir).unwrap().any(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            // `store.commit.reply_lost.<occurrence>.ack`
            name.strip_prefix("store.commit.reply_lost.")
                .is_some_and(|marker| marker.split('.').nth(1) == Some("ack"))
        })
    };
    until(lost).await;
    fs::remove_file(dir.join("store.commit.reply_lost.json")).unwrap();
}

/// A fake turn script for `prompt`: accepted, then `steps`, then a
/// completed terminal.
fn turn_script(prompt: &str, vendor_turn: &str, steps: &[Value]) -> Value {
    let mut all = vec![json!({"action":"emit","message":{"type":"accepted","id":1,
                                                         "vendor_turn_id":vendor_turn}})];
    all.extend_from_slice(steps);
    all.push(
        json!({"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor_turn,
                    "status":"completed","final_text":"done","stop_reason":"end_turn"}}),
    );
    json!({"expected_request":{"type":"start","prompt":prompt},"steps":all})
}

/// The vendor taking turn `vendor_turn`'s steer input, then reporting it.
fn takes_steer(vendor_turn: &str) -> [Value; 2] {
    [
        json!({"action":"expect_request","expected":{"type":"steer","id":3}}),
        json!({"action":"emit","message":{"type":"steer_delivered","id":3,
                                          "vendor_turn_id":vendor_turn}}),
    ]
}

/// K2 r1 #1 (C1 §3.4): a keyed steer whose caller goes away while its
/// input is with the vendor still records its delivery. The lane commits
/// `steer.delivered` with the key's outcome; a repeat meanwhile waits for
/// it, never stores uncertainty, and replays the delivery. The driver is
/// asked once.
#[test]
fn a_dropped_keyed_steer_still_records_its_delivery() {
    let Some(root) = child("a_dropped_keyed_steer_still_records_its_delivery") else {
        return;
    };
    let turn = "fake-turn-1";
    let [expect, report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn, &[expect, json!({"action":"gate","name":"delivering"}), report,
                     json!({"action":"gate","name":"running"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let first = steer_task(&engine, &raw);
        until(|| sync.join("delivering.entered").exists()).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let repeat = steer_task(&engine, &raw);
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_key_waiting.notified(),
        )
        .await
        .expect("the repeat waits for the attempt the lane still owns");
        assert!(!repeat.is_finished());
        fs::write(sync.join("delivering.release"), b"").unwrap();
        let delivered = delivered_on(&session, 1);
        assert_eq!(repeat.await.unwrap().unwrap(), delivered);
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(delivered))
        );
        assert_eq!(steers(&engine, &session).await, [(json!(1), json!(false))]);
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}

/// K2 r1 #1, #2 (C1 §3.4): the lane has taken a keyed steer's outcome for
/// its `steer.delivered` commit (held at `core.steer.before_outcome`) when
/// the caller goes away. A repeat waits for that commit rather than store
/// uncertainty under it, then replays the delivery the commit recorded.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_keyed_steer_dropped_before_its_outcome_commit_keeps_it() {
    let Some(root) = child("a_keyed_steer_dropped_before_its_outcome_commit_keeps_it") else {
        return;
    };
    let points = pause_first(&root, "core.steer.before_outcome");
    let turn = "fake-turn-1";
    let [expect, report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn, &[expect, report, json!({"action":"gate","name":"running"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let first = steer_task(&engine, &raw);
        until(|| acked(&points, "core.steer.before_outcome", 1)).await;
        first.abort();
        assert!(first.await.unwrap_err().is_cancelled());
        let repeat = steer_task(&engine, &raw);
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_key_waiting.notified(),
        )
        .await
        .expect("the repeat waits for the lane's commit");
        assert!(!repeat.is_finished());
        assert_eq!(steer_result(&engine, &session, "k-1").await, Some(None));
        release_point(&points, "core.steer.before_outcome", 1);
        let delivered = delivered_on(&session, 1);
        assert_eq!(repeat.await.unwrap().unwrap(), delivered);
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(delivered))
        );
        assert_eq!(steers(&engine, &session).await, [(json!(1), json!(false))]);
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}

/// K2 r1 #3 (C1 §3, §3.4): on a route whose steer is unsupported, a keyed
/// steer's key is still looked up first: a key another verb holds is
/// `idempotency_conflict`, and a new key stores the `unsupported_verb`
/// refusal as its outcome, which binds the key like any other: other
/// params under it, or a close under it, are `idempotency_conflict`.
#[test]
fn an_unsupported_keyed_steer_stores_its_refusal_under_its_key() {
    let Some(root) = child("an_unsupported_keyed_steer_stores_its_refusal_under_its_key") else {
        return;
    };
    let mut profile = steer_profile(&json!({}));
    profile["capabilities"]["verbs"]["steer"] = json!({"support":"unsupported","reason":"no"});
    let scenario = json!({"profile": profile, "scripts": []});
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let keyed = |key: &str, text: &str| json!({"session":session.as_str(),"handle":HANDLE,"text":text,"op_key":key});
        resume(&engine, &session, Some("k-r")).await;
        let held = steer(&engine, &keyed("k-r", "x")).await.unwrap_err();
        assert_eq!(
            (held.kind, held.kind2),
            ("invalid_params", Some("idempotency_conflict"))
        );
        let first = steer(&engine, &keyed("k-1", "x")).await.unwrap_err();
        assert_eq!(first.kind, "unsupported_verb", "{first:?}");
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(json!({"refused":"unsupported_verb"})))
        );
        let replayed = steer(&engine, &keyed("k-1", "x")).await.unwrap_err();
        assert_eq!(
            (replayed.code, replayed.kind, replayed.data()),
            (first.code, first.kind, first.data())
        );
        let other = steer(&engine, &keyed("k-1", "y")).await.unwrap_err();
        assert_eq!(
            (other.kind, other.kind2),
            ("invalid_params", Some("idempotency_conflict"))
        );
        let closing = close(&engine, &session, Some("k-1")).await.unwrap_err();
        assert_eq!(
            (closing.kind, closing.kind2),
            ("invalid_params", Some("idempotency_conflict"))
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
    });
}

/// K2 r1 #7 (C1 §3): keys are one space per session across verbs. A steer
/// under a resume's key, and a close under a steer's key, are
/// `idempotency_conflict`; neither reaches the driver.
#[test]
fn a_keyed_steer_shares_its_key_space_with_resume_and_close() {
    let Some(root) = child("a_keyed_steer_shares_its_key_space_with_resume_and_close") else {
        return;
    };
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": []});
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let keyed =
            |key: &str| json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":key});
        resume(&engine, &session, Some("k-r")).await;
        let held = steer(&engine, &keyed("k-r")).await.unwrap_err();
        assert_eq!(
            (held.kind, held.kind2),
            ("invalid_params", Some("idempotency_conflict"))
        );
        let idle = steer(&engine, &keyed("k-s")).await.unwrap_err();
        assert_eq!(idle.kind, "no_active_turn", "{idle:?}");
        let closing = close(&engine, &session, Some("k-s")).await.unwrap_err();
        assert_eq!(
            (closing.kind, closing.kind2),
            ("invalid_params", Some("idempotency_conflict"))
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
    });
}

/// K2 r1 #7 (C1 §3 retry identity): a keyed steer's identity is its params'
/// bytes. The same members with other whitespace, or in another order, are
/// other params: `idempotency_conflict`; the same bytes replay.
#[test]
fn a_keyed_steer_identity_is_its_raw_params_bytes() {
    let Some(root) = child("a_keyed_steer_identity_is_its_raw_params_bytes") else {
        return;
    };
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": []});
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let session = session.as_str();
        let first =
            format!(r#"{{"session":"{session}","handle":"{HANDLE}","text":"x","op_key":"k-1"}}"#);
        let spaced = format!(
            r#"{{ "session": "{session}", "handle": "{HANDLE}", "text": "x", "op_key": "k-1" }}"#
        );
        let reordered =
            format!(r#"{{"text":"x","session":"{session}","handle":"{HANDLE}","op_key":"k-1"}}"#);
        let answer = steer_text(&engine, &first).await.unwrap_err();
        assert_eq!(answer.kind, "no_active_turn", "{answer:?}");
        for other in [&spaced, &reordered] {
            let error = steer_text(&engine, other).await.unwrap_err();
            assert_eq!(
                (error.kind, error.kind2),
                ("invalid_params", Some("idempotency_conflict")),
                "{other}"
            );
        }
        let replayed = steer_text(&engine, &first).await.unwrap_err();
        assert_eq!(replayed.kind, "no_active_turn", "{replayed:?}");
    });
}

/// K2 r1 #4, #6 (C1 §3.4): a keyed steer whose intent write rolled back
/// (`store.commit.steer_intent`) is `store_error` and leaves no key; the
/// retry is a fresh first attempt and delivers, once.
#[test]
fn a_keyed_steer_whose_intent_rolled_back_leaves_no_key() {
    let Some(root) = child("a_keyed_steer_whose_intent_rolled_back_leaves_no_key") else {
        return;
    };
    let points = fail_first(&root, "store.commit.steer_intent");
    let turn = "fake-turn-1";
    let [expect, report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn, &[json!({"action":"gate","name":"ready"}), expect, report,
                     json!({"action":"gate","name":"running"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        until(|| sync.join("ready.entered").exists()).await;
        fs::write(sync.join("ready.release"), b"").unwrap();
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let failed = steer(&engine, &raw).await.unwrap_err();
        assert_eq!(failed.kind, "store_error", "{failed:?}");
        assert!(acked(&points, "store.commit.steer_intent", 1));
        assert_eq!(steer_result(&engine, &session, "k-1").await, None);
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
        let delivered = delivered_on(&session, 1);
        assert_eq!(steer(&engine, &raw).await.unwrap(), delivered);
        assert_eq!(steer(&engine, &raw).await.unwrap(), delivered);
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}

/// K2 r1 #4 (C1 §3.4): a keyed steer's refusal committed, but its reply
/// was lost: the caller got `store_error`, and after the restart the
/// repeat replays the committed refusal, never asking the driver.
#[test]
fn a_keyed_steer_outcome_whose_reply_was_lost_replays_after_restart() {
    let Some(root) = child("a_keyed_steer_outcome_whose_reply_was_lost_replays_after_restart")
    else {
        return;
    };
    let points = pause_first(&root, "store.commit.steer_outcome");
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": []});
    let session = run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":"k-1"});
        let first = steer_task(&engine, &raw);
        lose_reply_of_paused(&points, "store.commit.steer_outcome").await;
        let failed = first.await.unwrap().unwrap_err();
        assert_eq!(failed.kind, "store_error", "{failed:?}");
        shutdown(&engine).await;
        session
    });
    run(async {
        let engine = open_fake(&root, &scenario);
        engine.recover().await.unwrap();
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":"k-1"});
        let replayed = steer(&engine, &raw).await.unwrap_err();
        assert_eq!(replayed.kind, "no_active_turn", "{replayed:?}");
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(json!({"refused":"no_active_turn"})))
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
    });
}

/// K2 r1 #4, #5, #7 (C1 §3.4): a keyed steer's intent committed, but its
/// reply was lost, so it never reached the driver. After the restart, its
/// stored outcome is the uncertain one, whose message says the outcome was
/// not durably recorded. A repeat while a successor turn runs replays it:
/// no driver call, and no vendor input, since the first steer input the
/// successor's vendor reads is a later one's.
#[test]
fn a_keyed_steer_intent_left_open_by_a_restart_is_never_sent() {
    let Some(root) = child("a_keyed_steer_intent_left_open_by_a_restart_is_never_sent") else {
        return;
    };
    let points = pause_first(&root, "store.commit.steer_intent");
    let [_, report] = takes_steer("fake-turn-2");
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [
        turn_script("p", "fake-turn-1", &[]),
        turn_script("q", "fake-turn-2", &[
            json!({"action":"gate","name":"second"}),
            json!({"action":"expect_request","expected":{"type":"steer","id":3,"text":"fresh"}}),
            report,
        ]),
    ]});
    let sync = root.join("sync");
    let session = run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        dispatch(&engine, &session).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let first = steer_task(&engine, &raw);
        lose_reply_of_paused(&points, "store.commit.steer_intent").await;
        let failed = first.await.unwrap().unwrap_err();
        assert_eq!(failed.kind, "store_error", "{failed:?}");
        shutdown(&engine).await;
        session
    });
    run(async {
        let engine = open_fake(&root, &scenario);
        engine.recover().await.unwrap();
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(super::steer::uncertain()))
        );
        resume(&engine, &session, None).await;
        let dispatching = dispatch_task(&engine, &session);
        until(|| sync.join("second.entered").exists()).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let replayed = tokio::time::timeout(Duration::from_secs(10), steer(&engine, &raw))
            .await
            .expect("the repeat is answered while the successor's vendor is held")
            .unwrap_err();
        assert_eq!(
            (
                replayed.kind,
                replayed.message,
                &replayed.data()["reason"],
                &replayed.data()["delivery"]
            ),
            (
                "steer_failed",
                "the steer's delivery outcome was not durably recorded; whether its input was applied is unknown",
                &json!("not_delivered"),
                &json!("uncertain")
            )
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
        fs::write(sync.join("second.release"), b"").unwrap();
        let fresh = json!({"session":session.as_str(),"handle":HANDLE,"text":"fresh"});
        assert_eq!(
            steer(&engine, &fresh).await.unwrap(),
            delivered_on(&session, 2)
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(steers(&engine, &session).await, [(json!(2), json!(false))]);
        dispatching.await.unwrap();
    });
}

/// K2 r1 #7 (C1 §3): a key belongs to its session. The same key on two
/// sessions names two steers, each with its own outcome.
#[test]
fn a_steer_key_belongs_to_its_session() {
    let Some(root) = child("a_steer_key_belongs_to_its_session") else {
        return;
    };
    let turn = "fake-turn-1";
    let [expect, report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn, &[json!({"action":"gate","name":"ready"}), expect, report,
                     json!({"action":"gate","name":"running"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let idle = new_session(&engine).await;
        let busy = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &busy);
        until(|| sync.join("ready.entered").exists()).await;
        fs::write(sync.join("ready.release"), b"").unwrap();
        let keyed = |session: &SessionId| json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":"k-1"});
        let refused = steer(&engine, &keyed(&idle)).await.unwrap_err();
        assert_eq!(refused.kind, "no_active_turn", "{refused:?}");
        let delivered = delivered_on(&busy, 1);
        assert_eq!(steer(&engine, &keyed(&busy)).await.unwrap(), delivered);
        let replayed = steer(&engine, &keyed(&idle)).await.unwrap_err();
        assert_eq!(replayed.kind, "no_active_turn", "{replayed:?}");
        assert_eq!(steer(&engine, &keyed(&busy)).await.unwrap(), delivered);
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}

/// K2 r1 #7 (C1 §3.4): a transient refusal, `control_lane_full`, is the
/// key's answer too: the repeat replays it without asking the driver, and
/// only a new key asks again.
#[test]
fn a_keyed_steer_retains_a_transient_refusal() {
    let Some(root) = child("a_keyed_steer_retains_a_transient_refusal") else {
        return;
    };
    let turn = "fake-turn-1";
    let scenario = json!({
        "profile": steer_profile(&json!({"steer_refusal":"over_capacity"})),
        "scripts": [turn_script("p", turn, &[json!({"action":"gate","name":"running"})])],
    });
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        until(|| sync.join("running.entered").exists()).await;
        let keyed =
            |key: &str| json!({"session":session.as_str(),"handle":HANDLE,"text":"x","op_key":key});
        let full = |error: ApiError| (error.kind, error.reason);
        let expected = ("admission_refused", Some("control_lane_full"));
        assert_eq!(
            full(steer(&engine, &keyed("k-1")).await.unwrap_err()),
            expected
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            full(steer(&engine, &keyed("k-1")).await.unwrap_err()),
            expected
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(
            full(steer(&engine, &keyed("k-2")).await.unwrap_err()),
            expected
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 2);
        fs::write(sync.join("running.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}

/// The `steer.delivered` events of `session` and the result of its key
/// `key`, read from the Store file directly.
#[cfg(feature = "test-failpoints")]
fn delivered_and_result(root: &Path, session: &SessionId, key: &str) -> (i64, Option<Value>) {
    let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(10)).unwrap();
    let events = db
        .query_row(
            "SELECT count(*) FROM events WHERE session_id=?1 AND type='steer.delivered'",
            [session.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    let result: Option<String> = db
        .query_row(
            "SELECT result FROM operations WHERE session_id=?1 AND op_key=?2",
            [session.as_str(), key],
            |row| row.get(0),
        )
        .unwrap();
    (
        events,
        result.map(|text| serde_json::from_str(&text).unwrap()),
    )
}

/// K2 r3 (blocker; C1 §3.4): a keyed steer's delivery is queued behind lane
/// work Core holds (`core.observations.pause` on an earlier text item)
/// when its caller goes away and final shutdown runs past its deadline.
/// Whatever the lane does after, the delivery and the key's outcome go
/// together: `steer.delivered` commits with the delivered outcome, or
/// neither commits and restart recovery gives the open intent the
/// uncertain outcome.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_keyed_delivery_queued_behind_held_lane_work_keeps_its_outcome() {
    let Some(root) = child("a_keyed_delivery_queued_behind_held_lane_work_keeps_its_outcome")
    else {
        return;
    };
    let pause = "core.observations.pause";
    let points = count_points(&root, &[pause]);
    let turn = "fake-turn-1";
    let [expect, report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
    "p", turn, &[
        json!({"action":"gate","name":"ready"}),
        json!({"action":"emit","message":{"type":"text","vendor_turn_id":turn}}),
        expect, report,
        json!({"action":"gate","name":"running"}),
    ])]});
    let sync = root.join("sync");
    let session = run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let _dispatching = dispatch_task(&engine, &session);
        until(|| sync.join("ready.entered").exists()).await;
        let held = arm_next_with(&points, pause, &json!({"action":"pause"}));
        fs::write(sync.join("ready.release"), b"").unwrap();
        until(|| acked(&points, pause, held)).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let caller = steer_task(&engine, &raw);
        // The vendor took the input and reported it: the report is queued
        // behind the held text item.
        until(|| sync.join("running.entered").exists()).await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let by =
            tokio::time::Instant::now() + super::latch::FINALIZE_RESERVE + Duration::from_secs(2);
        let _report = engine.shutdown(Deadline::at(by)).await;
        release_point(&points, pause, held);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (events, result) = delivered_and_result(&root, &session, "k-1");
        match events {
            1 => assert_eq!(
                result,
                Some(delivered_on(&session, 1)),
                "the outcome commits with it"
            ),
            0 => assert_eq!(result, None, "nothing committed"),
            other => panic!("{other} steer.delivered events"),
        }
        session
    });
    run(async {
        let engine = open_fake(&root, &scenario);
        engine.recover().await.unwrap();
        let (events, result) = delivered_and_result(&root, &session, "k-1");
        let expected = if events == 1 {
            delivered_on(&session, 1)
        } else {
            super::steer::uncertain()
        };
        assert_eq!(result, Some(expected));
    });
}

/// K2 r3 (C1 §3.4): a keyed steer's caller goes away after its intent
/// committed, while the steer waits for its turn's acceptance, before it
/// was handed to the lane. The intent has no owner: a repeat stores and
/// answers the uncertain outcome at once, and the driver is never asked.
#[test]
fn a_keyed_steer_dropped_before_its_hand_off_is_uncertain() {
    let Some(root) = child("a_keyed_steer_dropped_before_its_hand_off_is_uncertain") else {
        return;
    };
    let turn = "fake-turn-1";
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [{
    "expected_request":{"type":"start","prompt":"p"},
    "steps":[
        {"action":"gate","name":"starting"},
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":turn}},
        {"action":"emit","message":{"type":"terminal","vendor_turn_id":turn,
         "status":"completed","final_text":"done","stop_reason":"end_turn"}},
    ]}]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        until(|| sync.join("starting.entered").exists()).await;
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let caller = steer_task(&engine, &raw);
        tokio::time::timeout(
            Duration::from_secs(10),
            engine.faults.steer_waiting.notified(),
        )
        .await
        .expect("the steer waits for the turn's acceptance");
        assert_eq!(steer_result(&engine, &session, "k-1").await, Some(None));
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let repeat = tokio::time::timeout(Duration::from_secs(10), steer(&engine, &raw))
            .await
            .expect("the repeat waits for no owner")
            .unwrap_err();
        assert_eq!(
            repeat.message,
            ApiError::steer_unrecorded().message,
            "{repeat:?}"
        );
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(super::steer::uncertain()))
        );
        fs::write(sync.join("starting.release"), b"").unwrap();
        dispatching.await.unwrap();
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 0);
    });
}

/// K2 r4 #1 (C1 §3.4): a keyed steer whose caller goes away while its input
/// is with the driver, which then never acknowledges it, is released when
/// its turn settles, with the lane still open. The turn's end answers the
/// steer with a refusal nobody receives; once the turn's observations are
/// drained no delivery can resolve the key, so the lane releases it, and a
/// repeat promptly stores and replays the uncertain outcome. The driver is
/// asked once, and the lane keeps no ticket.
#[test]
fn a_keyed_steer_orphaned_by_its_caller_is_released_when_its_turn_settles() {
    let Some(root) =
        child("a_keyed_steer_orphaned_by_its_caller_is_released_when_its_turn_settles")
    else {
        return;
    };
    let turn = "fake-turn-1";
    let [expect, _report] = takes_steer(turn);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn, &[expect, json!({"action":"gate","name":"delivering"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let caller = steer_task(&engine, &raw);
        until(|| sync.join("delivering.entered").exists()).await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        fs::write(sync.join("delivering.release"), b"").unwrap();
        dispatching.await.unwrap();
        let lane = engine
            .kept_lane(&session)
            .expect("the lane stays open after its turn");
        let repeat = tokio::time::timeout(Duration::from_secs(5), steer(&engine, &raw))
            .await
            .expect("the settled turn released the key")
            .unwrap_err();
        assert_eq!(
            repeat.message,
            ApiError::steer_unrecorded().message,
            "{repeat:?}"
        );
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(super::steer::uncertain()))
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(lane.steer_tickets(), 0);
        assert!(steers(&engine, &session).await.is_empty());
    });
}

/// K2 r5 (C1 §3.4): the steer's turn settles while its caller's ticket is
/// being dropped, after that drop released the ticket book and before the
/// drop ends. The drop published the request's end under the book's lock,
/// so the settlement releases the keyed steer: a repeat promptly stores
/// and replays the uncertain outcome while the turn still runs, the
/// driver asked once and no ticket left.
#[test]
fn a_keyed_steer_whose_turn_settles_while_its_ticket_drops_is_released() {
    let Some(root) = child("a_keyed_steer_whose_turn_settles_while_its_ticket_drops_is_released")
    else {
        return;
    };
    let turn_id = "fake-turn-1";
    let [expect, _report] = takes_steer(turn_id);
    let scenario = json!({"profile": steer_profile(&json!({})), "scripts": [turn_script(
        "p", turn_id, &[expect, json!({"action":"gate","name":"delivering"})])]});
    let sync = root.join("sync");
    run(async {
        let engine = open_fake(&root, &scenario);
        let session = new_session(&engine).await;
        let dispatching = dispatch_task(&engine, &session);
        let raw = json!({"session":session.as_str(),"handle":HANDLE,"text":"also","op_key":"k-1"});
        let caller = steer_task(&engine, &raw);
        until(|| sync.join("delivering.entered").exists()).await;
        let lane = engine.kept_lane(&session).expect("the turn's lane");
        lane.settle_in_next_ticket_drop(turn(1));
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        let repeat = tokio::time::timeout(Duration::from_secs(5), steer(&engine, &raw))
            .await
            .expect("the settlement released the key")
            .unwrap_err();
        assert_eq!(
            repeat.message,
            ApiError::steer_unrecorded().message,
            "{repeat:?}"
        );
        assert_eq!(
            steer_result(&engine, &session, "k-1").await,
            Some(Some(super::steer::uncertain()))
        );
        assert_eq!(engine.faults.steer_calls.load(Ordering::Acquire), 1);
        assert_eq!(lane.steer_tickets(), 0);
        fs::write(sync.join("delivering.release"), b"").unwrap();
        dispatching.await.unwrap();
    });
}
