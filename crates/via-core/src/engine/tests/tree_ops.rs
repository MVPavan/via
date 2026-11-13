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

async fn tree_cancel(engine: &Engine, raw: &Value) -> Result<Value, ApiError> {
    let params = serde_json::from_value(raw.clone()).unwrap();
    engine.tree_cancel(params, &raw.to_string()).await
}

async fn tree_close(engine: &Engine, raw: &Value) -> Result<Value, ApiError> {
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
async fn op_row(engine: &Engine, lookup: TreeOpLookup) -> Option<via_store::TreeOpRow> {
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

fn cancel_cause(root: &Path, session: &SessionId, n: u32) -> Option<String> {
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
async fn commit_intent(engine: &Engine, node: Node, kind: TreeOpKind, key: Option<TreeOpKey>) {
    engine
        .store
        .commit_tree_op(TreeOpIntent {
            node,
            kind,
            key,
            deadline_ms: unix_ms() + 60_000,
            created_ms: unix_ms(),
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

/// Ownership §3.7, roadmap O4: tree `wait` returns exactly when the last
/// descendant turn is terminal, and a session node's own running turn
/// never blocks it.
#[test]
fn tree_wait_settles_on_the_last_descendant_terminal() {
    let Some(dir) = child("tree_ops::tree_wait_settles_on_the_last_descendant_terminal") else {
        return;
    };
    run(async {
        let engine = open(&dir);
        let root = open_root(&engine, 2).await;
        let p = spawn_under(&engine, (&root, ROOT_HANDLE), P_HANDLE).await;
        end_turn_one(&engine, &p, None).await;
        let a = spawn_under(&engine, (p.as_str(), P_HANDLE), A_HANDLE).await;
        let b = spawn_under(&engine, (p.as_str(), P_HANDLE), B_HANDLE).await;
        end_turn_one(&engine, &a, None).await;
        end_turn_one(&engine, &b, None).await;
        let node = json!({"session":p,"tree":true,"timeout_ms":20_000});
        let (settled, ()) = tokio::join!(wait_tree(&engine, node), async {
            let short = json!({"session":p,"tree":true,"timeout_ms":50});
            let error = wait_tree(&engine, short.clone()).await.unwrap_err();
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
            end_unknown(&engine, (&a, 1), (Value::Null, None), json!({})).await;
            let error = wait_tree(&engine, short).await.unwrap_err();
            assert_eq!(error.data()["running"], 1, "{:?}", error.data());
            end_unknown(&engine, (&b, 1), (Value::Null, None), json!({})).await;
        });
        let settled = settled.unwrap();
        assert_eq!(settled["settled"], true, "{settled}");
        assert_eq!(settled["open_sessions"], 2, "{settled}");
        assert_eq!(
            settled["latest"],
            json!({"completed":0,"failed":0,"cancelled":0,"unknown":2})
        );
        assert_eq!(settled["mailbox"]["head"], 2, "{settled}");
        // The root's subtree holds P's running turn: not settled.
        let error = wait_tree(&engine, json!({"root":root,"tree":true,"timeout_ms":50}))
            .await
            .unwrap_err();
        assert_eq!(error.data()["running"], 1, "{:?}", error.data());
    });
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

/// Ownership §3.8, §8.4, roadmap O4 failure: an operation metadata write
/// known not committed twice errors the operation: the waiting request and
/// a later join get `store_error` naming it, root `status` reports
/// `operation.error: "store"`, the intent and its fences stay, the daemon
/// does not count it as unfinished work, and the next start replays it.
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
            assert_eq!(engine.tree_operations(), 0, "the owner task stopped");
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
