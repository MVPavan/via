//! Ownership §7.1 (bead via-dz3.1, roadmap O1): the Store batches and reads
//! of schema v11 and the cross-row rules they enforce: roots and root keys,
//! child edges with the receipt checks of §3.3 and §8.1, notices with their
//! owner derived from the child, the ack cursor, tree operations with
//! `tree_ops_open`, root closure, and the outstanding-cleanup evidence read.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test fixtures and assertions fail loudly"
)]

use std::{fmt::Write as _, path::Path};

use serde_json::{Value, json};
use tempfile::TempDir;
use via_store::{
    AcceptanceRecord, Bounds, ChildSpawn, CleanupEvidence, CloseMode, ClosedOutcome, ClosedRecord,
    DeadlineClock, EvidenceScope, Identity, MailCursor, MailQuery, Node, ResumeRecord,
    RevisionRecord, RootClosure, RootId, RootKey, RootRecord, RootState, SessionEdge, SessionId,
    SessionTree, SpawnRecord, Store, StoreClient, StoreError, SubmissionRecord, SubmitFailedRecord,
    TerminalRecord, TreeGuard, TreeLimits, TreeOpIntent, TreeOpKey, TreeOpKind, TreeOpLookup,
    TreeReceipt, TreeRefusal, TreeTargets, TurnNumber,
};

#[path = "support/v10.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod v10;

const ROOT: &str = "r_9c2kq7m1zt4a";
const A: &str = "s_aaaaaaaaaaaa";
const B: &str = "s_bbbbbbbbbbbb";
const C: &str = "s_cccccccccccc";
const D: &str = "s_dddddddddddd";
const X: &str = "s_xxxxxxxxxxxx";
/// The spawn receipts' time, Unix ms.
const AT_MS: i64 = 1_767_225_600_000;

fn root_id() -> RootId {
    RootId::try_from(ROOT).unwrap()
}

fn sid(id: &str) -> SessionId {
    SessionId::try_from(id).unwrap()
}

fn turn(number: u32) -> TurnNumber {
    TurnNumber::try_from(number).unwrap()
}

fn root() -> Node {
    Node::Root(root_id())
}

fn session(id: &str) -> Node {
    Node::Session(sid(id))
}

fn event(kind: &str, seq: u64) -> Value {
    json!({"type":kind,"seq":seq,"at":"2026-01-01T00:00:00.000Z"})
}

fn notice(state: &str) -> Value {
    json!({"state":state,"label":null,"warnings":[]})
}

struct Fixture {
    state: TempDir,
    store: Option<Store>,
    runtime: tokio::runtime::Runtime,
}

impl Fixture {
    fn new() -> Self {
        let state = v10::private_dir();
        let store = opened(state.path());
        Self {
            state,
            store: Some(store),
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        }
    }

    fn client(&self) -> StoreClient {
        self.store.as_ref().unwrap().client()
    }

    fn run<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// Runs `sql` on the Store file with the Store closed, then reopens it.
    fn raw(&mut self, sql: &str) {
        drop(self.store.take());
        let conn = rusqlite::Connection::open(v10::store(self.state.path())).unwrap();
        conn.execute_batch(&format!("PRAGMA foreign_keys=ON; BEGIN; {sql}; COMMIT;"))
            .unwrap();
        drop(conn);
        self.store = Some(opened(self.state.path()));
    }

    fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let conn = rusqlite::Connection::open_with_flags(
            v10::store(self.state.path()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

/// The Store at `state`, its tree deadline clock at the receipts' time,
/// [`AT_MS`] (ownership §6.3: deadlines are read on that clock).
fn opened(state: &Path) -> Store {
    let store = Store::open(state).unwrap();
    assert!(store.set_deadline_clock(DeadlineClock::new(|| AT_MS)));
    store
}

fn path(fixture: &Fixture) -> &Path {
    fixture.state.path()
}

fn root_record(limits: TreeLimits, deadline_ms: Option<i64>) -> RootRecord {
    RootRecord {
        root_id: root_id(),
        handle_hash: [1_u8; 32],
        receipt: json!({"root_id":ROOT,"state":"open"}),
        label: Some("run".to_owned()),
        limits,
        deadline_ms,
        ceiling: None,
        created_ms: AT_MS - 1000,
    }
}

fn limits(max_children: u32, max_depth: u32) -> TreeLimits {
    TreeLimits {
        max_children,
        max_depth,
    }
}

async fn open_root(client: &StoreClient, limits: TreeLimits) {
    client
        .commit_root(root_record(limits, None), None)
        .await
        .unwrap();
}

fn spawn_record(id: &str, hash: u8) -> SpawnRecord {
    SpawnRecord {
        session_id: sid(id),
        handle_hash: [hash; 32],
        receipt: json!({"state":"queued"}),
        params: json!({"harness":"fake"}),
        label: None,
        prompt: "p".into(),
        effective: json!({}),
        initial_event: event("turn.queued", 1),
    }
}

async fn child(
    client: &StoreClient,
    id: &str,
    parent: Node,
    ancestors: &[(&str, u32)],
) -> Result<TreeReceipt<via_store::ReceiptRecord>, StoreError> {
    let hash = id.as_bytes()[2];
    client
        .commit_child_spawn(
            spawn_record(id, hash),
            None,
            ChildSpawn {
                parent,
                ancestors: ancestors
                    .iter()
                    .map(|(id, number)| (sid(id), turn(*number)))
                    .collect(),
                bounds: Bounds::Within,
            },
        )
        .await
}

async fn committed_child(client: &StoreClient, id: &str, parent: Node, ancestors: &[(&str, u32)]) {
    assert!(matches!(
        child(client, id, parent, ancestors).await.unwrap(),
        TreeReceipt::Committed(_)
    ));
}

async fn refused(
    client: &StoreClient,
    id: &str,
    parent: Node,
    ancestors: &[(&str, u32)],
) -> TreeRefusal {
    match child(client, id, parent, ancestors).await.unwrap() {
        TreeReceipt::Refused(refusal) => refusal,
        TreeReceipt::Committed(_) => panic!("{id} committed"),
    }
}

/// Turn `number` of `id`, queued, cancelled at sequence `seq`.
fn cancelled(id: &str, number: u32, seq: u64, notice: Option<Value>) -> TerminalRecord {
    TerminalRecord {
        session_id: sid(id),
        turn: turn(number),
        envelope: json!({"state":"cancelled","revision":0}),
        event: event("turn.ended", seq),
        steps: Vec::new(),
        link_released: false,
        notice,
    }
}

fn resume(id: &str, number: u32, seq: u64) -> ResumeRecord {
    ResumeRecord {
        session_id: sid(id),
        turn: turn(number),
        prompt: "p".into(),
        effective: json!({}),
        event: event("turn.queued", seq),
        operation: None,
    }
}

fn identity(byte: u8) -> Identity {
    Identity {
        len: 10,
        sha256: [byte; 32],
    }
}

fn op(node: Node, kind: TreeOpKind, key: Option<&str>) -> TreeOpIntent {
    TreeOpIntent {
        node,
        kind,
        key: key.map(|key| TreeOpKey {
            op_key: key.to_owned(),
            identity: identity(9),
        }),
        deadline_ms: AT_MS + 10_000,
        created_ms: AT_MS,
    }
}

/// Root R (`max_depth` 2) with A and C under it and B under A.
fn tree(fixture: &Fixture) {
    let client = fixture.client();
    fixture.run(async {
        open_root(&client, limits(32, 2)).await;
        committed_child(&client, A, root(), &[]).await;
        committed_child(&client, B, session(A), &[(A, 1)]).await;
        committed_child(&client, C, root(), &[]).await;
    });
}

/// Ownership §3.2: `root/open` commits the root and its key together; the
/// key replays its receipt and a reused key or root id is refused.
#[test]
fn o1_root_open_commits_root_and_key() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        let key = RootKey {
            key: "run-1".to_owned(),
            identity: identity(3),
        };
        let receipt = client
            .commit_root(root_record(limits(4, 2), Some(AT_MS + 60_000)), Some(key))
            .await
            .unwrap();
        assert_eq!(receipt.receipt["root_id"], ROOT);
        let stored = client.root_key("run-1").await.unwrap().unwrap();
        assert_eq!(stored.root_id, root_id());
        assert_eq!(stored.identity, identity(3));
        assert_eq!(stored.receipt, receipt.receipt);
        assert!(client.root_key("run-2").await.unwrap().is_none());
        let row = client.root(&root_id()).await.unwrap().unwrap();
        assert_eq!(row.state, RootState::Open);
        assert_eq!(row.limits, limits(4, 2));
        assert_eq!(row.deadline_ms, Some(AT_MS + 60_000));
        assert_eq!(row.label.as_deref(), Some("run"));
        assert_eq!(
            row.mail,
            MailCursor {
                head: 0,
                acked_through: 0
            }
        );
        assert!(row.close_result.is_none());
        let again = RootKey {
            key: "run-1".to_owned(),
            identity: identity(3),
        };
        let mut other = root_record(limits(4, 2), None);
        other.root_id = RootId::try_from("r_9c2kq7m1zt4b").unwrap();
        assert!(matches!(
            client.commit_root(other, Some(again)).await,
            Err(StoreError::Constraint(_))
        ));
        assert!(matches!(
            client
                .commit_root(root_record(limits(4, 2), None), None)
                .await,
            Err(StoreError::Constraint(_))
        ));
        assert!(matches!(
            client
                .commit_root(root_record(limits(33, 2), None), None)
                .await,
            Err(StoreError::Constraint(_))
        ));
        assert_eq!(
            client.authenticate_node(&root(), &[1; 32]).await.unwrap(),
            Some(true)
        );
        assert_eq!(
            client.authenticate_node(&root(), &[2; 32]).await.unwrap(),
            Some(false)
        );
        let missing = Node::Root(RootId::try_from("r_0000000000zz").unwrap());
        assert_eq!(
            client.authenticate_node(&missing, &[1; 32]).await.unwrap(),
            None
        );
    });
    let roots: i64 = fixture.query("SELECT count(*) FROM roots");
    assert_eq!(roots, 1);
}

/// Ownership §1, §2, §7.1: the Store derives a child's root and depth from
/// its parent; a session spawned without a parent stays outside every tree;
/// an ancestor's handle authorizes a descendant, never the reverse.
#[test]
fn o1_child_edges_and_ancestor_authority() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client.commit_spawn(spawn_record(X, b'x')).await.unwrap();
        assert_eq!(
            client.session_tree(&sid(A)).await.unwrap(),
            Some(SessionTree::Member(SessionEdge {
                root: root_id(),
                parent: root(),
                depth: 1
            }))
        );
        assert_eq!(
            client.session_tree(&sid(B)).await.unwrap(),
            Some(SessionTree::Member(SessionEdge {
                root: root_id(),
                parent: session(A),
                depth: 2
            }))
        );
        assert_eq!(
            client.session_tree(&sid(X)).await.unwrap(),
            Some(SessionTree::Outside)
        );
        assert_eq!(
            client.session_tree(&sid("s_000000000000")).await.unwrap(),
            None
        );
        let hash = |id: &str| [id.as_bytes()[2]; 32];
        // B's own, its parent's and the root's handles authorize B.
        for hash in [hash(B), hash(A), [1; 32]] {
            assert_eq!(
                client.authenticate_node(&session(B), &hash).await.unwrap(),
                Some(true)
            );
        }
        // A descendant's or a sibling's handle never does.
        assert_eq!(
            client
                .authenticate_node(&session(A), &hash(B))
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            client
                .authenticate_node(&session(C), &hash(A))
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            client.authenticate_node(&root(), &hash(A)).await.unwrap(),
            Some(false)
        );
        assert_eq!(
            client
                .authenticate_node(&session(X), &[1; 32])
                .await
                .unwrap(),
            Some(false)
        );
    });
    let edges: String = fixture.query(
        "SELECT group_concat(id||':'||coalesce(tree_root,'-')||':'||coalesce(parent_session,'-')||':'||depth,' ')
         FROM (SELECT * FROM sessions ORDER BY id)",
    );
    assert_eq!(
        edges,
        format!("{A}:{ROOT}:-:1 {B}:{ROOT}:{A}:2 {C}:{ROOT}:-:1 {X}:-:-:0")
    );
}

/// Ownership §3.3, §8.1: the receipt transaction re-reads the parent's
/// state, the open operation, the deadline, depth, fan-out and the
/// ancestors' latest turns; a refusal writes nothing.
#[test]
fn o1_child_spawn_checks_refuse_with_nothing_written() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        client
            .commit_root(root_record(limits(2, 2), Some(AT_MS + 1)), None)
            .await
            .unwrap();
        committed_child(&client, A, root(), &[]).await;
        committed_child(&client, C, root(), &[]).await;
        // Fan-out: two open children of the root.
        assert_eq!(
            refused(&client, X, root(), &[]).await,
            TreeRefusal::MaxChildren
        );
        // Depth: a grandchild of A would be at depth 3.
        committed_child(&client, B, session(A), &[(A, 1)]).await;
        assert_eq!(
            refused(&client, X, session(B), &[(B, 1), (A, 1)]).await,
            TreeRefusal::MaxDepth
        );
        // An ancestor resumed since Core read its latest turn.
        client.commit_resume(resume(A, 2, 2)).await.unwrap_err();
        client
            .commit_tree_resume(
                resume(A, 2, 2),
                TreeGuard {
                    ancestors: Vec::new(),
                    bounds: Bounds::Within,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            refused(&client, X, session(A), &[(A, 1)]).await,
            TreeRefusal::AncestorChanged
        );
        // The ancestors named must be exactly the parent's.
        assert!(matches!(
            child(&client, X, session(A), &[]).await,
            Err(StoreError::Constraint(_))
        ));
        assert!(matches!(
            child(&client, X, session(A), &[(A, 2), (C, 1)]).await,
            Err(StoreError::Constraint(_))
        ));
        // An open operation covering the parent.
        let cancel = client
            .commit_tree_op(op(session(A), TreeOpKind::Cancel, None))
            .await
            .unwrap();
        assert_eq!(
            refused(&client, X, session(A), &[(A, 2)]).await,
            TreeRefusal::TreeOperation
        );
        assert_eq!(
            refused(&client, X, session(B), &[(B, 1), (A, 2)]).await,
            TreeRefusal::TreeOperation
        );
        client
            .commit_tree_op_done(cancel.id, json!({}), AT_MS)
            .await
            .unwrap();
        // A closing parent.
        client
            .commit_closing(via_store::ClosingRecord {
                session_id: sid(C),
                operation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            refused(&client, X, session(C), &[(C, 1)]).await,
            TreeRefusal::ParentClosed
        );
    });
    let sessions: i64 = fixture.query("SELECT count(*) FROM sessions");
    let ord: i64 = fixture.query("SELECT next FROM session_ord");
    assert_eq!((sessions, ord), (3, 3), "refusals wrote nothing");

    // The deadline: a receipt at or after it.
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        client
            .commit_root(root_record(limits(2, 1), Some(AT_MS)), None)
            .await
            .unwrap();
        assert_eq!(
            refused(&client, A, root(), &[]).await,
            TreeRefusal::DeadlinePassed
        );
    });
}

/// Ownership §6.2: a tree holds at most 256 open sessions; closing one
/// frees its place.
#[test]
fn o1_tree_size_is_refused_at_256_open_sessions() {
    let mut fixture = Fixture::new();
    let client = fixture.client();
    let id = |index: usize| {
        const DIGITS: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
        format!(
            "s_0000000000{}{}",
            char::from(DIGITS[index / 32]),
            char::from(DIGITS[index % 32])
        )
    };
    fixture.run(async {
        open_root(&client, limits(32, 2)).await;
        for parent in 0..32 {
            committed_child(&client, &id(parent), root(), &[]).await;
        }
        for index in 32..256 {
            let parent = id(index % 32);
            committed_child(&client, &id(index), session(&parent), &[(&parent, 1)]).await;
        }
        assert_eq!(
            refused(&client, &id(256), session(&id(0)), &[(&id(0), 1)]).await,
            TreeRefusal::TreeSessions
        );
    });
    fixture.raw(&format!(
        "UPDATE sessions SET state='closed' WHERE id='{}'",
        id(255)
    ));
    let client = fixture.client();
    fixture.run(async {
        committed_child(&client, &id(256), session(&id(0)), &[(&id(0), 1)]).await;
    });
}

/// Ownership §7.1 (roadmap O1 constraint): a batch that terminalizes a turn
/// of a tree session must carry its notice and one outside a tree must not;
/// a mismatch is a constraint failure with nothing written. The owner is
/// derived from the child: its parent session, else its root.
#[test]
fn o1_a_terminal_carries_a_notice_exactly_for_a_tree_session() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client.commit_spawn(spawn_record(X, b'x')).await.unwrap();
        for (id, notice) in [(A, None), (X, Some(notice("cancelled")))] {
            assert!(matches!(
                client.commit_terminal(cancelled(id, 1, 2, notice)).await,
                Err(StoreError::Constraint(_))
            ));
        }
        // The submit-failed batch follows the same rule.
        let failed = |notice| SubmitFailedRecord {
            session_id: sid(C),
            turn: turn(1),
            submitted: event("turn.submitted", 2),
            ended: event("turn.ended", 3),
            envelope: json!({"state":"failed"}),
            notice,
        };
        assert!(matches!(
            client.commit_submit_failed(failed(None)).await,
            Err(StoreError::Constraint(_))
        ));
        // A notice over 4 KiB is refused.
        let large = Some(json!({"state":"cancelled","label":"x".repeat(4096)}));
        assert!(matches!(
            client.commit_terminal(cancelled(A, 1, 2, large)).await,
            Err(StoreError::Constraint(_))
        ));
    });
    let mail: i64 = fixture.query("SELECT count(*) FROM mail");
    let queued: i64 = fixture.query("SELECT count(*) FROM turns WHERE state='queued'");
    assert_eq!((mail, queued), (0, 4), "the refused batches wrote nothing");
}

/// Ownership §5.1, §7.1: a notice commits with its terminal in its owner's
/// mailbox, the owner derived from the child (its parent session, else its
/// root), at the owner's next `seq`.
#[test]
fn o1_a_notice_goes_to_the_mailbox_of_the_childs_owner() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client.commit_spawn(spawn_record(X, b'x')).await.unwrap();
        client
            .commit_terminal(cancelled(X, 1, 2, None))
            .await
            .unwrap();
        client
            .commit_terminal(cancelled(A, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        client
            .commit_terminal(cancelled(B, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        client
            .commit_submit_failed(SubmitFailedRecord {
                session_id: sid(C),
                turn: turn(1),
                submitted: event("turn.submitted", 2),
                ended: event("turn.ended", 3),
                envelope: json!({"state":"failed"}),
                notice: Some(notice("failed")),
            })
            .await
            .unwrap();
        let page = client
            .mail_page(MailQuery {
                owner: root(),
                after: None,
                limit: 10,
            })
            .await
            .unwrap()
            .unwrap();
        let notices: Vec<(u64, String, u32, u32)> = page
            .notices
            .iter()
            .map(|notice| {
                (
                    notice.seq,
                    notice.child.to_string(),
                    notice.turn.get(),
                    notice.revision,
                )
            })
            .collect();
        assert_eq!(
            notices,
            vec![(1, A.to_owned(), 1, 0), (2, C.to_owned(), 1, 0)]
        );
        assert_eq!(
            page.notices[0].notice.get(),
            r#"{"label":null,"state":"cancelled","warnings":[]}"#
        );
        assert_eq!(page.notices[0].at_ms, AT_MS);
        assert_eq!(
            page.cursor,
            MailCursor {
                head: 2,
                acked_through: 0
            }
        );
        // B's notice is in its parent A's mailbox.
        let page = client
            .mail_page(MailQuery {
                owner: session(A),
                after: None,
                limit: 10,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.notices.len(), 1);
        assert_eq!(page.notices[0].child, sid(B));
        assert_eq!(
            page.cursor,
            MailCursor {
                head: 1,
                acked_through: 0
            }
        );
        // X, outside every tree, has an empty mailbox.
        let page = client
            .mail_page(MailQuery {
                owner: session(X),
                after: None,
                limit: 10,
            })
            .await
            .unwrap()
            .unwrap();
        assert!(page.notices.is_empty());
    });
}

/// Ownership §5.4, §7.1 (roadmap O1 constraint): `UNIQUE(child, turn,
/// revision)` refuses a duplicate notice; a revision of a tree session's
/// turn appends its own notice, and a repeated revision commits nothing.
#[test]
fn o1_a_duplicate_child_turn_revision_is_refused() {
    let mut fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client
            .commit_submission(SubmissionRecord {
                session_id: sid(A),
                turn: turn(1),
                event: event("turn.submitted", 2),
            })
            .await
            .unwrap();
        client
            .commit_acceptance(AcceptanceRecord {
                session_id: sid(A),
                turn: turn(1),
                correlation: "t:1".to_owned(),
                event: event("turn.started", 3),
                adapter_version: None,
                instance: None,
            })
            .await
            .unwrap();
        client
            .commit_terminal(TerminalRecord {
                session_id: sid(A),
                turn: turn(1),
                envelope: json!({"state":"unknown","revision":0}),
                event: event("turn.ended", 4),
                steps: Vec::new(),
                link_released: false,
                notice: Some(notice("unknown")),
            })
            .await
            .unwrap();
        let revision = |notice| RevisionRecord {
            session_id: sid(A),
            turn: turn(1),
            envelope: json!({"state":"completed","revision":1}),
            event: event("turn.revised", 5),
            notice,
        };
        assert!(matches!(
            client.commit_revision(revision(None)).await,
            Err(StoreError::Constraint(_))
        ));
        // The ack cursor does not hide a revision: it is a new notice.
        client.commit_mail_ack(&root(), 1).await.unwrap();
        client
            .commit_revision(revision(Some(notice("completed"))))
            .await
            .unwrap();
        assert!(matches!(
            client
                .commit_revision(revision(Some(notice("completed"))))
                .await,
            Err(StoreError::Refused(_))
        ));
        let page = client
            .mail_page(MailQuery {
                owner: root(),
                after: None,
                limit: 10,
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(page.notices.len(), 1);
        assert_eq!((page.notices[0].seq, page.notices[0].revision), (2, 1));
        assert_eq!(
            page.cursor,
            MailCursor {
                head: 2,
                acked_through: 1
            }
        );
    });
    drop(fixture.store.take());
    let conn = rusqlite::Connection::open(v10::store(path(&fixture))).unwrap();
    let duplicate = conn.execute(
        "INSERT INTO mail(owner,seq,child,turn,revision,notice,at_ms) VALUES (?1,3,?2,1,1,'{}',0)",
        [ROOT, A],
    );
    let error = duplicate.unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation),
        "{error}"
    );
    assert!(error.to_string().contains("UNIQUE"), "{error}");
}

/// Ownership §3.6, §7.1 (roadmap O1 constraint): the ack cursor is
/// monotonic and never passes the head; an ack above the head is refused
/// and writes nothing. Reads change nothing.
#[test]
fn o1_an_ack_above_the_head_is_refused() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client
            .commit_terminal(cancelled(A, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        client
            .commit_terminal(cancelled(C, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        client
            .commit_terminal(cancelled(B, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        assert!(matches!(
            client.commit_mail_ack(&root(), 3).await,
            Err(StoreError::Refused(_))
        ));
        assert!(matches!(
            client.commit_mail_ack(&session(A), 2).await,
            Err(StoreError::Refused(_))
        ));
        assert!(matches!(
            client.commit_mail_ack(&session(X), 0).await,
            Err(StoreError::Constraint(_))
        ));
        let cursor = MailCursor {
            head: 2,
            acked_through: 0,
        };
        assert_eq!(client.root(&root_id()).await.unwrap().unwrap().mail, cursor);
        assert_eq!(
            client.commit_mail_ack(&root(), 2).await.unwrap(),
            MailCursor {
                head: 2,
                acked_through: 2
            }
        );
        // A lower `through` is a no-op returning the cursor.
        assert_eq!(
            client.commit_mail_ack(&root(), 1).await.unwrap(),
            MailCursor {
                head: 2,
                acked_through: 2
            }
        );
        assert_eq!(
            client.commit_mail_ack(&session(A), 1).await.unwrap(),
            MailCursor {
                head: 1,
                acked_through: 1
            }
        );
        let unacked = |after| MailQuery {
            owner: root(),
            after,
            limit: 1,
        };
        assert!(
            client
                .mail_page(unacked(None))
                .await
                .unwrap()
                .unwrap()
                .notices
                .is_empty()
        );
        let page = client.mail_page(unacked(Some(0))).await.unwrap().unwrap();
        assert_eq!((page.notices.len(), page.next_after), (1, 1));
        assert!(
            client
                .mail_page(MailQuery {
                    owner: Node::Root(RootId::try_from("r_0000000000zz").unwrap()),
                    after: None,
                    limit: 1
                })
                .await
                .unwrap()
                .is_none()
        );
    });
    let acked: i64 = fixture.query("SELECT mail_acked FROM sessions WHERE id='s_aaaaaaaaaaaa'");
    assert_eq!(acked, 1);
}

/// Ownership §3.8, §7.1 (roadmap O1 constraint): one open operation per
/// tree (`tree_ops_open`) and one operation per key (`tree_ops_key`); once
/// done, a new operation may start.
#[test]
fn o1_a_second_open_operation_on_one_tree_is_refused() {
    let mut fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        client.commit_resume(resume(A, 2, 2)).await.unwrap_err();
        client
            .commit_tree_resume(
                resume(B, 2, 2),
                TreeGuard {
                    ancestors: vec![(sid(A), turn(1))],
                    bounds: Bounds::Within,
                },
            )
            .await
            .unwrap();
        let cancel = client
            .commit_tree_op(op(root(), TreeOpKind::Cancel, Some("k1")))
            .await
            .unwrap();
        assert_eq!(cancel.root, root_id());
        assert_eq!(
            cancel.targets,
            TreeTargets::Turns(vec![
                (sid(A), turn(1)),
                (sid(B), turn(1)),
                (sid(B), turn(2)),
                (sid(C), turn(1)),
            ])
        );
        for second in [
            op(session(A), TreeOpKind::Close(CloseMode::Graceful), None),
            op(root(), TreeOpKind::Cancel, Some("k2")),
        ] {
            assert!(matches!(
                client.commit_tree_op(second).await,
                Err(StoreError::Constraint(_))
            ));
        }
        let open = client
            .tree_op(TreeOpLookup::Open(root_id()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(open.id, cancel.id);
        let keyed = client
            .tree_op(TreeOpLookup::Key(root_id(), "k1".to_owned()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(keyed.key.unwrap().identity, identity(9));
        assert_eq!(client.open_tree_ops_page(None, 10).await.unwrap().len(), 1);
        client
            .commit_tree_op_done(cancel.id, json!({"state":"done"}), AT_MS + 5)
            .await
            .unwrap();
        assert!(
            client
                .tree_op(TreeOpLookup::Open(root_id()))
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            client
                .open_tree_ops_page(None, 10)
                .await
                .unwrap()
                .is_empty()
        );
        // The key stays with the tree.
        assert!(matches!(
            client
                .commit_tree_op(op(root(), TreeOpKind::Cancel, Some("k1")))
                .await,
            Err(StoreError::Constraint(_))
        ));
        let done = client
            .tree_op(TreeOpLookup::Key(root_id(), "k1".to_owned()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (done.done_ms, done.result),
            (Some(AT_MS + 5), Some(json!({"state":"done"})))
        );
        client
            .commit_tree_op(op(session(A), TreeOpKind::Cancel, None))
            .await
            .unwrap();
    });
    // The index itself, not only the batch, refuses a second open row.
    drop(fixture.store.take());
    let conn = rusqlite::Connection::open(v10::store(path(&fixture))).unwrap();
    let error = conn
        .execute(
            "INSERT INTO tree_ops(root,kind,deadline_ms,targets,created_ms) VALUES (?1,'cancel',0,'[]',0)",
            [ROOT],
        )
        .unwrap_err();
    assert!(error.to_string().contains("UNIQUE"), "{error}");
}

async fn tree_resume(
    client: &StoreClient,
    id: &str,
    number: u32,
    ancestors: &[(&str, u32)],
) -> TreeReceipt<()> {
    client
        .commit_tree_resume(
            resume(id, number, u64::from(number)),
            TreeGuard {
                ancestors: ancestors
                    .iter()
                    .map(|(id, number)| (sid(id), turn(*number)))
                    .collect(),
                bounds: Bounds::Within,
            },
        )
        .await
        .unwrap()
}

fn tree_operation(receipt: &TreeReceipt<()>) -> bool {
    matches!(receipt, TreeReceipt::Refused(TreeRefusal::TreeOperation))
}

/// Ownership §3.4, §3.8: once an operation's intent has captured its
/// targets, a resume it covers is refused in the receipt transaction, with
/// nothing written. A root operation covers every session; a cancel on
/// session N covers N's subtree but not N itself, nor sessions outside it.
#[test]
fn o1_an_open_operation_refuses_the_resumes_it_covers() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        let cancel = client
            .commit_tree_op(op(root(), TreeOpKind::Cancel, None))
            .await
            .unwrap();
        let TreeTargets::Turns(targets) = &cancel.targets else {
            panic!("{:?}", cancel.targets);
        };
        assert!(targets.contains(&(sid(B), turn(1))));
        // Recovery pages the open operations by root, one per tree.
        let page = client.open_tree_ops_page(None, 10).await.unwrap();
        assert_eq!(page.len(), 1);
        assert!(
            client
                .open_tree_ops_page(Some(page[0].root.clone()), 10)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(tree_operation(&tree_resume(&client, B, 2, &[(A, 1)]).await));
        assert!(tree_operation(&tree_resume(&client, A, 2, &[]).await));
        client
            .commit_tree_op_done(cancel.id, json!({"state":"done"}), AT_MS + 1)
            .await
            .unwrap();
        let cancel = client
            .commit_tree_op(op(session(A), TreeOpKind::Cancel, None))
            .await
            .unwrap();
        assert!(matches!(
            tree_resume(&client, A, 2, &[]).await,
            TreeReceipt::Committed(())
        ));
        assert!(tree_operation(&tree_resume(&client, B, 2, &[(A, 2)]).await));
        assert!(matches!(
            tree_resume(&client, C, 2, &[]).await,
            TreeReceipt::Committed(())
        ));
        client
            .commit_tree_op_done(cancel.id, json!({"state":"done"}), AT_MS + 2)
            .await
            .unwrap();
        // The refusals wrote nothing: B's next turn is still 2.
        assert!(matches!(
            tree_resume(&client, B, 2, &[(A, 2)]).await,
            TreeReceipt::Committed(())
        ));
    });
}

/// Ownership §3.8, §3.10: a close intent captures the subtree's open
/// sessions deepest first and marks the node and each of them `closing`; a
/// joining close escalates only towards `force` and an earlier deadline.
#[test]
fn o1_a_close_intent_marks_its_targets_and_escalates_monotonically() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        let close = client
            .commit_tree_op(op(session(A), TreeOpKind::Close(CloseMode::Graceful), None))
            .await
            .unwrap();
        assert_eq!(close.targets, TreeTargets::Sessions(vec![sid(B)]));
        let graceful = client
            .commit_tree_op_escalation(close.id, CloseMode::Graceful, AT_MS + 20_000)
            .await
            .unwrap();
        assert_eq!(
            (graceful.kind, graceful.deadline_ms),
            (TreeOpKind::Close(CloseMode::Graceful), AT_MS + 10_000)
        );
        let forced = client
            .commit_tree_op_escalation(close.id, CloseMode::Force, AT_MS + 5_000)
            .await
            .unwrap();
        assert_eq!(
            (forced.kind, forced.deadline_ms),
            (TreeOpKind::Close(CloseMode::Force), AT_MS + 5_000)
        );
        let kept = client
            .commit_tree_op_escalation(close.id, CloseMode::Graceful, AT_MS + 30_000)
            .await
            .unwrap();
        assert_eq!(
            (kept.kind, kept.deadline_ms),
            (TreeOpKind::Close(CloseMode::Force), AT_MS + 5_000)
        );
    });
    let closing: String = fixture.query(
        "SELECT group_concat(id||':'||admission,' ') FROM (SELECT * FROM sessions ORDER BY id)",
    );
    assert_eq!(closing, format!("{A}:closing {B}:closing {C}:open"));
}

/// Ownership §3.10, §7.1 (roadmap O1 constraint): a root's `closed` state,
/// its `close_result` and its close operation's result and `done` commit in
/// one transaction, only once the tree has no open session; `closed`
/// never changes back.
#[test]
fn o1_a_root_closes_with_its_operation_and_never_reopens() {
    let fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        let close = client
            .commit_tree_op(op(
                root(),
                TreeOpKind::Close(CloseMode::Graceful),
                Some("c"),
            ))
            .await
            .unwrap();
        assert_eq!(
            close.targets,
            TreeTargets::Sessions(vec![sid(B), sid(A), sid(C)])
        );
        assert_eq!(
            client.root(&root_id()).await.unwrap().unwrap().state,
            RootState::Closing
        );
        let closure = || RootClosure {
            op: close.id,
            close_result: json!({"root_id":ROOT,"state":"closed"}),
            result: json!({"operation":close.id.0,"state":"closed"}),
            done_ms: AT_MS + 7,
        };
        // Its sessions are open: nothing is written.
        assert!(matches!(
            client.commit_root_closed(closure()).await,
            Err(StoreError::Refused(_))
        ));
        assert_eq!(
            client.root(&root_id()).await.unwrap().unwrap().state,
            RootState::Closing
        );
        // Only the root closure completes a root close.
        assert!(matches!(
            client.commit_tree_op_done(close.id, json!({}), AT_MS).await,
            Err(StoreError::Constraint(_))
        ));
        for id in [B, A, C] {
            client
                .commit_terminal(cancelled(id, 1, 2, Some(notice("cancelled"))))
                .await
                .unwrap();
            let outcome = client
                .commit_closed(ClosedRecord {
                    session_id: sid(id),
                    event: event("session.closed", 3),
                    operation: None,
                })
                .await
                .unwrap();
            assert!(matches!(outcome, ClosedOutcome::Closed(_)));
        }
        client.commit_root_closed(closure()).await.unwrap();
        let row = client.root(&root_id()).await.unwrap().unwrap();
        assert_eq!(row.state, RootState::Closed);
        assert_eq!(row.close_result, Some(closure().close_result));
        assert_eq!(row.updated_ms, AT_MS + 7);
        let done = client
            .tree_op(TreeOpLookup::Key(root_id(), "c".to_owned()))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (done.done_ms, done.result),
            (Some(AT_MS + 7), Some(closure().result))
        );
        // `closed` never changes back.
        assert!(matches!(
            client.commit_root_closed(closure()).await,
            Err(StoreError::Refused(_))
        ));
        assert!(matches!(
            client
                .commit_tree_op(op(root(), TreeOpKind::Close(CloseMode::Force), None))
                .await,
            Err(StoreError::Refused(_))
        ));
        assert_eq!(
            refused(&client, X, root(), &[]).await,
            TreeRefusal::ParentClosed
        );
        let row = client.root(&root_id()).await.unwrap().unwrap();
        assert_eq!(
            (row.state, row.close_result),
            (RootState::Closed, Some(closure().close_result))
        );
    });
}

/// Inserts an anchor: owned by `(session, turn)`, or a server's.
fn anchor(id: &str, owner: Option<(&str, u32)>, server: Option<&str>, proven: bool) -> String {
    let (session, turn) = owner.map_or(("NULL".to_owned(), "NULL".to_owned()), |(s, t)| {
        (format!("'{s}'"), t.to_string())
    });
    let server = server.map_or("NULL".to_owned(), |server| format!("'{server}'"));
    let absence = if proven {
        "'2026-01-01T00:00:01.000Z'"
    } else {
        "NULL"
    };
    format!(
        "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,owner_turn,
            owner_server,uid,boot_id,pid_namespace,phase,record_version,absence_time)
         VALUES ('{id}','g','m','/s',{session},{turn},{server},1000,'b','n','intent',1,{absence});"
    )
}

fn evidence(sessions: &[&str], total: u64, incomplete: bool) -> CleanupEvidence {
    CleanupEvidence {
        sessions: sessions.iter().map(|id| sid(id)).collect(),
        total,
        incomplete,
    }
}

/// Ownership §3.11: outstanding cleanup evidence is driven from the
/// unproven anchors and their links, joined to sessions as the close and
/// status predicate is: a link counts only while its server anchor has no
/// absence proof; closed sessions count; the scope is the node's
/// descendants, with the node itself for close.
#[test]
fn o1_cleanup_evidence_follows_the_predicate_and_the_scope() {
    let mut fixture = Fixture::new();
    tree(&fixture);
    let client = fixture.client();
    fixture.run(async {
        committed_child(&client, D, root(), &[]).await;
        client.commit_spawn(spawn_record(X, b'x')).await.unwrap();
    });
    fixture.raw(
        &[
            anchor("m1", Some((B, 1)), None, false),
            anchor("m2", Some((A, 1)), None, false),
            anchor("m3", None, Some("v_000000000001"), false),
            "INSERT INTO server_turns VALUES ('s_cccccccccccc',1,'m3');".to_owned(),
            anchor("m4", None, Some("v_000000000002"), true),
            "INSERT INTO server_turns VALUES ('s_dddddddddddd',1,'m4');".to_owned(),
            anchor("m5", Some((X, 1)), None, false),
            anchor("m6", Some((D, 1)), None, true),
            "UPDATE sessions SET state='closed' WHERE id='s_bbbbbbbbbbbb';".to_owned(),
        ]
        .concat(),
    );
    let client = fixture.client();
    fixture.run(async {
        let read = |node: Node, scope| {
            let client = client.clone();
            async move { client.cleanup_evidence(&node, scope).await.unwrap() }
        };
        assert_eq!(
            read(root(), EvidenceScope::Descendants).await,
            evidence(&[A, B, C], 3, false)
        );
        assert_eq!(
            read(root(), EvidenceScope::NodeAndDescendants).await,
            evidence(&[A, B, C], 3, false)
        );
        assert_eq!(
            read(session(A), EvidenceScope::Descendants).await,
            evidence(&[B], 1, false)
        );
        assert_eq!(
            read(session(A), EvidenceScope::NodeAndDescendants).await,
            evidence(&[A, B], 2, false)
        );
        assert_eq!(
            read(session(B), EvidenceScope::Descendants).await,
            evidence(&[], 0, false)
        );
        assert_eq!(
            read(session(B), EvidenceScope::NodeAndDescendants).await,
            evidence(&[B], 1, false)
        );
        assert_eq!(
            read(session(D), EvidenceScope::NodeAndDescendants).await,
            evidence(&[], 0, false)
        );
        assert!(matches!(
            client
                .cleanup_evidence(&session(X), EvidenceScope::NodeAndDescendants)
                .await,
            Err(StoreError::Constraint(_))
        ));
    });
    // Unrelated evidence ahead of this tree's exhausts the scan: the read
    // is incomplete and its total a lower bound, even with nothing found.
    let unrelated: String = (0..4096)
        .map(|index| {
            anchor(
                &format!("a{index:05}"),
                None,
                Some(&format!("v_1000000{index:05}")),
                false,
            )
        })
        .collect();
    fixture.raw(&unrelated);
    let client = fixture.client();
    fixture.run(async {
        assert_eq!(
            client
                .cleanup_evidence(&root(), EvidenceScope::Descendants)
                .await
                .unwrap(),
            evidence(&[], 0, true)
        );
    });
}

/// Ownership §3.9, §3.10: at most 64 session ids are listed; `total` counts
/// every distinct session.
#[test]
fn o1_cleanup_evidence_lists_at_most_64_sessions() {
    let mut fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async { open_root(&client, limits(32, 1)).await });
    let mut sql = String::new();
    for index in 0..70 {
        let id = format!("s_00000000{index:04}");
        write!(
            sql,
            "INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,created_ms,
                updated_ms,harness,ord,tree_root,depth)
             VALUES ('{id}',zeroblob(32),'{{}}','{{}}','idle',2,0,0,'fake',{},'{ROOT}',1);
             INSERT INTO turns(session_id,number,prompt,effective,state,queued_seq)
             VALUES ('{id}',1,'p','{{}}','queued',1);",
            index + 1
        )
        .unwrap();
        sql.push_str(&anchor(
            &format!("e{index:04}"),
            Some((&id, 1)),
            None,
            false,
        ));
        // Two anchors of one session count once.
        sql.push_str(&anchor(
            &format!("f{index:04}"),
            Some((&id, 1)),
            None,
            false,
        ));
    }
    fixture.raw(&sql);
    let client = fixture.client();
    fixture.run(async {
        let read = client
            .cleanup_evidence(&root(), EvidenceScope::Descendants)
            .await
            .unwrap();
        assert_eq!(
            (read.sessions.len(), read.total, read.incomplete),
            (64, 70, false)
        );
        assert_eq!(read.sessions[0].as_str(), "s_000000000000");
    });
}

/// A child spawn whose batch carries Core's verdict `bounds`.
async fn child_with(
    client: &StoreClient,
    (id, parent): (&str, Node),
    ancestors: &[(&str, u32)],
    bounds: Bounds,
) -> TreeRefusal {
    let receipt = client
        .commit_child_spawn(
            spawn_record(id, id.as_bytes()[2]),
            None,
            ChildSpawn {
                parent,
                ancestors: ancestors
                    .iter()
                    .map(|(id, number)| (sid(id), turn(*number)))
                    .collect(),
                bounds,
            },
        )
        .await
        .unwrap();
    match receipt {
        TreeReceipt::Refused(refusal) => refusal,
        TreeReceipt::Committed(_) => panic!("{id} committed"),
    }
}

/// Ownership O3 (§3.3 check 5, §8.1): Core's bound verdict is applied
/// last, and only to a current read. With every other check passing an
/// exceeded bound refuses a spawn or a resume with nothing written; a
/// parent closing, a depth past `max_depth` or an ancestor that accepted a
/// newer turn wins over it.
#[test]
fn o3_the_bound_verdict_comes_last_and_only_on_a_current_read() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        open_root(&client, limits(4, 3)).await;
        committed_child(&client, A, root(), &[]).await;
        committed_child(&client, B, session(A), &[(A, 1)]).await;
        committed_child(&client, C, session(B), &[(B, 1), (A, 1)]).await;
        assert_eq!(
            child_with(&client, (X, root()), &[], Bounds::Exceeded).await,
            TreeRefusal::BoundExceeded
        );
        assert_eq!(
            child_with(&client, (X, session(A)), &[(A, 1)], Bounds::Exceeded).await,
            TreeRefusal::BoundExceeded
        );
        // Depth 4 under a tree of depth 3.
        assert_eq!(
            child_with(
                &client,
                (X, session(C)),
                &[(C, 1), (B, 1), (A, 1)],
                Bounds::Exceeded
            )
            .await,
            TreeRefusal::MaxDepth
        );
        // A resume of B with an exceeded bound.
        let guard = |bounds| TreeGuard {
            ancestors: vec![(sid(A), turn(1))],
            bounds,
        };
        assert!(matches!(
            client
                .commit_tree_resume(resume(B, 2, 2), guard(Bounds::Exceeded))
                .await
                .unwrap(),
            TreeReceipt::Refused(TreeRefusal::BoundExceeded)
        ));
        // A resumed: a verdict read before it is stale, never applied.
        client
            .commit_tree_resume(
                resume(A, 2, 2),
                TreeGuard {
                    ancestors: Vec::new(),
                    bounds: Bounds::Within,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            child_with(&client, (X, session(A)), &[(A, 1)], Bounds::Exceeded).await,
            TreeRefusal::AncestorChanged
        );
        assert!(matches!(
            client
                .commit_tree_resume(resume(B, 2, 2), guard(Bounds::Exceeded))
                .await
                .unwrap(),
            TreeReceipt::Refused(TreeRefusal::AncestorChanged)
        ));
        // A closing parent.
        client
            .commit_closing(via_store::ClosingRecord {
                session_id: sid(C),
                operation: None,
            })
            .await
            .unwrap();
        assert_eq!(
            child_with(
                &client,
                (X, session(C)),
                &[(C, 1), (B, 1), (A, 2)],
                Bounds::Exceeded
            )
            .await,
            TreeRefusal::ParentClosed
        );
    });
    let counts: (i64, i64) = (
        fixture.query("SELECT count(*) FROM sessions"),
        fixture.query("SELECT count(*) FROM turns"),
    );
    assert_eq!(counts, (3, 4), "refusals wrote nothing");
}

/// Ownership O3 (§3.4): `Closing` of a session with open children writes
/// nothing and reports how many; once they are closed it commits. The
/// close result carries the session's mailbox and its open children.
#[test]
fn o3_closing_refuses_open_children_and_the_result_carries_the_mailbox() {
    let mut fixture = Fixture::new();
    let client = fixture.client();
    let closing = |id: &str| via_store::ClosingRecord {
        session_id: sid(id),
        operation: None,
    };
    fixture.run(async {
        open_root(&client, limits(4, 2)).await;
        committed_child(&client, A, root(), &[]).await;
        committed_child(&client, B, session(A), &[(A, 1)]).await;
        committed_child(&client, C, session(A), &[(A, 1)]).await;
        assert_eq!(
            client.commit_closing(closing(A)).await.unwrap(),
            via_store::ClosingOutcome::ChildrenOpen(2)
        );
        // B's turn ends: its notice is A's first.
        client
            .commit_terminal(cancelled(B, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
    });
    let admission: String =
        fixture.query(&format!("SELECT admission FROM sessions WHERE id='{A}'"));
    assert_eq!(admission, "open", "the refusal wrote nothing");
    fixture.raw(&format!(
        "UPDATE sessions SET state='closed' WHERE id IN ('{B}','{C}')"
    ));
    let client = fixture.client();
    fixture.run(async {
        assert_eq!(
            client.commit_closing(closing(A)).await.unwrap(),
            via_store::ClosingOutcome::Closing
        );
        client
            .commit_terminal(cancelled(A, 1, 2, Some(notice("cancelled"))))
            .await
            .unwrap();
        let ClosedOutcome::Closed(result) = client
            .commit_closed(ClosedRecord {
                session_id: sid(A),
                event: event("session.closed", 3),
                operation: None,
            })
            .await
            .unwrap()
        else {
            panic!("A did not close");
        };
        assert_eq!(
            (&result["mailbox"], &result["open_children"]),
            (&json!({"head":1,"acked_through":0,"pending":1}), &json!(0)),
            "{result}"
        );
        // A session outside every tree reports an empty mailbox.
        let x = client.commit_keyed_spawn(spawn_record(X, 9), None).await;
        assert!(x.is_ok());
        client.commit_closing(closing(X)).await.unwrap();
        client
            .commit_terminal(cancelled(X, 1, 2, None))
            .await
            .unwrap();
        let ClosedOutcome::Closed(result) = client
            .commit_closed(ClosedRecord {
                session_id: sid(X),
                event: event("session.closed", 3),
                operation: None,
            })
            .await
            .unwrap()
        else {
            panic!("X did not close");
        };
        assert_eq!(
            (&result["mailbox"], &result["open_children"]),
            (&json!({"head":0,"acked_through":0,"pending":0}), &json!(0)),
            "{result}"
        );
    });
}
