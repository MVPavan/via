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
