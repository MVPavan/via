//! Ownership O4 through the Engine over a real Store (ownership §3.7–§3.11,
//! §8.2): tree `wait`, the submission gate, the fences of an open
//! operation, operation keys and joins, deepest-first closes, restart
//! replay and outstanding cleanup evidence.

use std::path::Path;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use via_store::{
    CloseMode, Node, RootId, RootState, TreeOpIntent, TreeOpKey, TreeOpKind, TreeOpLookup,
};

use super::{child, dispatch, end_turn_one, end_unknown, event_types, open, run, until};
use crate::engine::Engine;
use crate::{ApiError, SessionId, hash_handle, retry_identity};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
const P_HANDLE: &str = "h_PPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPPA";
const A_HANDLE: &str = "h_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const B_HANDLE: &str = "h_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";

/// `root/open` with `max_depth`; the root id.
async fn open_root(engine: &Engine, max_depth: u32) -> String {
    let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_children":8,"max_depth":max_depth}});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    receipt["root_id"].as_str().unwrap().to_owned()
}

fn spawn_raw(parent: &str, parent_handle: &str, handle: &str) -> Value {
    json!({"harness":"fake","model":"fake","prompt":"p","handle":handle,
        "parent":parent,"parent_handle":parent_handle})
}

/// A child of `parent` with turn 1 queued; nothing dispatches it.
async fn spawn_under(
    engine: &Engine,
    (parent, parent_handle): (&str, &str),
    handle: &str,
) -> SessionId {
    let raw = spawn_raw(parent, parent_handle, handle);
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.spawn(params, &raw.to_string()).await.unwrap();
    receipt.enqueued.unwrap().0
}

async fn spawn_refused(engine: &Engine, (parent, parent_handle): (&str, &str)) -> ApiError {
    let raw = spawn_raw(parent, parent_handle, B_HANDLE);
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.spawn(params, &raw.to_string()).await.unwrap_err()
}

pub(super) async fn tree_cancel(engine: &Engine, raw: &Value) -> Result<Value, ApiError> {
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.tree_cancel(params, &raw.to_string()).await
}

pub(super) async fn tree_close(engine: &Engine, raw: &Value) -> Result<Value, ApiError> {
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.tree_close(params, &raw.to_string()).await
}

async fn wait_tree(engine: &Engine, raw: Value) -> Result<Value, ApiError> {
    engine.wait_tree(serde_json::from_value(raw).unwrap()).await
}

/// Runs a dispatcher for each start the Engine requests, as daemon main
/// does; the starts requested before it began are served first. Aborting
/// the handle stops serving.
fn serve_starts(engine: &Arc<Engine>) -> tokio::task::AbortHandle {
    let mut starts = engine.take_starts().unwrap();
    let engine = Arc::clone(engine);
    tokio::spawn(async move {
        while let Some(session) = starts.recv().await {
            let engine2 = Arc::clone(&engine);
            tokio::spawn(async move {
                let _ = engine2.dispatcher(session).await;
            });
            engine.retry_starts();
        }
    })
    .abort_handle()
}

/// The tree's operation row under `lookup`.
pub(super) async fn op_row(engine: &Engine, lookup: TreeOpLookup) -> Option<via_store::TreeOpRow> {
    engine.store.tree_op(lookup).await.unwrap()
}

fn root_id(root: &str) -> RootId {
    RootId::try_from(root).unwrap()
}

/// Polls an async condition while the test's other futures progress.
async fn until_async<F: Future<Output = bool>>(mut ready: impl FnMut() -> F) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready().await {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the condition is reached");
}

fn db(root: &Path) -> rusqlite::Connection {
    let db = rusqlite::Connection::open(root.join("state").join("store.sqlite3")).unwrap();
    db.busy_timeout(Duration::from_secs(5)).unwrap();
    db
}

pub(super) fn cancel_cause(root: &Path, session: &SessionId, n: u32) -> Option<String> {
    db(root)
        .query_row(
            "SELECT cancel_cause FROM turns WHERE session_id=?1 AND number=?2",
            rusqlite::params![session.as_str(), n],
            |row| row.get(0),
        )
        .unwrap()
}

/// The global order in which `session.closed` events were inserted.
fn closed_order(root: &Path, session: &SessionId) -> i64 {
    db(root)
        .query_row(
            "SELECT rowid FROM events WHERE session_id=?1 AND type='session.closed'",
            [session.as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

async fn submitted_at(engine: &Engine, session: &SessionId, n: u32) -> Value {
    let envelope = engine.result(&format!("{session}/{n}")).await.unwrap();
    let envelope: Value = serde_json::from_str(envelope.get()).unwrap();
    envelope["timestamps"]["submitted_at"].clone()
}

fn unix_ms() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A tree operation's intent committed directly, as acceptance commits it
/// before a crash: no owner task, no in-memory close order.
pub(super) async fn commit_intent(
    engine: &Engine,
    node: Node,
    kind: TreeOpKind,
    key: Option<TreeOpKey>,
) {
    engine
        .store
        .commit_tree_op(TreeOpIntent {
            node,
            kind,
            key,
            after_ms: 60_000,
        })
        .await
        .unwrap();
}

async fn session_closed(engine: &Engine, session: &SessionId) -> bool {
    engine
        .store
        .session_snapshot(session)
        .await
        .unwrap()
        .unwrap()
        .closed
}

/// Ownership §3.8, roadmap O4 submission gate, cancel: a dispatcher that
/// already claimed a target head and is paused before its submission
/// commit when a tree cancel is accepted never submits that turn; its
/// cancellation owner commits it `cancelled`, cause `cancel`, with its
/// notice.
#[test]
fn a_claimed_head_is_never_submitted_after_a_tree_cancel() {
    let Some(dir) = child("tree_ops::a_claimed_head_is_never_submitted_after_a_tree_cancel") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let c = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let ((), result) = tokio::join!(dispatch(&engine, &c), async {
            engine.faults.granted.notified().await;
            engine
                .faults
                .hold_after_grant
                .store(false, Ordering::Release);
            let (result, ()) = tokio::join!(tree_cancel(&engine, &raw), async {
                until(|| engine.tree_operations() == 1).await;
                engine.faults.release.notify_one();
            });
            result
        });
        let result = result.unwrap();
        assert_eq!(result["state"], "done", "{result}");
        assert_eq!(result["targets"], json!({"queued":1,"running":0}));
        assert_eq!(result["outcomes"]["cancelled"], 1, "{result}");
        assert_eq!(
            (&result["total"], &result["cleanup"]),
            (&json!(0), &json!("quiescent"))
        );
        assert_eq!(
            event_types(&engine, &c).await,
            ["turn.queued", "turn.ended"]
        );
        assert!(submitted_at(&engine, &c, 1).await.is_null());
        assert_eq!(cancel_cause(&dir, &c, 1).as_deref(), Some("cancel"));
        let page = engine
            .mailbox(serde_json::from_value(json!({"parent":root})).unwrap())
            .await
            .unwrap();
        assert_eq!(page["notices"][0]["state"], "cancelled", "{page}");
        assert_eq!(engine.tree_operations(), 0);
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.8, roadmap O4 submission gate, close: a target whose
/// `closing` mark exists only in the Store (a tree close's bulk mark, no
/// in-memory close order) refuses its queued head's submission; the turn
/// ends `cancelled`, cause `close`.
#[test]
fn a_store_only_closing_mark_gates_the_queued_head() {
    let Some(dir) = child("tree_ops::a_store_only_closing_mark_gates_the_queued_head") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let c = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        commit_intent(
            &engine,
            Node::Root(root_id(&root)),
            TreeOpKind::Close(CloseMode::Graceful),
            None,
        )
        .await;
        assert!(engine.slot(&c).unwrap().close_watch().is_none());
        dispatch(&engine, &c).await;
        assert_eq!(
            event_types(&engine, &c).await,
            ["turn.queued", "turn.ended"]
        );
        assert!(submitted_at(&engine, &c, 1).await.is_null());
        assert_eq!(cancel_cause(&dir, &c, 1).as_deref(), Some("close"));
        assert!(!session_closed(&engine, &c).await, "no close ran");
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.4, §3.8, roadmap O4 fences: while a tree cancel of the root
/// is open, a spawn directly under the root and one two levels down are
/// refused, and so are `resume` and `steer` of a target; from a tree
/// close's acceptance on, a spawn under its closing node is refused.
#[test]
fn an_open_operation_fences_spawns_resumes_and_steers() {
    let Some(dir) = child("tree_ops::an_open_operation_fences_spawns_resumes_and_steers") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 2).await;
        let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
        // P's turn runs with no owner here: the operation stays open.
        end_turn_one(&engine, &p, None).await;
        let c = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let (result, ()) = tokio::join!(tree_cancel(&engine, &raw), async {
            until(|| engine.tree_operations() == 1).await;
            for parent in [(root.as_str(), ROOT_HANDLE), (p.as_str(), P_HANDLE)] {
                let error = spawn_refused(&engine, parent).await;
                assert_eq!(
                    error.data()["reason"],
                    "tree_operation",
                    "{:?}",
                    error.data()
                );
            }
            let raw = json!({"session":p,"handle":P_HANDLE,"prompt":"q"});
            let error = engine
                .resume(
                    serde_json::from_value(raw.clone()).unwrap(),
                    &raw.to_string(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.data()["reason"],
                "tree_operation",
                "{:?}",
                error.data()
            );
            let raw = json!({"session":p,"handle":P_HANDLE,"text":"s"});
            let error = engine
                .steer(
                    serde_json::from_value(raw.clone()).unwrap(),
                    &raw.to_string(),
                )
                .await
                .unwrap_err();
            assert_eq!(
                error.data()["reason"],
                "tree_operation",
                "{:?}",
                error.data()
            );
            assert_eq!(
                error.data()["operation"]["kind"],
                "cancel",
                "{:?}",
                error.data()
            );
            end_unknown(&engine, (&p, 1), (Value::Null, None), json!({})).await;
        });
        let result = result.unwrap();
        assert_eq!(
            result["targets"],
            json!({"queued":1,"running":1}),
            "{result}"
        );
        assert_eq!(result["outcomes"]["unknown"], 1, "{result}");
        assert_eq!(result["outcomes"]["cancelled"], 1, "{result}");
        assert_eq!(result["turns"][0]["turn"], format!("{p}/1"), "{result}");
        assert_eq!(result["total"], 1, "{result}");
        assert_eq!(cancel_cause(&dir, &c, 1).as_deref(), Some("cancel"));
        // A tree close of P: from its acceptance, nothing spawns under P or
        // C, while C's close is held before `Closed`.
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let server = serve_starts(&engine);
        let raw = json!({"session":p,"handle":P_HANDLE,"tree":true});
        let (closed, ()) = tokio::join!(tree_close(&engine, &raw), async {
            engine.faults.granted.notified().await;
            for parent in [(p.as_str(), P_HANDLE), (c.as_str(), A_HANDLE)] {
                let error = spawn_refused(&engine, parent).await;
                assert_eq!(error.kind, "session_closed", "{:?}", error.data());
            }
            engine.faults.release.notify_one();
        });
        let closed = closed.unwrap();
        assert_eq!(closed["state"], "closed", "{closed}");
        assert_eq!(closed["closed_sessions"], 2, "{closed}");
        assert!(session_closed(&engine, &p).await && session_closed(&engine, &c).await);
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.8, roadmap O4 keys: a lost reply retried with the same key
/// returns the same operation, also after a restart; the same key with
/// other params is `idempotency_conflict`; an unkeyed request after the
/// end starts a new operation.
#[test]
fn operation_keys_replay_the_same_operation() {
    let Some(dir) = child("tree_ops::operation_keys_replay_the_same_operation") else {
        return;
    };
    run(async {
        let raw = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true,"op_key":"k-1"});
        let (root, first) = {
            let engine = open(&dir);
            let root = open_root(&engine, 1).await;
            spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
            let first = tree_cancel(&engine, &raw(&root)).await.unwrap();
            assert_eq!(first["outcomes"]["cancelled"], 1, "{first}");
            assert_eq!(tree_cancel(&engine, &raw(&root)).await.unwrap(), first);
            let mut other = raw(&root);
            other["force_after_ms"] = json!(5);
            let error = tree_cancel(&engine, &other).await.unwrap_err();
            assert_eq!(
                error.data()["kind2"],
                "idempotency_conflict",
                "{:?}",
                error.data()
            );
            // The same key on a close is another operation's.
            let mut close = raw(&root);
            close.as_object_mut().unwrap().remove("wait");
            let error = tree_close(&engine, &close).await.unwrap_err();
            assert_eq!(
                error.data()["kind2"],
                "idempotency_conflict",
                "{:?}",
                error.data()
            );
            let unkeyed = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
            let second = tree_cancel(&engine, &unkeyed).await.unwrap();
            assert_ne!(second["operation"], first["operation"], "{second}");
            (root, first)
        };
        let engine = open(&dir);
        engine.recover().await.unwrap();
        engine.hand_off_queued().await.unwrap();
        assert_eq!(tree_cancel(&engine, &raw(&root)).await.unwrap(), first);
    });
}

/// Ownership §3.8, roadmap O4 overlap: a close while a cancel is open on
/// the tree is `tree_operation` naming it; a joining `force` close
/// escalates a `graceful` one, an earlier deadline shortens it and a later
/// one does not extend it; every waiter gets the one result.
#[test]
fn a_joining_close_only_escalates() {
    let Some(dir) = child("tree_ops::a_joining_close_only_escalates") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        end_turn_one(&engine, &a, None).await;
        let cancel = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let (cancelled, ()) = tokio::join!(tree_cancel(&engine, &cancel), async {
            until(|| engine.tree_operations() == 1).await;
            let raw = json!({"root":root,"handle":ROOT_HANDLE});
            let error = tree_close(&engine, &raw).await.unwrap_err();
            assert_eq!(
                error.data()["reason"],
                "tree_operation",
                "{:?}",
                error.data()
            );
            assert_eq!(
                error.data()["operation"]["kind"],
                "cancel",
                "{:?}",
                error.data()
            );
            assert_eq!(error.data()["operation"]["node"], root.as_str());
            end_unknown(&engine, (&a, 1), (Value::Null, None), json!({})).await;
        });
        cancelled.unwrap();
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let server = serve_starts(&engine);
        let close = |extra: Value| {
            let mut raw = json!({"root":root,"handle":ROOT_HANDLE});
            for (member, value) in extra.as_object().unwrap() {
                raw[member] = value.clone();
            }
            raw
        };
        let first = close(json!({"deadline_ms":60_000}));
        let force = close(json!({"mode":"force","deadline_ms":60_000}));
        let earlier = close(json!({"deadline_ms":30_000}));
        let later = close(json!({"deadline_ms":120_000}));
        let lookup = TreeOpLookup::Open(root_id(&root));
        let (first, (force, earlier, later)) = tokio::join!(tree_close(&engine, &first), async {
            engine.faults.granted.notified().await;
            let row = op_row(&engine, lookup.clone()).await.unwrap();
            assert_eq!(row.kind, TreeOpKind::Close(CloseMode::Graceful));
            let deadline = row.deadline_ms;
            let joined = tokio::join!(tree_close(&engine, &force), async {
                until_async(|| async {
                    op_row(&engine, lookup.clone()).await.unwrap().kind
                        == TreeOpKind::Close(CloseMode::Force)
                })
                .await;
                // The target in progress was escalated with it.
                let task = engine.slot(&a).unwrap().close_task().unwrap();
                assert_eq!(task.mode, crate::CloseMode::Force);
                let (earlier, later) = tokio::join!(tree_close(&engine, &earlier), async {
                    until_async(|| async {
                        op_row(&engine, lookup.clone()).await.unwrap().deadline_ms
                            < deadline - 20_000
                    })
                    .await;
                    let shortened = op_row(&engine, lookup.clone()).await.unwrap().deadline_ms;
                    let (later, ()) = tokio::join!(tree_close(&engine, &later), async {
                        // A later deadline commits nothing.
                        until(|| engine.tree_operations() == 1).await;
                        let row = op_row(&engine, lookup.clone()).await.unwrap();
                        assert_eq!(row.deadline_ms, shortened);
                        engine.faults.release.notify_one();
                    });
                    later
                });
                (earlier, later)
            });
            (joined.0, joined.1.0, joined.1.1)
        });
        let first = first.unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        for joined in [force, earlier, later] {
            assert_eq!(joined.unwrap(), first);
        }
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.10, roadmap O4 deepest-first close orders: a tree close of
/// the root closes the child before its parent, publishing the parent's
/// close order only once the child closed (the child's close is held
/// before `Closed`), so the parent's mailbox holds the child's last notice
/// when it closes. A repeated unkeyed close of the closed root returns the
/// stored result and starts no operation.
#[test]
fn a_tree_close_closes_the_child_before_its_parent() {
    let Some(dir) = child("tree_ops::a_tree_close_closes_the_child_before_its_parent") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 2).await;
        let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
        let c = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let raw = json!({"root":root,"handle":ROOT_HANDLE});
        let (closed, server) = tokio::join!(tree_close(&engine, &raw), async {
            // Dispatchers run from acceptance on: the gate refuses both
            // queued heads, which end `cancelled`, cause `close`.
            until(|| engine.tree_operations() == 1).await;
            let server = serve_starts(&engine);
            engine.faults.granted.notified().await;
            assert!(engine.slot(&c).unwrap().close_watch().is_some());
            assert!(
                engine
                    .slot(&p)
                    .is_none_or(|slot| slot.close_watch().is_none()),
                "the parent's close order waits for its child"
            );
            assert!(!session_closed(&engine, &p).await);
            engine.faults.release.notify_one();
            server
        });
        let closed = closed.unwrap();
        assert_eq!(closed["state"], "closed", "{closed}");
        assert_eq!(closed["closed_sessions"], 2, "{closed}");
        assert_eq!(closed["cancelled_turns"], 2, "{closed}");
        for session in [&p, &c] {
            assert_eq!(cancel_cause(&dir, session, 1).as_deref(), Some("close"));
            assert!(submitted_at(&engine, session, 1).await.is_null());
        }
        assert_eq!(closed["cleanup"], "quiescent", "{closed}");
        assert!(closed_order(&dir, &c) < closed_order(&dir, &p));
        let parent = engine
            .store
            .session_close_result(&p)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parent["mailbox"]["head"], 1, "{parent}");
        let page = engine
            .mailbox(serde_json::from_value(json!({"parent":p,"after":0})).unwrap())
            .await
            .unwrap();
        assert_eq!(page["notices"][0]["child"], c.as_str(), "{page}");
        let row = engine.store.root(&root_id(&root)).await.unwrap().unwrap();
        assert_eq!(row.state, RootState::Closed);
        assert_eq!(row.close_result.as_ref(), Some(&closed));
        // The closed-node rule: the stored result, and no new operation.
        assert_eq!(tree_close(&engine, &raw).await.unwrap(), closed);
        let ops: i64 = db(&dir)
            .query_row("SELECT count(*) FROM tree_ops", [], |row| row.get(0))
            .unwrap();
        assert_eq!(ops, 1);
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §8.2 step 2, roadmap O4 restart: a tree close of the root whose
/// intent committed before a crash completes at the next start, before the
/// generic `closing` pass: the queued turns are cancelled with cause
/// `close` and their notices and never dispatched, the targets close
/// deepest first and the root closes with the result, `recovered: true`.
#[test]
fn restart_completes_a_tree_close_deepest_first() {
    let Some(dir) = child("tree_ops::restart_completes_a_tree_close_deepest_first") else {
        return;
    };
    run(async {
        let (root, p, c) = {
            let engine = open(&dir);
            let root = open_root(&engine, 2).await;
            let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
            let c = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
            commit_intent(
                &engine,
                Node::Root(root_id(&root)),
                TreeOpKind::Close(CloseMode::Graceful),
                None,
            )
            .await;
            (root, p, c)
        };
        let engine = open(&dir);
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!(
            (handoff.enqueued, handoff.cancelled, handoff.closed),
            (0, 2, 2),
            "{handoff:?}"
        );
        assert!(closed_order(&dir, &c) < closed_order(&dir, &p));
        for session in [&p, &c] {
            assert_eq!(cancel_cause(&dir, session, 1).as_deref(), Some("close"));
            assert!(submitted_at(&engine, session, 1).await.is_null());
        }
        let row = engine.store.root(&root_id(&root)).await.unwrap().unwrap();
        assert_eq!(row.state, RootState::Closed);
        let result = row.close_result.unwrap();
        assert_eq!(
            (
                &result["state"],
                &result["recovered"],
                &result["closed_sessions"]
            ),
            (&json!("closed"), &json!(true), &json!(2)),
            "{result}"
        );
        assert!(
            op_row(&engine, TreeOpLookup::Open(root_id(&root)))
                .await
                .is_none()
        );
        let raw = json!({"root":root,"handle":ROOT_HANDLE});
        assert_eq!(tree_close(&engine, &raw).await.unwrap(), result);
        assert_eq!(engine.tree_operations(), 0);
    });
}

/// Ownership §8.2 step 2, roadmap O4 restart with only queued work: a tree
/// close of session N whose captured child and N itself each hold only a
/// queued turn completes at startup: the queued turns are cancelled with
/// cause `close` before the restart close helper runs, with no startup
/// failure, the child closes before N, and the operation completes.
#[test]
fn restart_completes_a_session_node_close_with_only_queued_work() {
    let Some(dir) = child("tree_ops::restart_completes_a_session_node_close_with_only_queued_work")
    else {
        return;
    };
    run(async {
        let (n, c) = {
            let engine = open(&dir);
            let root = open_root(&engine, 2).await;
            let n = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
            let c = spawn_under(&engine, (n.as_str(), P_HANDLE), A_HANDLE).await;
            commit_intent(
                &engine,
                Node::Session(n.clone()),
                TreeOpKind::Close(CloseMode::Graceful),
                None,
            )
            .await;
            (n, c)
        };
        let engine = open(&dir);
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!((handoff.cancelled, handoff.closed), (2, 2), "{handoff:?}");
        assert!(closed_order(&dir, &c) < closed_order(&dir, &n));
        assert_eq!(cancel_cause(&dir, &n, 1).as_deref(), Some("close"));
        let raw = json!({"session":n,"handle":P_HANDLE,"tree":true});
        let result = tree_close(&engine, &raw).await.unwrap();
        // N is closed with no open descendant: its stored close result.
        assert_eq!(result["session_id"], n.as_str(), "{result}");
        let open: i64 = db(&dir)
            .query_row(
                "SELECT count(*) FROM tree_ops WHERE done_ms IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(open, 0);
    });
}

/// Ownership §8.2, roadmap O4 restart after partial cancellation: a tree
/// cancel accepted before a crash, one of whose queued targets a plain
/// `cancel` ended, completes at the next start from its captured targets,
/// `recovered: true`; its key replays that result.
#[test]
fn restart_rebuilds_a_partial_tree_cancel_from_its_targets() {
    let Some(dir) = child("tree_ops::restart_rebuilds_a_partial_tree_cancel_from_its_targets")
    else {
        return;
    };
    run(async {
        let raw = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true,"op_key":"k-r"});
        let (root, a, b) = {
            let engine = open(&dir);
            let root = open_root(&engine, 1).await;
            let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
            let b = spawn_under(&engine, (&root, ROOT_HANDLE), B_HANDLE).await;
            let identity = retry_identity(
                &raw(&root).to_string(),
                &hash_handle(ROOT_HANDLE).unwrap(),
                None,
            )
            .unwrap();
            let key = TreeOpKey {
                op_key: "k-r".to_owned(),
                identity,
            };
            commit_intent(
                &engine,
                Node::Root(root_id(&root)),
                TreeOpKind::Cancel,
                Some(key),
            )
            .await;
            let plain = json!({"session":a,"handle":A_HANDLE,"turn":1});
            engine
                .cancel(serde_json::from_value(plain).unwrap())
                .await
                .unwrap();
            (root, a, b)
        };
        let engine = open(&dir);
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        assert_eq!((handoff.enqueued, handoff.cancelled), (0, 1), "{handoff:?}");
        for session in [&a, &b] {
            assert_eq!(cancel_cause(&dir, session, 1).as_deref(), Some("cancel"));
        }
        let result = tree_cancel(&engine, &raw(&root)).await.unwrap();
        assert_eq!(result["recovered"], true, "{result}");
        assert_eq!(
            result["targets"],
            json!({"queued":2,"running":0}),
            "{result}"
        );
        assert_eq!(result["outcomes"]["cancelled"], 2, "{result}");
        assert_eq!(result["cleanup"], "quiescent", "{result}");
    });
}

/// The number of `session.closed` events of `session`.
fn closed_events(root: &Path, session: &SessionId) -> i64 {
    db(root)
        .query_row(
            "SELECT count(*) FROM events WHERE session_id=?1 AND type='session.closed'",
            [session.as_str()],
            |row| row.get(0),
        )
        .unwrap()
}

/// Ownership §3.10, §8.2, roadmap O4 restart with N already closed, both
/// crash windows, and the closed-node rule live. (a) A forced stop closed
/// the selected session N1 while a tree close of N1 was open with its
/// child C1 open: startup closes C1, does not run the close helper for N1,
/// and completes the operation. (b) Every session of N2's tree close had
/// closed when the daemon crashed before the operation's completion:
/// startup closes nothing and completes it. In neither does startup fail
/// or N close twice. Then a tree close of N3, force-closed with its child
/// C3 open and no operation, starts one that closes C3 and leaves N3
/// `closed`.
#[test]
fn restart_with_the_node_already_closed_finishes_its_descendants() {
    let Some(dir) =
        child("tree_ops::restart_with_the_node_already_closed_finishes_its_descendants")
    else {
        return;
    };
    run(async {
        let (trees, n3_root) = {
            let engine = open(&dir);
            let mut trees = Vec::new();
            for _ in 0..3 {
                let root = open_root(&engine, 2).await;
                let n = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
                let c = spawn_under(&engine, (n.as_str(), P_HANDLE), A_HANDLE).await;
                trees.push((root, n, c));
            }
            for (_, n, _) in &trees[..2] {
                commit_intent(
                    &engine,
                    Node::Session(n.clone()),
                    TreeOpKind::Close(CloseMode::Graceful),
                    None,
                )
                .await;
            }
            engine.request_stop(&super::force()).await.unwrap();
            // The forced stop closes N1, N2 and C2, and N3; C1 and C3 stay
            // open with their queued turns.
            for session in [&trees[0].1, &trees[1].2, &trees[1].1, &trees[2].1] {
                dispatch(&engine, session).await;
                assert!(session_closed(&engine, session).await);
            }
            let n3_root = trees[2].0.clone();
            (trees, n3_root)
        };
        let engine = Arc::new(open(&dir));
        engine.recover().await.unwrap();
        let handoff = engine.hand_off_queued().await.unwrap();
        // C1's queued turn and C1 itself; C3's head is new dispatch work.
        assert_eq!(
            (handoff.cancelled, handoff.closed, handoff.enqueued),
            (1, 1, 1),
            "{handoff:?}"
        );
        let (_, n1, c1) = &trees[0];
        assert_eq!(cancel_cause(&dir, c1, 1).as_deref(), Some("close"));
        assert!(session_closed(&engine, c1).await);
        assert!(closed_order(&dir, n1) < closed_order(&dir, c1));
        for (root, n, _) in &trees[..2] {
            assert_eq!(closed_events(&dir, n), 1, "{n} closed once");
            assert!(
                op_row(&engine, TreeOpLookup::Open(root_id(root)))
                    .await
                    .is_none()
            );
            let raw = json!({"session":n,"handle":P_HANDLE,"tree":true});
            let replayed = tree_close(&engine, &raw).await.unwrap();
            assert_eq!(replayed["session_id"], n.as_str(), "{replayed}");
        }
        let results: Vec<Value> = db(&dir)
            .prepare("SELECT result FROM tree_ops ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(|text| serde_json::from_str(&text.unwrap()).unwrap())
            .collect();
        for result in &results {
            assert_eq!(
                (
                    &result["state"],
                    &result["recovered"],
                    &result["closed_sessions"]
                ),
                (&json!("closed"), &json!(true), &json!(2)),
                "{result}"
            );
        }
        // The closed-node rule, live: N3 is closed, C3 open.
        let (_, n3, c3) = &trees[2];
        let raw = json!({"session":n3,"handle":P_HANDLE,"tree":true});
        let (closed, server) = tokio::join!(tree_close(&engine, &raw), async {
            until(|| engine.tree_operations() == 1).await;
            serve_starts(&engine)
        });
        let closed = closed.unwrap();
        assert_eq!(closed["state"], "closed", "{closed}");
        assert_eq!(closed["recovered"], false, "{closed}");
        assert!(session_closed(&engine, c3).await);
        assert_eq!(cancel_cause(&dir, c3, 1).as_deref(), Some("close"));
        assert!(submitted_at(&engine, c3, 1).await.is_null());
        assert_eq!(closed_events(&dir, n3), 1);
        let row = engine
            .store
            .root(&root_id(&n3_root))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.state, RootState::Open);
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.4, §3.8, roadmap O4 replay precedence: a keyed spawn
/// replays its original receipt while a tree close covers its parent (the
/// root) and again after the root closed; an unkeyed spawn is refused in
/// both, `session_closed` naming `parent` (§3.4 step 1: the root is no
/// longer `open`).
#[test]
fn a_keyed_spawn_replays_while_covered_and_after_its_root_closed() {
    let Some(dir) =
        child("tree_ops::a_keyed_spawn_replays_while_covered_and_after_its_root_closed")
    else {
        return;
    };
    run(async {
        let engine = Arc::new(open(&dir));
        let root = open_root(&engine, 1).await;
        let mut raw = spawn_raw(&root, ROOT_HANDLE, A_HANDLE);
        raw["idempotency_key"] = json!("k-spawn");
        let keyed = || async {
            let params = serde_json::from_value(raw.clone()).unwrap();
            engine.spawn(params, &raw.to_string()).await
        };
        let first = keyed().await.unwrap();
        let session = first.enqueued.as_ref().unwrap().0.clone();
        engine
            .faults
            .hold_before_closed
            .store(true, Ordering::Release);
        let close = json!({"root":root,"handle":ROOT_HANDLE});
        let (closed, server) = tokio::join!(tree_close(&engine, &close), async {
            until(|| engine.tree_operations() == 1).await;
            let server = serve_starts(&engine);
            engine.faults.granted.notified().await;
            let replayed = keyed().await.unwrap();
            assert_eq!(
                replayed.receipt, first.receipt,
                "covered: the original receipt"
            );
            let refused = spawn_refused(&engine, (&root, ROOT_HANDLE)).await;
            // A spawn under the closing root is refused from acceptance on.
            assert_eq!(refused.kind, "session_closed", "{:?}", refused.data());
            assert_eq!(refused.data()["field"], "parent", "{:?}", refused.data());
            engine.faults.release.notify_one();
            server
        });
        assert_eq!(closed.unwrap()["state"], "closed");
        assert!(session_closed(&engine, &session).await);
        let replayed = keyed().await.unwrap();
        assert_eq!(
            replayed.receipt, first.receipt,
            "closed: the original receipt"
        );
        let refused = spawn_refused(&engine, (&root, ROOT_HANDLE)).await;
        assert_eq!(refused.kind, "session_closed", "{:?}", refused.data());
        assert_eq!(refused.data()["field"], "parent", "{:?}", refused.data());
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Inserts a server anchor with a link to `session`'s turn 1: its absence
/// proved, or not.
fn link_server_anchor(dir: &Path, id: &str, session: &SessionId, proved: bool) {
    let db = db(dir);
    db.execute(
        "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_server,uid,boot_id,
             pid_namespace,phase,record_version,absence_time)
         VALUES(?1,'g','m','/nonexistent',?1,0,'b','n','identified',1,?2)",
        rusqlite::params![id, proved.then_some("2026-01-01T00:00:00.000Z")],
    )
    .unwrap();
    db.execute(
        "INSERT INTO server_turns(session_id,turn,anchor_id) VALUES(?1,1,?2)",
        rusqlite::params![session.as_str(), id],
    )
    .unwrap();
}

/// Cancels `session`'s queued turn 1 with a plain `cancel`, so no
/// dispatcher launches it (a failed launch here leaves its own evidence).
async fn drop_queued(engine: &Engine, session: &SessionId, handle: &str) {
    let plain = json!({"session":session,"handle":handle,"turn":1});
    let cancelled = engine
        .cancel(serde_json::from_value(plain).unwrap())
        .await
        .unwrap();
    assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
}

/// Ownership §3.9–§3.11, roadmap O4 cleanup: outstanding cleanup evidence
/// in tree results. A proved-absent link is not evidence: a root close over
/// it is `quiescent`. An unproven link is: a tree cancel of the root
/// reports `cleanup: quiescent` (it stopped nothing) with the session
/// under `prior_uncertain`, a tree cancel of the session node itself
/// reports none (descendants only), a tree close of that leaf node is
/// `uncertain` naming it, and once it is closed a root close still names
/// it. More than 4,096 unrelated unproven anchors exhaust the scan: a root
/// close is then `uncertain` with `uncertain_incomplete` and no session.
#[test]
fn tree_results_report_outstanding_cleanup_evidence() {
    let Some(dir) = child("tree_ops::tree_results_report_outstanding_cleanup_evidence") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let close_root = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":500});
        // A proved-absent link, and an unproven one; no turn launches.
        let proved = open_root(&engine, 1).await;
        let c = spawn_under(&engine, (&proved, ROOT_HANDLE), A_HANDLE).await;
        drop_queued(&engine, &c, A_HANDLE).await;
        link_server_anchor(&dir, "a-proved", &c, true);
        let root = open_root(&engine, 1).await;
        let u = spawn_under(&engine, (&root, ROOT_HANDLE), B_HANDLE).await;
        drop_queued(&engine, &u, B_HANDLE).await;
        link_server_anchor(&dir, "a-unproven", &u, false);
        let server = serve_starts(&engine);
        let closed = tree_close(&engine, &close_root(&proved)).await.unwrap();
        assert_eq!(closed["cleanup"], "quiescent", "{closed}");
        assert_eq!(closed["uncertain_total"], 0, "{closed}");
        let cancel = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let cancelled = tree_cancel(&engine, &cancel).await.unwrap();
        assert_eq!(cancelled["cleanup"], "quiescent", "{cancelled}");
        assert_eq!(
            cancelled["prior_uncertain"],
            json!({"sessions":[u.as_str()],"total":1,"incomplete":false})
        );
        let leaf = json!({"session":u,"handle":B_HANDLE,"tree":true,"wait":true});
        let cancelled = tree_cancel(&engine, &leaf).await.unwrap();
        assert_eq!(
            cancelled["prior_uncertain"],
            json!({"sessions":[],"total":0,"incomplete":false})
        );
        let leaf = json!({"session":u,"handle":B_HANDLE,"tree":true,"deadline_ms":500});
        let closed = tree_close(&engine, &leaf).await.unwrap();
        assert_eq!(
            (&closed["cleanup"], &closed["uncertain_sessions"]),
            (&json!("uncertain"), &json!([u.as_str()])),
            "{closed}"
        );
        let cancelled = tree_cancel(&engine, &cancel).await.unwrap();
        assert_eq!(
            cancelled["prior_uncertain"]["sessions"],
            json!([u.as_str()])
        );
        let closed = tree_close(&engine, &close_root(&root)).await.unwrap();
        assert_eq!(
            (
                &closed["cleanup"],
                &closed["uncertain_sessions"],
                &closed["uncertain_total"]
            ),
            (&json!("uncertain"), &json!([u.as_str()]), &json!(1)),
            "{closed}"
        );
        // Unrelated evidence past the scan bound, sorted before any other.
        let other = open_root(&engine, 1).await;
        {
            let mut db = db(&dir);
            let tx = db.transaction().unwrap();
            for n in 0..=via_store::EVIDENCE_SCAN {
                tx.execute(
                    "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_server,
                         uid,boot_id,pid_namespace,phase,record_version)
                     VALUES(?1,'g','m','/nonexistent',?1,0,'b','n','identified',1)",
                    [format!("0-unrelated-{n:05}")],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let closed = tree_close(&engine, &close_root(&other)).await.unwrap();
        assert_eq!(
            (
                &closed["cleanup"],
                &closed["uncertain_incomplete"],
                &closed["uncertain_sessions"]
            ),
            (&json!("uncertain"), &json!(true), &json!([])),
            "{closed}"
        );
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Fix rounds 4 and 5 #3 (runtime §2, §7; ownership §3.8, §8.2): a tree
/// cancel owner task that panics while it holds its queued target is
/// supervised as a deadline timer is. It latches `commit_uncertain` at
/// daemon scope, once; final shutdown reports one failed task. Its waiter
/// and a join get `store_error`; the intent stays open in Store. The
/// target goes back to `Waiting`, and its dispatcher, under the latch,
/// neither submits it nor tries another cancellation (the one failure stays
/// the only one recorded). The next start's replay finishes the operation,
/// the target never submitted. `after_commit`: the panic comes after the
/// target's terminal commit, before the turn leaves the queue; else before
/// its cancellation reads anything.
fn a_panicked_owner_latches_and_replay_finishes(dir: &Path, after_commit: bool) {
    run(async {
        let raw = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true,"op_key":"k-p"});
        let (root, a) = {
            let engine = open(dir);
            let root = open_root(&engine, 1).await;
            let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
            if after_commit {
                engine
                    .faults
                    .panic_after_cancel_commit
                    .store(1, Ordering::Release);
            } else {
                engine.faults.owner_panics.store(1, Ordering::Release);
            }
            let answered = |raw: Value| {
                let engine = &engine;
                async move {
                    tokio::time::timeout(Duration::from_secs(10), tree_cancel(engine, &raw))
                        .await
                        .expect("the operation is answered")
                        .unwrap_err()
                }
            };
            assert_eq!(answered(raw(&root)).await.kind, ApiError::STORE.kind);
            assert!(engine.store_failed());
            let latched = || {
                let status = engine.store_failure_status().unwrap();
                (
                    status["kind"].clone(),
                    status["scope"].clone(),
                    status["count"].clone(),
                )
            };
            let once = (json!("commit_uncertain"), json!("daemon"), json!(1));
            assert_eq!(latched(), once);
            let row = op_row(&engine, TreeOpLookup::Open(root_id(&root)))
                .await
                .expect("the intent stays open");
            assert!(row.done_ms.is_none());
            assert_eq!(answered(raw(&root)).await.kind, ApiError::STORE.kind);
            // The latch's force path: no grant, and no second cancellation.
            dispatch(&engine, &a).await;
            let submitted: bool = db(dir)
                .query_row(
                    "SELECT submitted_at IS NOT NULL FROM turns WHERE session_id=?1 AND number=1",
                    [a.as_str()],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!submitted);
            let committed = cancel_cause(dir, &a, 1);
            assert_eq!(committed.is_some(), after_commit, "{committed:?}");
            assert_eq!(latched(), once);
            let report = super::shutdown(&engine).await;
            assert_eq!(report.failed_tasks, 1, "{report:?}");
            (root, a)
        };
        let engine = open(dir);
        engine.recover().await.unwrap();
        engine.hand_off_queued().await.unwrap();
        let result = tree_cancel(&engine, &raw(&root)).await.unwrap();
        assert_eq!(
            (&result["state"], &result["recovered"], &result["targets"]),
            (
                &json!("done"),
                &json!(true),
                &json!({"queued":1,"running":0})
            ),
            "{result}"
        );
        assert_eq!(result["outcomes"]["cancelled"], 1, "{result}");
        assert_eq!(cancel_cause(dir, &a, 1).as_deref(), Some("cancel"));
        assert!(submitted_at(&engine, &a, 1).await.is_null());
        assert!(!engine.store_failed());
    });
}

#[test]
fn an_owner_panic_before_its_write_latches_and_replay_finishes() {
    if let Some(dir) =
        child("tree_ops::an_owner_panic_before_its_write_latches_and_replay_finishes")
    {
        a_panicked_owner_latches_and_replay_finishes(&dir, false);
    }
}

#[test]
fn an_owner_panic_after_its_commit_latches_and_replay_finishes() {
    if let Some(dir) =
        child("tree_ops::an_owner_panic_after_its_commit_latches_and_replay_finishes")
    {
        a_panicked_owner_latches_and_replay_finishes(&dir, true);
    }
}

/// Fix round 4 #5 (C1 §3.18 check order, §3.6): a close's `deadline_ms: 0`
/// is refused only after the node exists, the handle authenticates and a
/// session node is in a tree, as a plain close's is after its handle.
#[test]
fn a_zero_close_deadline_is_checked_after_the_node_and_its_handle() {
    let Some(dir) =
        child("tree_ops::a_zero_close_deadline_is_checked_after_the_node_and_its_handle")
    else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let outside = super::new_session(&engine).await;
        let refused = |raw: Value| {
            let engine = &engine;
            async move {
                let error = tree_close(engine, &raw).await.unwrap_err();
                let field = error.named.as_ref().and_then(|named| named.field.clone());
                (error.kind, field.map(std::borrow::Cow::into_owned))
            }
        };
        let named = |kind: &'static str, field: Option<&str>| (kind, field.map(str::to_owned));
        for (raw, expected) in [
            (
                json!({"root":"r_000000000000","handle":ROOT_HANDLE,"deadline_ms":0}),
                named(ApiError::ROOT_NOT_FOUND.kind, None),
            ),
            (
                json!({"session":"s_000000000000","handle":A_HANDLE,"tree":true,"deadline_ms":0}),
                named(ApiError::SESSION_NOT_FOUND.kind, None),
            ),
            (
                json!({"root":root,"handle":A_HANDLE,"deadline_ms":0}),
                named(ApiError::INVALID_HANDLE.kind, None),
            ),
            (
                json!({"session":a,"handle":B_HANDLE,"tree":true,"deadline_ms":0}),
                named(ApiError::INVALID_HANDLE.kind, None),
            ),
            (
                json!({"session":outside,"handle":super::HANDLE,"tree":true,"deadline_ms":0}),
                named(ApiError::INVALID_PARAMS.kind, Some("session")),
            ),
            (
                json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":0}),
                named(ApiError::INVALID_PARAMS.kind, None),
            ),
            (
                json!({"session":a,"handle":A_HANDLE,"tree":true,"deadline_ms":0}),
                named(ApiError::INVALID_PARAMS.kind, None),
            ),
        ] {
            assert_eq!(refused(raw.clone()).await, expected, "{raw}");
        }
        assert!(!engine.store_failed());
    });
}

/// Fix round 4 #2 (ownership §3.9, §3.11; C1 §3.18): a running target's
/// cleanup comes from its durable evidence, never from an absent `cancel`.
/// A dispatched turn (its launch fails here: no vendor runs) is held at
/// `core.run.settling` with an anchor of its own whose absence is not
/// proved. A tree cancel accepted then sends it no order; its early reply
/// has the complete C1 §3.18 shape. The turn ends `failed` with
/// `cancel: null`, and the result's `cleanup` is `uncertain`.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_target_settled_without_a_cancel_reports_its_own_cleanup_evidence() {
    let Some(dir) =
        child("tree_ops::a_target_settled_without_a_cancel_reports_its_own_cleanup_evidence")
    else {
        return;
    };
    let points = super::pause_first(&dir, "core.run.settling");
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let server = serve_starts(&engine);
        until(|| super::acked(&points, "core.run.settling", 1)).await;
        db(&dir)
            .execute(
                "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,
                     owner_turn,uid,boot_id,pid_namespace,phase,record_version)
                 VALUES('a-turn','g','m','/nonexistent',?1,1,0,'b','n','identified',1)",
                [a.as_str()],
            )
            .unwrap();
        let cancel = json!({"root":root,"handle":ROOT_HANDLE,"tree":true});
        let early = tree_cancel(&engine, &cancel).await.unwrap();
        let operation = early["operation"].clone();
        assert!(operation.is_u64(), "{early}");
        assert_eq!(
            early,
            json!({"operation":operation,"node":root,"state":"running",
                "targets":{"queued":0,"running":1},"cleanup":"pending","recovered":false})
        );
        super::release_point(&points, "core.run.settling", 1);
        let mut wait = cancel.clone();
        wait["wait"] = json!(true);
        let result = tree_cancel(&engine, &wait).await.unwrap();
        assert_eq!(result["operation"], operation, "{result}");
        assert_eq!(
            result["turns"],
            json!([{"turn":format!("{a}/1"),"state":"failed","cancel":null}]),
            "{result}"
        );
        assert_eq!(result["cleanup"], "uncertain", "{result}");
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Arms `point` to fail every hit from its first on.
#[cfg(feature = "test-failpoints")]
fn fail_persistent(dir: &Path, point: &str) -> std::path::PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    let points = dir.join("failpoints");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&points)
        .unwrap();
    let command =
        json!({"token":super::FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io","persist":true});
    std::fs::write(points.join(format!("{point}.json")), command.to_string()).unwrap();
    via_store::failpoint::activate(&points, super::FAILPOINT_TOKEN).unwrap();
    points.join(format!("{point}.json"))
}

/// Ownership §3.8, §8.4, §8.5, roadmap O4 failure: an operation metadata
/// write known not committed is tried exactly twice, then errors the
/// operation: the waiting request and a later join get `store_error` naming
/// it, root `status` reports `operation.error: "store"`, the intent and its
/// fences stay, it is still unfinished work for idle exit and drain, and
/// the next start replays it.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_twice_failed_metadata_write_errors_the_operation() {
    let Some(dir) = child("tree_ops::a_twice_failed_metadata_write_errors_the_operation") else {
        return;
    };
    let command = fail_persistent(&dir, "store.commit.tree_op_done");
    run(async {
        let raw = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let root = {
            let engine = open(&dir);
            let root = open_root(&engine, 1).await;
            spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
            let error = tree_cancel(&engine, &raw(&root)).await.unwrap_err();
            assert_eq!(error.kind, "store_error");
            assert_eq!(
                error.data()["operation_state"],
                "open",
                "{:?}",
                error.data()
            );
            assert!(error.data()["operation"].is_i64(), "{:?}", error.data());
            let joined = tree_cancel(&engine, &raw(&root)).await.unwrap_err();
            assert_eq!(joined.data(), error.data());
            let status = engine
                .status(serde_json::from_value(json!({"root":root})).unwrap())
                .await
                .unwrap();
            assert_eq!(status["operation"]["error"], "store", "{status}");
            let refused = spawn_refused(&engine, (&root, ROOT_HANDLE)).await;
            assert_eq!(refused.data()["reason"], "tree_operation");
            assert!(!engine.store_failed(), "a scoped failure");
            let points = dir.join("failpoints");
            let attempt = |n: u32| points.join(format!("store.commit.tree_op_done.{n}.ack"));
            assert!(
                attempt(1).exists() && attempt(2).exists() && !attempt(3).exists(),
                "exactly two attempts"
            );
            assert_eq!(engine.tree_operations(), 1, "its intent stays open");
            assert_eq!(engine.closing_sessions(), 0);
            root
        };
        std::fs::remove_file(&command).unwrap();
        let engine = open(&dir);
        engine.recover().await.unwrap();
        engine.hand_off_queued().await.unwrap();
        assert!(
            op_row(&engine, TreeOpLookup::Open(root_id(&root)))
                .await
                .is_none()
        );
        let status = engine
            .status(serde_json::from_value(json!({"root":root})).unwrap())
            .await
            .unwrap();
        assert!(status["operation"].is_null(), "{status}");
        let replayed = tree_cancel(&engine, &raw(&root)).await.unwrap();
        assert_eq!(replayed["recovered"], false, "a new operation: {replayed}");
    });
}

/// Ownership §3.8, roadmap O4 failure: a failed turn write inside an
/// operation follows runtime §7 unchanged. A tree cancel's commit of a
/// queued target's cancellation fails once, known not committed: the claim
/// rolls back to `Waiting` as a plain `cancel`'s does, the submission gate
/// refuses the head (the operation still covers it) and its dispatcher
/// commits it `cancelled`; the operation completes with that outcome and
/// nothing latches.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_failed_cancel_commit_inside_an_operation_follows_runtime_7() {
    use std::os::unix::fs::DirBuilderExt;
    let Some(dir) = child("tree_ops::a_failed_cancel_commit_inside_an_operation_follows_runtime_7")
    else {
        return;
    };
    let points = dir.join("failpoints");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&points)
        .unwrap();
    let command = json!({"token":super::FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io"});
    std::fs::write(points.join("store.commit.cancel.json"), command.to_string()).unwrap();
    via_store::failpoint::activate(&points, super::FAILPOINT_TOKEN).unwrap();
    run(async {
        let engine = Arc::new(open(&dir));
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let (result, server) = tokio::join!(tree_cancel(&engine, &raw), async {
            until(|| engine.tree_operations() == 1).await;
            until_async(|| async { points.join("store.commit.cancel.1.ack").exists() }).await;
            serve_starts(&engine)
        });
        let result = result.unwrap();
        assert_eq!(result["outcomes"]["cancelled"], 1, "{result}");
        assert_eq!(
            result["targets"],
            json!({"queued":1,"running":0}),
            "{result}"
        );
        assert_eq!(cancel_cause(&dir, &a, 1).as_deref(), Some("cancel"));
        assert!(submitted_at(&engine, &a, 1).await.is_null());
        server.abort();
        assert!(
            !engine.store_failed(),
            "a known-not-committed cancel never latches"
        );
    });
}

/// Ownership §3.8, roadmap O4 failure: an operation metadata write known
/// not committed once is retried, and the retry's success completes the
/// operation: one failed attempt, the result, nothing errored or latched.
#[cfg(feature = "test-failpoints")]
#[test]
fn a_once_failed_metadata_write_completes_on_its_retry() {
    use std::os::unix::fs::DirBuilderExt;
    let Some(dir) = child("tree_ops::a_once_failed_metadata_write_completes_on_its_retry") else {
        return;
    };
    let points = dir.join("failpoints");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&points)
        .unwrap();
    let command = json!({"token":super::FAILPOINT_TOKEN,"occurrence":1,"action":"fail_io"});
    std::fs::write(
        points.join("store.commit.tree_op_done.json"),
        command.to_string(),
    )
    .unwrap();
    via_store::failpoint::activate(&points, super::FAILPOINT_TOKEN).unwrap();
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let result = tree_cancel(&engine, &raw).await.unwrap();
        assert_eq!(result["state"], "done", "{result}");
        assert_eq!(result["outcomes"]["cancelled"], 1, "{result}");
        assert!(points.join("store.commit.tree_op_done.1.ack").exists());
        assert!(!points.join("store.commit.tree_op_done.2.ack").exists());
        let row = op_row(&engine, TreeOpLookup::Key(root_id(&root), String::new())).await;
        assert!(row.is_none());
        assert!(
            op_row(&engine, TreeOpLookup::Open(root_id(&root)))
                .await
                .is_none(),
            "done committed"
        );
        assert_eq!(engine.tree_operations(), 0);
        assert!(!engine.store_failed());
    });
}

/// Ends `session`'s turn 1 `unknown`, with its notice, as a tree
/// session's terminal is: the session is idle.
async fn idle(engine: &Engine, session: &SessionId) {
    end_turn_one(engine, session, None).await;
    end_unknown(engine, (session, 1), (Value::Null, None), json!({})).await;
}

/// Real time a [`Still`] or a [`spin_until`] lasts at most: a liveness cap
/// for a stuck test, never part of what a test measures.
const CAP: Duration = Duration::from_secs(10);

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
/// own thread: Tokio does not auto-advance while a blocking task runs. Only
/// the test's `advance` moves the clock meanwhile.
struct Still {
    stop: std::sync::mpsc::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}

impl Still {
    fn hold() -> Self {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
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

/// Yields until `ready`, so other tasks run, without moving the clock.
async fn spin_until(mut ready: impl FnMut() -> bool) {
    let started = std::time::Instant::now();
    while !ready() {
        assert!(started.elapsed() < CAP, "the condition was never reached");
        tokio::task::yield_now().await;
    }
}

/// Waits for `notify`, within a bound.
async fn notified(notify: &tokio::sync::Notify) {
    tokio::time::timeout(CAP, notify.notified())
        .await
        .expect("notified");
}

/// Tree `wait` reads so far that found a subtree unsettled.
fn unsettled_reads(engine: &Engine) -> usize {
    engine.faults.tree_wait_unsettled.load(Ordering::Acquire)
}

/// A tree `wait` on the paused clock held still; `then` runs once the wait
/// read the subtree unsettled and waits for a change.
async fn wait_then(
    engine: &Engine,
    raw: Value,
    then: impl Future<Output = ()>,
) -> Result<Value, ApiError> {
    let before = unsettled_reads(engine);
    let (reply, ()) = tokio::join!(wait_tree(engine, raw), async {
        spin_until(|| unsettled_reads(engine) > before).await;
        then.await;
    });
    reply
}

/// The tree `wait`'s recheck: a reply before it came from a wake.
const RECHECK: Duration = Duration::from_secs(5);

/// Ownership §3.7, roadmap O4 tree `wait`, on a paused clock held still:
/// the wait wakes on the commit of the last descendant terminal, before any
/// recheck could run; a session node's own running turn never blocks it;
/// an open operation alone, with no queued or running turn, keeps the
/// subtree unsettled (`wait_timeout` with `{queued: 0, running: 0}`), and
/// its `done` commit wakes the wait.
#[test]
fn tree_wait_wakes_on_commits_and_counts_an_open_operation() {
    let Some(dir) = child("tree_ops::tree_wait_wakes_on_commits_and_counts_an_open_operation")
    else {
        return;
    };
    paused(async {
        let engine = open(&dir);
        let root = open_root(&engine, 2).await;
        let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
        end_turn_one(&engine, &p, None).await;
        let a = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
        let b = spawn_under(&engine, (p.as_str(), P_HANDLE), B_HANDLE).await;
        end_turn_one(&engine, &a, None).await;
        end_turn_one(&engine, &b, None).await;
        let still = Still::hold();
        let short = json!({"session":p,"tree":true,"timeout_ms":1000});
        let error = wait_then(&engine, short.clone(), async {
            tokio::time::advance(Duration::from_secs(1)).await;
        })
        .await
        .unwrap_err();
        assert_eq!(
            (
                error.kind,
                error.data()["queued"].clone(),
                error.data()["running"].clone()
            ),
            ("wait_timeout", json!(0), json!(2)),
            "{:?}",
            error.data()
        );
        let started = tokio::time::Instant::now();
        let node = json!({"session":p,"tree":true,"timeout_ms":60_000});
        let settled = wait_then(&engine, node, async {
            end_unknown(&engine, (&a, 1), (Value::Null, None), json!({})).await;
            end_unknown(&engine, (&b, 1), (Value::Null, None), json!({})).await;
        })
        .await
        .unwrap();
        assert!(started.elapsed() < RECHECK, "woken by the commit");
        assert_eq!(settled["settled"], true, "{settled}");
        assert_eq!(settled["open_sessions"], 2, "{settled}");
        assert_eq!(
            settled["latest"],
            json!({"completed":0,"failed":0,"cancelled":0,"unknown":2})
        );
        assert_eq!(settled["mailbox"]["head"], 2, "{settled}");
        // P's own running turn blocks the root's subtree only.
        let error = wait_then(
            &engine,
            json!({"root":root,"tree":true,"timeout_ms":1000}),
            async {
                tokio::time::advance(Duration::from_secs(1)).await;
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error.data()["running"], 1, "{:?}", error.data());
        // An open operation alone keeps P's subtree unsettled.
        commit_intent(&engine, Node::Session(p.clone()), TreeOpKind::Cancel, None).await;
        let error = wait_then(&engine, short, async {
            tokio::time::advance(Duration::from_secs(1)).await;
        })
        .await
        .unwrap_err();
        assert_eq!(
            (
                error.kind,
                error.data()["queued"].clone(),
                error.data()["running"].clone()
            ),
            ("wait_timeout", json!(0), json!(0)),
            "{:?}",
            error.data()
        );
        let id = op_row(&engine, TreeOpLookup::Open(root_id(&root)))
            .await
            .unwrap()
            .id;
        let started = tokio::time::Instant::now();
        let node = json!({"session":p,"tree":true,"timeout_ms":60_000});
        let settled = wait_then(&engine, node, async {
            engine
                .store
                .commit_tree_op_done(id, json!({}), unix_ms())
                .await
                .unwrap();
        })
        .await
        .unwrap();
        assert!(started.elapsed() < RECHECK, "woken by the done commit");
        assert_eq!(settled["settled"], true, "{settled}");
        still.release().await;
    });
}

/// Ownership §3.8, roadmap O4 deadline: the operation deadline runs from
/// acceptance. A tree close blocked behind `admission` for 20 s of a 30 s
/// deadline still gets all 30 s, live and stored, once accepted.
#[test]
fn the_operation_deadline_runs_from_acceptance() {
    let Some(dir) = child("tree_ops::the_operation_deadline_runs_from_acceptance") else {
        return;
    };
    paused(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        // Nothing dispatches A: its close waits, the operation stays open.
        spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let still = Still::hold();
        let admission = engine.admission.lock().await;
        let request = tokio::spawn({
            let engine = Arc::clone(&engine);
            let raw = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":30_000});
            async move { tree_close(&engine, &raw).await }
        });
        notified(&engine.faults.tree_op_admission).await;
        tokio::time::advance(Duration::from_secs(20)).await;
        drop(admission);
        spin_until(|| engine.tree_operations() == 1).await;
        let left = engine
            .tree_op_deadline(&root_id(&root))
            .unwrap()
            .saturating_duration_since(tokio::time::Instant::now());
        assert!(left > Duration::from_secs(29), "{left:?} left of 30 s");
        let row = op_row(&engine, TreeOpLookup::Open(root_id(&root)))
            .await
            .unwrap();
        assert_eq!(row.deadline_ms - row.created_ms, 30_000);
        request.abort();
        still.release().await;
    });
}

/// Ownership §3.8, §3.10, roadmap O4 deadline "slow siblings share one
/// budget; an expired budget gives the expired-close behaviour", on a
/// paused clock: the owner is held before its second target until the
/// clock is past the stored deadline. The first target's cleanup is bounded
/// by the close allowance within the deadline; the second's by the
/// deadline itself, already passed when its close starts, so it closes at
/// once, with no fresh budget.
#[test]
fn a_target_reached_after_the_deadline_closes_at_once() {
    let Some(dir) = child("tree_ops::a_target_reached_after_the_deadline_closes_at_once") else {
        return;
    };
    paused(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let b = spawn_under(&engine, (&root, ROOT_HANDLE), B_HANDLE).await;
        idle(&engine, &a).await;
        idle(&engine, &b).await;
        let server = serve_starts(&engine);
        engine.faults.hold_before_target.store(2, Ordering::Release);
        let still = Still::hold();
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":10_000});
        let (closed, (deadline, released)) = tokio::join!(tree_close(&engine, &raw), async {
            notified(&engine.faults.granted).await;
            let deadline = engine.tree_op_deadline(&root_id(&root)).unwrap();
            tokio::time::advance(Duration::from_secs(11)).await;
            let released = tokio::time::Instant::now();
            engine.faults.release.notify_one();
            (deadline, released)
        });
        let closed = closed.unwrap();
        assert_eq!(closed["state"], "closed", "{closed}");
        assert_eq!(closed["closed_sessions"], 2, "{closed}");
        let cleanup = super::super::lock(&engine.faults.close_cleanup).clone();
        assert_eq!(cleanup.len(), 2, "{cleanup:?}");
        assert!(cleanup[0].1 < deadline, "the first within the deadline");
        assert_eq!(cleanup[1].1, deadline, "the second by the spent budget");
        assert!(cleanup[1].1 < released, "already passed at its close");
        assert!(session_closed(&engine, &a).await && session_closed(&engine, &b).await);
        server.abort();
        still.release().await;
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.8, roadmap O4 overlap: a joining `force` close reaches a
/// target's close pass whose queued-cancellation sweep is paused: the pass
/// reads its order again before cleanup and starts the driver close with
/// `force`, not the `graceful` mode it began with.
#[test]
fn a_joined_escalation_reaches_a_close_pass_paused_in_its_sweep() {
    let Some(dir) = child("tree_ops::a_joined_escalation_reaches_a_close_pass_paused_in_its_sweep")
    else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        let graceful = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":60_000});
        let force = json!({"root":root,"handle":ROOT_HANDLE,"mode":"force"});
        let mode = |engine: &Engine| {
            engine
                .slot(&a)
                .and_then(|slot| slot.close_task())
                .map(|task| task.mode)
        };
        let (first, (joined, server)) = tokio::join!(tree_close(&engine, &graceful), async {
            until(|| mode(&engine).is_some()).await;
            let server = serve_starts(&engine);
            // A's close pass holds before its sweep's first read.
            notified(&engine.faults.granted).await;
            let (joined, ()) = tokio::join!(tree_close(&engine, &force), async {
                until(|| mode(&engine) == Some(crate::CloseMode::Force)).await;
                engine.faults.release.notify_one();
            });
            (joined, server)
        });
        let first = first.unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        assert_eq!(joined.unwrap(), first);
        let cleanup = super::super::lock(&engine.faults.close_cleanup).clone();
        assert_eq!(cleanup.len(), 1, "{cleanup:?}");
        assert_eq!(cleanup[0].0, crate::CloseMode::Force);
        assert_eq!(cancel_cause(&dir, &a, 1).as_deref(), Some("close"));
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.9, roadmap O4 "cancel without `wait` replies once its
/// queued targets are cancelled": the early reply waits for each queued
/// target's cancellation owner, whichever it is: a dispatcher that claimed
/// the head (the order is `Ordered`), a plain `cancel` that owns it
/// (`Joined`), and the dispatcher after this owner's own cancellation
/// rolled back. Each reply comes after the target is `cancelled`; with no
/// running target left, it is the result.
#[test]
fn an_early_cancel_reply_waits_for_every_queued_target() {
    let Some(dir) = child("tree_ops::an_early_cancel_reply_waits_for_every_queued_target") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let cancel = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true});
        let settled = |reply: &Result<Value, ApiError>| {
            let reply = reply.as_ref().unwrap();
            assert_eq!(reply["state"], "done", "{reply}");
            assert_eq!(reply["outcomes"]["cancelled"], 1, "{reply}");
        };
        // A dispatcher claimed the head, held before its submission commit.
        let claimed_root = open_root(&engine, 1).await;
        let claimed = spawn_under(&engine, (&claimed_root, ROOT_HANDLE), A_HANDLE).await;
        let cancel_claimed_root = cancel(&claimed_root);
        engine
            .faults
            .hold_after_grant
            .store(true, Ordering::Release);
        let ((), reply) = tokio::join!(dispatch(&engine, &claimed), async {
            notified(&engine.faults.granted).await;
            engine
                .faults
                .hold_after_grant
                .store(false, Ordering::Release);
            let (reply, ()) = tokio::join!(tree_cancel(&engine, &cancel_claimed_root), async {
                notified(&engine.faults.tree_cancel_settling).await;
                engine.faults.release.notify_one();
            });
            reply
        });
        settled(&reply);
        assert_eq!(cancel_cause(&dir, &claimed, 1).as_deref(), Some("cancel"));
        // A plain cancel owns the queued turn, held before its first read.
        let joined_root = open_root(&engine, 1).await;
        let joined = spawn_under(&engine, (&joined_root, ROOT_HANDLE), A_HANDLE).await;
        engine
            .faults
            .hold_cancel_read
            .store(true, Ordering::Release);
        let plain = json!({"session":joined,"handle":A_HANDLE,"turn":1});
        let cancel_joined_root = cancel(&joined_root);
        let (plain, reply) = tokio::join!(
            engine.cancel(serde_json::from_value(plain).unwrap()),
            async {
                notified(&engine.faults.granted).await;
                let (reply, ()) = tokio::join!(tree_cancel(&engine, &cancel_joined_root), async {
                    notified(&engine.faults.tree_cancel_settling).await;
                    engine.faults.release.notify_one();
                });
                reply
            }
        );
        plain.unwrap();
        settled(&reply);
        // This owner's own cancellation fails, known not committed, and
        // rolls back: the dispatcher's gate refusal settles the head.
        let rolled_root = open_root(&engine, 1).await;
        let rolled = spawn_under(&engine, (&rolled_root, ROOT_HANDLE), A_HANDLE).await;
        engine.faults.cancel_fails.store(1, Ordering::Release);
        let cancel_rolled_root = cancel(&rolled_root);
        let (reply, server) = tokio::join!(tree_cancel(&engine, &cancel_rolled_root), async {
            notified(&engine.faults.tree_cancel_settling).await;
            serve_starts(&engine)
        });
        settled(&reply);
        assert_eq!(cancel_cause(&dir, &rolled, 1).as_deref(), Some("cancel"));
        assert!(submitted_at(&engine, &rolled, 1).await.is_null());
        server.abort();
        assert!(!engine.store_failed());
    });
}

/// Ownership §3.8, roadmap O4 joins: a join that read the operation open
/// while its owner committed `done` gets the committed result, never a
/// spurious `store_error`: an unkeyed join, a keyed one, and a joining
/// close whose escalation meets the completed row. The join holds
/// `admission` from its read; the owner commits `done` meanwhile.
#[test]
fn joins_at_completion_get_the_committed_result() {
    let Some(dir) = child("tree_ops::joins_at_completion_get_the_committed_result") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let unkeyed =
            |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true});
        let keyed = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"tree":true,"wait":true,"op_key":"k-1"});
        let graceful = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":60_000});
        let force = |root: &str| json!({"root":root,"handle":ROOT_HANDLE,"mode":"force"});
        for (first, join, close) in [
            (
                unkeyed as fn(&str) -> Value,
                unkeyed as fn(&str) -> Value,
                false,
            ),
            (keyed, keyed, false),
            (graceful, force, true),
        ] {
            let root = open_root(&engine, 1).await;
            let request = |raw: Value| {
                let engine = &engine;
                async move {
                    if close {
                        tree_close(engine, &raw).await
                    } else {
                        tree_cancel(engine, &raw).await
                    }
                }
            };
            engine
                .faults
                .hold_before_done
                .store(true, Ordering::Release);
            let (owned, joined) = tokio::join!(request(first(&root)), async {
                // The owner holds before its `done`.
                notified(&engine.faults.granted).await;
                engine
                    .faults
                    .hold_before_join
                    .store(true, Ordering::Release);
                let (joined, ()) = tokio::join!(request(join(&root)), async {
                    // The join holds `admission`, the row read open.
                    notified(&engine.faults.granted).await;
                    engine.faults.release.notify_one();
                    until_async(|| async {
                        op_row(&engine, TreeOpLookup::Open(root_id(&root)))
                            .await
                            .is_none()
                    })
                    .await;
                    engine.faults.release.notify_one();
                });
                joined
            });
            let owned = owned.unwrap();
            assert_eq!(joined.unwrap(), owned, "close {close}");
            assert_eq!(engine.tree_operations(), 0);
        }
        assert!(!engine.store_failed());
    });
}

/// A keyed steer's stored success under `raw`'s key, as a delivered steer
/// leaves it (C1 §3.4): its intent, then its outcome.
async fn store_delivered(
    engine: &Engine,
    session: &SessionId,
    (raw, handle): (&Value, &str),
    result: &Value,
) {
    let op_key = raw["op_key"].as_str().unwrap().to_owned();
    let identity = retry_identity(&raw.to_string(), &hash_handle(handle).unwrap(), None).unwrap();
    engine
        .store
        .commit_steer_intent(via_store::SteerIntent {
            session_id: session.clone(),
            op_key: op_key.clone(),
            identity,
        })
        .await
        .unwrap();
    let outcome = via_store::SteerOutcome {
        op_key,
        result: result.clone(),
    };
    engine
        .store
        .commit_steer_outcome(session, outcome)
        .await
        .unwrap();
}

/// Ownership §3.4, §3.8, roadmap O4 fences, steer: an open operation covers
/// every session below its node by ancestry, idle ones included, from its
/// committed intent on (here one with no owner task yet). A keyed steer is
/// looked up first: a stored success or refusal replays and another use of
/// its key is `idempotency_conflict`, while covered. A fresh keyed steer's
/// `tree_operation` refusal, with its operation, is its key's stored answer,
/// also after the operation ended. (The fake route takes no steer: an
/// unfenced steer is `unsupported_verb`.)
#[test]
fn the_steer_fence_follows_keyed_replay_and_covers_idle_descendants() {
    let Some(dir) =
        child("tree_ops::the_steer_fence_follows_keyed_replay_and_covers_idle_descendants")
    else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 2).await;
        let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
        idle(&engine, &p).await;
        let a = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
        idle(&engine, &a).await;
        let steer_raw = |session: &SessionId, handle: &str, key: Option<&str>| {
            let mut raw = json!({"session":session,"handle":handle,"text":"s"});
            if let Some(key) = key {
                raw["op_key"] = json!(key);
            }
            raw
        };
        // Before the operation: a stored refusal and a stored success.
        let refused = steer_raw(&p, P_HANDLE, Some("k-refused"));
        let error = super::steer(&engine, &refused).await.unwrap_err();
        assert_eq!(error.kind, "unsupported_verb");
        let delivered = steer_raw(&p, P_HANDLE, Some("k-delivered"));
        let success = json!({"turn":format!("{p}/1"),"delivery":"injected"});
        store_delivered(&engine, &p, (&delivered, P_HANDLE), &success).await;
        // An intent committed with no owner task: the fence is the Store's.
        commit_intent(
            &engine,
            Node::Root(root_id(&root)),
            TreeOpKind::Cancel,
            None,
        )
        .await;
        assert_eq!(engine.tree_operations(), 0);
        for (session, handle) in [(&p, P_HANDLE), (&a, A_HANDLE)] {
            let error = super::steer(&engine, &steer_raw(session, handle, None))
                .await
                .unwrap_err();
            assert_eq!(
                error.data()["reason"],
                "tree_operation",
                "{:?}",
                error.data()
            );
            assert_eq!(error.data()["operation"]["kind"], "cancel");
        }
        // Keyed steers replay first.
        let error = super::steer(&engine, &refused).await.unwrap_err();
        assert_eq!(error.kind, "unsupported_verb");
        assert_eq!(super::steer(&engine, &delivered).await.unwrap(), success);
        let mut other = delivered.clone();
        other["text"] = json!("other");
        let error = super::steer(&engine, &other).await.unwrap_err();
        assert_eq!(
            error.data()["kind2"],
            "idempotency_conflict",
            "{:?}",
            error.data()
        );
        // A fresh keyed steer's refusal is stored under its key.
        let fresh = steer_raw(&a, A_HANDLE, Some("k-fresh"));
        let error = super::steer(&engine, &fresh).await.unwrap_err();
        assert_eq!(
            error.data()["reason"],
            "tree_operation",
            "{:?}",
            error.data()
        );
        let operation = error.data()["operation"].clone();
        let stored = engine
            .store
            .keyed_operation(&a, "k-fresh")
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        assert_eq!(
            stored,
            json!({"refused":"admission_refused","reason":"tree_operation","operation":operation})
        );
        let id = op_row(&engine, TreeOpLookup::Open(root_id(&root)))
            .await
            .unwrap()
            .id;
        engine
            .store
            .commit_tree_op_done(id, json!({}), unix_ms())
            .await
            .unwrap();
        let error = super::steer(&engine, &fresh).await.unwrap_err();
        assert_eq!(error.data()["reason"], "tree_operation", "replayed");
        assert_eq!(error.data()["operation"], operation);
        let error = super::steer(&engine, &steer_raw(&a, A_HANDLE, None))
            .await
            .unwrap_err();
        assert_eq!(error.kind, "unsupported_verb", "the fence lifted");
        assert!(!engine.store_failed());
    });
}

/// Accepts a tree close of `raw` held just before its Store write, which
/// then waits behind Store's held writer while `backlog` passes. Returns
/// the deadline clock and the clock just before the backlog.
#[cfg(feature = "test-failpoints")]
async fn accepted_behind_a_held_writer(
    engine: &Arc<Engine>,
    (points, root): (&Path, &str),
    raw: Value,
    backlog: Duration,
) -> (i64, tokio::time::Instant) {
    use super::deadline::barriers::{READ, hold_writer, release};
    engine
        .faults
        .hold_tree_op_commit
        .store(true, Ordering::Release);
    let request = tokio::spawn({
        let engine = Arc::clone(engine);
        async move {
            let params = serde_json::from_value(raw.clone()).unwrap();
            engine
                .tree_close_accepted(params, &raw.to_string())
                .await
                .map(drop)
        }
    });
    notified(&engine.faults.granted).await;
    let read = hold_writer(engine, points, root).await;
    engine.faults.release.notify_one();
    // The Store write now waits behind the held read.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let before = (engine.trees.now_ms(), tokio::time::Instant::now());
    tokio::time::advance(backlog).await;
    release(points, READ, read);
    request.await.unwrap().unwrap();
    before
}

/// Whether two instants are within the deadline clock's 1 ms resolution.
#[cfg(feature = "test-failpoints")]
fn within_a_ms(a: tokio::time::Instant, b: tokio::time::Instant) -> bool {
    a.max(b).duration_since(a.min(b)) < Duration::from_millis(1)
}

/// Fix round 2 #4 (ownership §3.8): acceptance and a joining close's
/// escalation take their times inside the Store transaction, on the
/// deadline clock, so a writer backlog never spends the allowance. Each is
/// held just before its Store write while Store's writer is held and the
/// paused clock moves on; the committed `created_ms` and deadline, and the
/// live deadline derived from them, start after the backlog.
#[cfg(feature = "test-failpoints")]
#[test]
fn acceptance_and_escalation_take_their_deadlines_in_store() {
    let Some(dir) = child("tree_ops::acceptance_and_escalation_take_their_deadlines_in_store")
    else {
        return;
    };
    let points = super::wake::counted(&dir, &[]);
    paused(async {
        let engine = open(&dir);
        let root = open_root(&engine, 1).await;
        // Nothing dispatches A: its close waits, the operation stays open.
        let a = spawn_under(&engine, (&root, ROOT_HANDLE), A_HANDLE).await;
        let still = Still::hold();
        let raw =
            |deadline_ms: u64| json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":deadline_ms});
        let backlog = Duration::from_secs(20);
        let (before_ms, before) =
            accepted_behind_a_held_writer(&engine, (&points, &root), raw(30_000), backlog).await;
        let open_row = || op_row(&engine, TreeOpLookup::Open(root_id(&root)));
        let row = open_row().await.unwrap();
        assert_eq!(row.created_ms, before_ms + 20_000);
        assert_eq!(row.deadline_ms, row.created_ms + 30_000);
        let live = engine.tree_op_deadline(&root_id(&root)).unwrap();
        assert!(within_a_ms(
            live,
            before + backlog + Duration::from_secs(30)
        ));
        // A joining close asks for 5 s; its escalation waits 10 s for Store.
        let backlog = Duration::from_secs(10);
        let (before_ms, before) =
            accepted_behind_a_held_writer(&engine, (&points, &root), raw(5_000), backlog).await;
        let row = open_row().await.unwrap();
        assert_eq!(row.deadline_ms, before_ms + 10_000 + 5_000);
        let live = engine.tree_op_deadline(&root_id(&root)).unwrap();
        assert!(within_a_ms(live, before + backlog + Duration::from_secs(5)));
        // A's close order carries the committed deadline too.
        spin_until(|| {
            engine
                .slot(&a)
                .and_then(|slot| slot.close_task())
                .is_some_and(|task| task.deadline == live)
        })
        .await;
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// A root with one session A, idle, whose turn 1 left an anchor of this
/// boot in another PID namespace, which no probe proves absent: as an
/// earlier daemon's group whose absence recovery did not prove. The root
/// and A.
fn with_an_unprovable_group(dir: &Path) -> (String, SessionId) {
    let (root, a) = run(async {
        let earlier = open(dir);
        let root = open_root(&earlier, 1).await;
        let a = spawn_under(&earlier, (&root, ROOT_HANDLE), A_HANDLE).await;
        drop_queued(&earlier, &a, A_HANDLE).await;
        (root, a)
    });
    run(super::commit_anchors(dir, &a, false, 1));
    (root, a)
}

/// Opens the Engine on `dir`, Host holding A's unprovable group, and
/// starts a 60 s root close whose absence check for A is held after its
/// first pass, right before its poll sleep, until `release`. The Engine,
/// the start server and the close.
fn closing_into_the_absence_check(
    dir: &Path,
    (root, a): (&str, &SessionId),
) -> (
    Arc<Engine>,
    tokio::task::AbortHandle,
    tokio::task::JoinHandle<Result<Value, ApiError>>,
) {
    let engine = open(dir);
    engine.adapter.hold_capacity(
        super::anchor_id(0),
        via_store::ProcessOwner::Turn {
            session_id: a.clone(),
            turn: crate::TurnNumber::try_from(1).unwrap(),
        },
        Box::new(()),
    );
    let server = serve_starts(&engine);
    engine
        .faults
        .hold_absence_poll
        .store(true, Ordering::Release);
    let first = tokio::spawn({
        let engine = Arc::clone(&engine);
        let raw = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":60_000});
        async move { tree_close(&engine, &raw).await }
    });
    (engine, server, first)
}

/// Each absence-check pass's bound so far.
fn absence_bounds(engine: &Engine) -> Vec<tokio::time::Instant> {
    super::super::lock(&engine.faults.absence_bounds).clone()
}

/// Fix round 2 #6 (ownership §3.8, runtime §6.3 close pass): a joining
/// close's escalation landing during the absence check, while it sleeps
/// between re-probe passes, wakes it: the next pass takes the escalated
/// deadline as its bound, which ends the check, and the close, before the
/// poll it slept to and well before the bound it started with.
#[test]
fn an_escalation_during_the_absence_check_shortens_its_bound() {
    let Some(dir) = child("tree_ops::an_escalation_during_the_absence_check_shortens_its_bound")
    else {
        return;
    };
    let (root, a) = with_an_unprovable_group(&dir);
    paused(async {
        let still = Still::hold();
        let (engine, server, first) = closing_into_the_absence_check(&dir, (&root, &a));
        // A's absence check after its first pass; released, it sleeps
        // until its next poll, the clock held still.
        notified(&engine.faults.granted).await;
        let started = absence_bounds(&engine);
        assert_eq!(started.len(), 1, "{started:?}");
        let poll_at = tokio::time::Instant::now() + Duration::from_millis(50);
        engine.faults.release.notify_one();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        // The escalation lands in that sleep, its 10 ms short of the poll.
        let short = json!({"root":root,"handle":ROOT_HANDLE,"deadline_ms":10});
        let params = serde_json::from_value(short.clone()).unwrap();
        let joined = engine
            .tree_close_accepted(params, &short.to_string())
            .await
            .unwrap();
        let escalated = engine.tree_op_deadline(&root_id(&root)).unwrap();
        assert!(escalated < poll_at, "{escalated:?} {poll_at:?}");
        tokio::time::advance(Duration::from_millis(10)).await;
        let first = first.await.unwrap().unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        assert_eq!(first["cleanup"], "uncertain", "{first}");
        // Woken, the check's next pass took the escalated bound and ended
        // on it, before the poll it was sleeping to.
        assert!(tokio::time::Instant::now() < poll_at, "slept to the poll");
        let bounds = absence_bounds(&engine);
        assert_eq!(bounds.len(), 2, "{bounds:?}");
        assert_eq!(bounds.last(), Some(&escalated), "{bounds:?}");
        assert_eq!(joined.reply().await.unwrap(), first);
        server.abort();
        assert!(!engine.store_failed());
        still.release().await;
    });
}

/// Fix round 3 #6 (ownership §3.8, runtime §6.3 close pass): with the poll
/// timer and an escalation's wake both ready when the absence check's
/// sleep is polled, the biased sleep takes the timer, and the order read
/// right before the next pass still gives that pass the escalated bound,
/// never the superseded one. Deterministic: the check is held right before
/// its sleep while the order is escalated (its wake is stored) and the
/// clock passes the poll.
#[test]
fn an_escalation_ready_with_the_poll_timer_bounds_the_next_pass() {
    let Some(dir) = child("tree_ops::an_escalation_ready_with_the_poll_timer_bounds_the_next_pass")
    else {
        return;
    };
    let (root, a) = with_an_unprovable_group(&dir);
    paused(async {
        let still = Still::hold();
        let (engine, server, first) = closing_into_the_absence_check(&dir, (&root, &a));
        notified(&engine.faults.granted).await;
        let started = absence_bounds(&engine);
        assert_eq!(started.len(), 1, "{started:?}");
        let escalated = tokio::time::Instant::now() + Duration::from_millis(30);
        engine
            .slot(&a)
            .unwrap()
            .escalate_close_to(crate::CloseMode::Graceful, Some(escalated));
        tokio::time::advance(Duration::from_millis(50)).await;
        engine.faults.release.notify_one();
        let first = first.await.unwrap().unwrap();
        assert_eq!(first["state"], "closed", "{first}");
        let bounds = absence_bounds(&engine);
        assert_eq!(bounds, [started[0], escalated], "{bounds:?}");
        assert!(
            tokio::time::Instant::now() < started[0],
            "ended on the old bound"
        );
        server.abort();
        assert!(!engine.store_failed());
        still.release().await;
    });
}
