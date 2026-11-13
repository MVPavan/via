//! Ownership §3.10, §7.1 (roadmap O1): a root's `closed` state, its
//! `close_result` and its close operation's result and `done` commit in one
//! transaction; a failure before `COMMIT` (`store.commit.root_closed`)
//! leaves all of them as they were. Its own process under nextest, so the
//! process-wide failpoint controller is private to it.
#![cfg(feature = "test-failpoints")]
#![expect(
    clippy::unwrap_used,
    reason = "test fixtures and assertions fail loudly"
)]

use std::fs;

use serde_json::json;
use via_store::{
    CloseMode, Node, RootClosure, RootId, RootRecord, RootState, Store, StoreError, TreeLimits,
    TreeOpIntent, TreeOpKind, TreeOpLookup, failpoint,
};

#[path = "support/v10.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod v10;

const TOKEN: &str = "ownership-seams-token-0123";
const POINT: &str = "store.commit.root_closed";

#[test]
fn o1_a_failed_root_closure_writes_none_of_its_parts() {
    let points = v10::private_dir();
    failpoint::activate(points.path(), TOKEN).unwrap();
    let state = v10::private_dir();
    let store = Store::open(state.path()).unwrap();
    let client = store.client();
    let root = RootId::try_from("r_9c2kq7m1zt4a").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        client
            .commit_root(
                RootRecord {
                    root_id: root.clone(),
                    handle_hash: [1; 32],
                    receipt: json!({}),
                    label: None,
                    limits: TreeLimits {
                        max_children: 1,
                        max_depth: 1,
                    },
                    deadline_ms: None,
                    ceiling: None,
                    created_ms: 1,
                },
                None,
            )
            .await
            .unwrap();
        let close = client
            .commit_tree_op(TreeOpIntent {
                node: Node::Root(root.clone()),
                kind: TreeOpKind::Close(CloseMode::Force),
                key: None,
                deadline_ms: 10,
                created_ms: 2,
            })
            .await
            .unwrap();
        let closure = || RootClosure {
            op: close.id,
            close_result: json!({"state":"closed"}),
            result: json!({"state":"closed"}),
            done_ms: 3,
        };
        fs::write(
            points.path().join(format!("{POINT}.json")),
            json!({"token":TOKEN,"occurrence":1,"action":"fail_io"}).to_string(),
        )
        .unwrap();
        assert!(matches!(
            client.commit_root_closed(closure()).await,
            Err(StoreError::Write(_))
        ));
        let row = client.root(&root).await.unwrap().unwrap();
        assert_eq!((row.state, row.close_result), (RootState::Closing, None));
        let open = client
            .tree_op(TreeOpLookup::Open(root.clone()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!((open.done_ms, open.result), (None, None));
        client.commit_root_closed(closure()).await.unwrap();
        let row = client.root(&root).await.unwrap().unwrap();
        assert_eq!(row.state, RootState::Closed);
        assert!(
            client
                .tree_op(TreeOpLookup::Open(root))
                .await
                .unwrap()
                .is_none()
        );
    });
}
