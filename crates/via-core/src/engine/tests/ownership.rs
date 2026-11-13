//! Ownership O2 through the Engine over a real Store (ownership §3.5,
//! §3.6, §5.4, §6.2): a late revision's notice, a repeated revision, an
//! ack racing a revision, an ack on a closed root, and closed-session churn
//! under one root.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use via_adapters::VendorTerminalStatus::Completed;
use via_store::{CloseMode, Node, RootClosure, RootId, TreeOpIntent, TreeOpKind};

use super::{
    HANDLE, child, close, dispatch_closing, end_turn_one, end_unknown, late_terminal, open,
    revised_events, run, turn,
};
use crate::engine::Engine;
use crate::{ApiError, SessionId};

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";

async fn open_root(engine: &Engine, max_children: u32) -> String {
    let raw = json!({"handle":ROOT_HANDLE,"limits":{"max_children":max_children}});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.root_open(params, &raw.to_string()).await.unwrap();
    receipt["root_id"].as_str().unwrap().to_owned()
}

/// A child of `root` with turn 1 queued; nothing dispatches it.
async fn spawn_child(engine: &Engine, root: &str) -> SessionId {
    let raw = json!({"harness":"fake","model":"fake","prompt":"p","handle":HANDLE,
        "parent":root,"parent_handle":ROOT_HANDLE});
    let params = serde_json::from_value(raw.clone()).unwrap();
    let receipt = engine.spawn(params, &raw.to_string()).await.unwrap();
    receipt.enqueued.unwrap().0
}

/// Closes `session`, whose queued turn its dispatcher cancels.
async fn close_child(engine: &Engine, session: &SessionId) {
    let (closed, ()) = tokio::join!(
        close(engine, session, None),
        dispatch_closing(engine, session)
    );
    assert_eq!(closed.unwrap()["state"], "closed");
}

/// A child of `root` whose turn 1 ended `unknown` with no retained terminal.
async fn unknown_child(engine: &Engine, root: &str) -> SessionId {
    let session = spawn_child(engine, root).await;
    end_turn_one(engine, &session, None).await;
    end_unknown(engine, (&session, 1), (Value::Null, None), json!({})).await;
    session
}

async fn mailbox(engine: &Engine, root: &str, after: Option<u64>) -> Value {
    let mut raw = json!({"parent":root,"limit":1000});
    if let Some(after) = after {
        raw["after"] = json!(after);
    }
    engine
        .mailbox(serde_json::from_value(raw).unwrap())
        .await
        .unwrap()
}

async fn ack(engine: &Engine, root: &str, through: u64) -> Result<Value, ApiError> {
    let params = json!({"parent":root,"handle":ROOT_HANDLE,"through":through});
    engine
        .mailbox_ack(serde_json::from_value(params).unwrap())
        .await
}

/// The page's notices as `(seq, turn, state, revision)`.
fn notices(page: &Value) -> Vec<(u64, String, String, u64)> {
    page["notices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|notice| {
            (
                notice["seq"].as_u64().unwrap(),
                notice["turn"].as_str().unwrap().to_owned(),
                notice["state"].as_str().unwrap().to_owned(),
                notice["revision"].as_u64().unwrap(),
            )
        })
        .collect()
}

/// Roadmap O2: a late revision appends its own notice, `revision: 1`, even
/// after the `unknown` notice was acknowledged; a repeated revision attempt
/// commits nothing, neither a second `turn.revised` nor a notice.
#[test]
fn a_late_revision_appends_its_notice_after_the_unknown_one_was_acked() {
    let Some(root_dir) =
        child("ownership::a_late_revision_appends_its_notice_after_the_unknown_one_was_acked")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 4).await;
        let session = unknown_child(&engine, &root).await;
        let address = format!("{session}/1");
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(1, address.clone(), "unknown".to_owned(), 0)],
            "{page}"
        );
        assert_eq!(ack(&engine, &root, 1).await.unwrap()["pending"], 0);
        engine
            .revise(&session, turn(1), &late_terminal(Completed, "late"))
            .await;
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(2, address.clone(), "completed".to_owned(), 1)],
            "{page}"
        );
        engine
            .revise(&session, turn(1), &late_terminal(Completed, "again"))
            .await;
        let page = mailbox(&engine, &root, Some(0)).await;
        assert_eq!(page["head"], 2, "{page}");
        assert_eq!(notices(&page).len(), 2, "{page}");
        assert_eq!(revised_events(&engine, &session).await.len(), 1);
        assert!(!engine.store_failed());
    });
}

/// Roadmap O2: an ack racing a revision never skips the revision's notice.
/// The ack names the head its caller read; the revision's notice commits
/// after it in either order, so it stays pending.
#[test]
fn an_ack_racing_a_revision_never_skips_its_notice() {
    let Some(root_dir) = child("ownership::an_ack_racing_a_revision_never_skips_its_notice") else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 8).await;
        for round in 0..4_u64 {
            let session = unknown_child(&engine, &root).await;
            let read = mailbox(&engine, &root, None).await;
            let head = read["head"].as_u64().unwrap();
            let late = late_terminal(Completed, "late");
            let (acked, ()) = if round % 2 == 0 {
                tokio::join!(
                    ack(&engine, &root, head),
                    engine.revise(&session, turn(1), &late)
                )
            } else {
                let revised = engine.revise(&session, turn(1), &late);
                let (revised, acked) = tokio::join!(revised, ack(&engine, &root, head));
                (acked, revised)
            };
            assert_eq!(acked.unwrap()["acked_through"], head);
            let pending = mailbox(&engine, &root, None).await;
            let address = format!("{session}/1");
            assert_eq!(
                notices(&pending),
                [(head + 1, address, "completed".to_owned(), 1)],
                "round {round}: {pending}"
            );
            ack(&engine, &root, head + 1).await.unwrap();
        }
        assert!(!engine.store_failed());
    });
}

/// Roadmap O2: the ack works on a closed parent. The root is closed in the
/// Store as its close operation will (O4); its mailbox stays readable and
/// acknowledgeable.
#[test]
fn an_ack_works_on_a_closed_root() {
    let Some(root_dir) = child("ownership::an_ack_works_on_a_closed_root") else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 2).await;
        let session = spawn_child(&engine, &root).await;
        close_child(&engine, &session).await;
        let root_id = RootId::try_from(root.as_str()).unwrap();
        let now = 1_700_000_000_000;
        let op = engine
            .store
            .commit_tree_op(TreeOpIntent {
                node: Node::Root(root_id.clone()),
                kind: TreeOpKind::Close(CloseMode::Graceful),
                key: None,
                deadline_ms: now + 60_000,
                created_ms: now,
            })
            .await
            .unwrap();
        engine
            .store
            .commit_root_closed(RootClosure {
                op: op.id,
                close_result: json!({"root_id":root,"state":"closed"}),
                result: json!({"state":"closed"}),
                done_ms: now + 1,
            })
            .await
            .unwrap();
        let page = mailbox(&engine, &root, None).await;
        assert_eq!(
            notices(&page),
            [(1, format!("{session}/1"), "cancelled".to_owned(), 0)],
            "{page}"
        );
        let acked = ack(&engine, &root, 1).await.unwrap();
        assert_eq!(
            (&acked["acked_through"], &acked["pending"]),
            (&json!(1), &json!(0))
        );
    });
}

/// Roadmap O2, closed-session churn: 1,000 children spawned and closed one
/// after another under one root (fan-out 2), each close freeing its place.
/// `list` with `root` pages all of them, and the root's `status` counts
/// only what is open (the counts' bounded plans are the Store's
/// `tree_sql` index checks).
#[test]
fn a_thousand_closed_children_page_and_count_bounded() {
    let Some(root_dir) = child("ownership::a_thousand_closed_children_page_and_count_bounded")
    else {
        return;
    };
    run(async {
        let engine = open(&root_dir);
        let root = open_root(&engine, 2).await;
        let started = Instant::now();
        for _ in 0..1000 {
            let session = spawn_child(&engine, &root).await;
            close_child(&engine, &session).await;
        }
        let churn = started.elapsed();
        let mut cursor: Option<String> = None;
        let mut listed = 0;
        loop {
            let mut raw = json!({"root":root,"limit":100});
            if let Some(cursor) = &cursor {
                raw["cursor"] = json!(cursor);
            }
            let page = engine
                .list(serde_json::from_value(raw).unwrap())
                .await
                .unwrap();
            for session in page["sessions"].as_array().unwrap() {
                assert_eq!(
                    (&session["parent"], &session["depth"], &session["state"]),
                    (&json!(root), &json!(1), &json!("closed")),
                    "{session}"
                );
                listed += 1;
            }
            match page["next_cursor"].as_str() {
                Some(next) => cursor = Some(next.to_owned()),
                None => break,
            }
        }
        assert_eq!(listed, 1000);
        let status = engine
            .status(serde_json::from_value(json!({"root":root})).unwrap())
            .await
            .unwrap();
        assert_eq!(status["children"], json!({"open":0,"active":0}), "{status}");
        assert_eq!(
            status["tree"],
            json!({"open_sessions":0,"queued_turns":0,"running_turns":0}),
            "{status}"
        );
        assert_eq!(
            status["mailbox"],
            json!({"head":1000,"acked_through":0}),
            "{status}"
        );
        assert!(churn < Duration::from_secs(60), "churn took {churn:?}");
    });
}

/// Ownership §3.5 long-poll (C1 §3.16), §2 check order, with the failpoint
/// controller: each latency case starts its change only after the poll
/// acknowledged `core.mailbox.registered` (its first read found nothing
/// and it is about to wait), and measures from the change's durable
/// commit. The prompt bound is far below the 5 s recheck, so the recheck
/// cannot mask a broken wake.
#[cfg(feature = "test-failpoints")]
mod long_poll {
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};
    use via_store::SubmissionRecord;

    use super::super::wake::{PROMPTLY, counted, hit};
    use super::super::{FAILPOINT_TOKEN, child, end_turn_one, end_unknown, open, run, turn};
    use super::{ROOT_HANDLE, open_root, spawn_child};
    use crate::api::{Event, EventBody, rfc3339};
    use crate::engine::Engine;
    use crate::{ApiError, SessionId};

    const REGISTERED: &str = "core.mailbox.registered";

    /// Starts `mailbox` with `params` on its own task.
    fn poller(
        engine: &Arc<Engine>,
        params: Value,
    ) -> tokio::task::JoinHandle<Result<Value, ApiError>> {
        let engine = Arc::clone(engine);
        tokio::spawn(async move {
            engine
                .mailbox(serde_json::from_value(params).unwrap())
                .await
        })
    }

    /// Commits `session`'s turn 1 `turn.submitted` at seq 2 directly: a
    /// commit that writes no notice, with no Store read.
    async fn submit(engine: &Engine, session: &SessionId) {
        let event = Event {
            seq: 2,
            session_id: session,
            turn: Some(1),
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
                turn: turn(1),
                event,
            })
            .await
            .unwrap();
    }

    /// A pending long-poll returns as soon as a child's terminal and its
    /// notice commit; the acceptance committed first wakes it into an
    /// empty re-read, which it survives.
    #[test]
    fn a_mailbox_long_poll_returns_as_soon_as_a_notice_commits() {
        let Some(root_dir) =
            child("ownership::long_poll::a_mailbox_long_poll_returns_as_soon_as_a_notice_commits")
        else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        run(async {
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let session = spawn_child(&engine, &root).await;
            end_turn_one(&engine, &session, None).await;
            let polling = poller(&engine, json!({"parent":root,"wait_ms":20_000}));
            hit(&points, REGISTERED, 1).await;
            end_unknown(&engine, (&session, 1), (Value::Null, None), json!({})).await;
            let committed = Instant::now();
            let page = polling.await.unwrap().unwrap();
            let seen = committed.elapsed();
            assert_eq!(page["notices"][0]["turn"], format!("{session}/1"), "{page}");
            assert_eq!((&page["head"], &page["next_after"]), (&json!(1), &json!(1)));
            assert!(
                seen < PROMPTLY,
                "the notice was seen {seen:?} after its commit"
            );
        });
    }

    /// A long-poll that finds nothing by `wait_ms` returns the empty page
    /// at its bound, not before it and not at the recheck.
    #[test]
    fn a_mailbox_long_poll_ends_at_its_bound_with_the_empty_page() {
        let Some(root_dir) = child(
            "ownership::long_poll::a_mailbox_long_poll_ends_at_its_bound_with_the_empty_page",
        ) else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        run(async {
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let started = Instant::now();
            let page = poller(&engine, json!({"parent":root,"wait_ms":300}))
                .await
                .unwrap()
                .unwrap();
            let took = started.elapsed();
            hit(&points, REGISTERED, 1).await;
            assert_eq!(
                page,
                json!({"parent":root,"notices":[],"next_after":0,"head":0,
                       "acked_through":0,"more":false})
            );
            assert!(
                took >= Duration::from_millis(300) && took < Duration::from_millis(300) + PROMPTLY,
                "a 300 ms long-poll took {took:?}"
            );
        });
    }

    /// Fix round 1 #1: `wait_ms` bounds the long-poll's Store reads
    /// (`store.read.delay_ms` holds each read 800 ms). A re-read pending
    /// at the bound is cut and the last empty page is the reply; a first
    /// read pending at the bound gives the empty page at `after` with
    /// `more: true` and no cursor. Before the fix the cut first read was
    /// followed by an unbounded read.
    #[test]
    fn mailbox_wait_ms_bounds_its_store_reads() {
        let Some(root_dir) = child("ownership::long_poll::mailbox_wait_ms_bounds_its_store_reads")
        else {
            return;
        };
        let points = counted(&root_dir, &[REGISTERED]);
        run(async {
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let session = spawn_child(&engine, &root).await;
            let started = Instant::now();
            let polling = poller(&engine, json!({"parent":root,"wait_ms":400}));
            hit(&points, REGISTERED, 1).await;
            let delay = json!({"token":FAILPOINT_TOKEN,"occurrence":1,"action":"delay",
                "value":800,"persist":true});
            std::fs::write(points.join("store.read.delay_ms.json"), delay.to_string()).unwrap();
            // Wakes the poll into a re-read the delay holds past the bound.
            submit(&engine, &session).await;
            let page = polling.await.unwrap().unwrap();
            let took = started.elapsed();
            assert_eq!(
                page,
                json!({"parent":root,"notices":[],"next_after":0,"head":0,
                       "acked_through":0,"more":false})
            );
            assert!(
                took < Duration::from_millis(400) + PROMPTLY,
                "a 400 ms long-poll took {took:?}"
            );
            for (params, next_after) in [
                (json!({"parent":root,"wait_ms":100}), Value::Null),
                (json!({"parent":root,"after":0,"wait_ms":100}), json!(0)),
            ] {
                let started = Instant::now();
                let page = poller(&engine, params).await.unwrap().unwrap();
                let took = started.elapsed();
                assert_eq!(
                    page,
                    json!({"parent":root,"notices":[],"next_after":next_after,"head":null,
                           "acked_through":null,"more":true})
                );
                assert!(
                    took < Duration::from_millis(100) + PROMPTLY,
                    "a 100 ms long-poll took {took:?}"
                );
            }
        });
    }

    /// Fix round 1 #2 (ownership §2 order): a child spawn whose
    /// `parent_handle` is not the root's is refused `invalid_handle` before
    /// its instructions file is read: an unreadable path does not win, and
    /// a readable one is never copied into a blob.
    #[test]
    fn a_wrong_parent_handle_is_refused_before_the_instructions_file() {
        let Some(root_dir) = child(
            "ownership::long_poll::a_wrong_parent_handle_is_refused_before_the_instructions_file",
        ) else {
            return;
        };
        run(async {
            let engine = open(&root_dir);
            let root = open_root(&engine, 4).await;
            let readable = root_dir.join("instructions.txt");
            std::fs::write(&readable, "be brief").unwrap();
            let unreadable = root_dir.join("absent").join("instructions.txt");
            let wrong = "h_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";
            assert_ne!(wrong, ROOT_HANDLE);
            let before = engine.store.blob_writes();
            for path in [unreadable, readable] {
                let raw = json!({"harness":"fake","model":"fake","prompt":"p",
                    "handle":"h_CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCA",
                    "parent":root,"parent_handle":wrong,
                    "instructions":{"path":path.to_str().unwrap()}});
                let params = serde_json::from_value(raw.clone()).unwrap();
                let error = engine.spawn(params, &raw.to_string()).await.err().unwrap();
                assert_eq!(
                    (error.kind, &error.data()["field"]),
                    ("invalid_handle", &json!("parent_handle")),
                    "{path:?}: {:?}",
                    error.data()
                );
            }
            assert_eq!(
                engine.store.blob_writes(),
                before,
                "a refused spawn wrote a blob"
            );
        });
    }
}
