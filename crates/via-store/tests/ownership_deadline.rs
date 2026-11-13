//! Ownership O5 in the Store (bead via-dz3.4, ownership §3.8, §6.3): the
//! submission gate's deadline condition and the expiry batch
//! `queued → failed(deadline_tree)` with its notice, which a durable stop
//! intent wins over.
#![expect(clippy::unwrap_used, reason = "test fixtures fail loudly")]

use serde_json::{Value, json};
use tempfile::TempDir;
use via_store::{
    ChildSpawn, ClosingRecord, EXPIRY_STOPPED, Node, RootId, RootRecord, SessionId, SpawnRecord,
    Store, StoreClient, StoreError, SubmissionGate, SubmissionRecord, TerminalRecord, TreeLimits,
    TreeOpIntent, TreeOpKind, TreeReceipt, TurnNumber,
};

#[path = "support/v10.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod v10;

const ROOT: &str = "r_9c2kq7m1zt4a";
const A: &str = "s_aaaaaaaaaaaa";
const B: &str = "s_bbbbbbbbbbbb";
/// The receipts' time, Unix ms: 2026-01-01T00:00:00.000Z, the events'.
const AT_MS: i64 = 1_767_225_600_000;
/// The tree's deadline.
const DEADLINE_MS: i64 = AT_MS + 60_000;

fn sid(id: &str) -> SessionId {
    SessionId::try_from(id).unwrap()
}

fn turn(number: u32) -> TurnNumber {
    TurnNumber::try_from(number).unwrap()
}

fn root() -> Node {
    Node::Root(RootId::try_from(ROOT).unwrap())
}

fn event(kind: &str, seq: u64) -> Value {
    json!({"type":kind,"seq":seq,"at":"2026-01-01T00:00:00.000Z"})
}

struct Fixture {
    state: TempDir,
    store: Store,
    runtime: tokio::runtime::Runtime,
}

impl Fixture {
    /// A root with a deadline and children `A` and `B`, each with turn 1
    /// queued.
    fn new() -> Self {
        let state = v10::private_dir();
        let store = Store::open(state.path()).unwrap();
        let fixture = Self {
            state,
            store,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
        };
        let client = fixture.client();
        fixture.runtime.block_on(async {
            client
                .commit_root(
                    RootRecord {
                        root_id: RootId::try_from(ROOT).unwrap(),
                        handle_hash: [1_u8; 32],
                        receipt: json!({"root_id":ROOT,"state":"open"}),
                        label: None,
                        limits: TreeLimits {
                            max_children: 4,
                            max_depth: 1,
                        },
                        deadline_ms: Some(DEADLINE_MS),
                        ceiling: None,
                        created_ms: AT_MS - 1000,
                    },
                    None,
                )
                .await
                .unwrap();
            for (id, hash) in [(A, 2), (B, 3)] {
                let spawned = client
                    .commit_child_spawn(
                        SpawnRecord {
                            session_id: sid(id),
                            handle_hash: [hash; 32],
                            receipt: json!({"state":"queued"}),
                            params: json!({"harness":"fake"}),
                            label: None,
                            prompt: "p".into(),
                            effective: json!({}),
                            initial_event: event("turn.queued", 1),
                        },
                        None,
                        ChildSpawn {
                            parent: root(),
                            ancestors: Vec::new(),
                        },
                    )
                    .await
                    .unwrap();
                assert!(matches!(spawned, TreeReceipt::Committed(_)));
            }
        });
        fixture
    }

    fn client(&self) -> StoreClient {
        self.store.client()
    }

    fn run<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let conn = rusqlite::Connection::open_with_flags(
            v10::store(self.state.path()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Turn 1 of every child, `id:state`, and the events after `turn.queued`.
    fn turns(&self) -> String {
        self.query(
            "SELECT group_concat(t.session_id||':'||t.state||':'||coalesce(\
             (SELECT group_concat(type,',') FROM events e WHERE e.session_id=t.session_id \
             AND e.seq>1),'-'),' ') FROM (SELECT * FROM turns ORDER BY session_id) t",
        )
    }

    /// The root's mailbox, `child:state:failure_class` in order.
    fn mail(&self) -> String {
        self.query(
            "SELECT coalesce(group_concat(child||':'||json_extract(notice,'$.state')||':'||\
             coalesce(json_extract(notice,'$.failure_class'),'-'),' '),'') \
             FROM (SELECT * FROM mail ORDER BY seq)",
        )
    }
}

fn submission(id: &str) -> SubmissionRecord {
    SubmissionRecord {
        session_id: sid(id),
        turn: turn(1),
        event: event("turn.submitted", 2),
    }
}

/// `id`'s turn 1 expired at sequence 2.
fn expiry(id: &str) -> TerminalRecord {
    TerminalRecord {
        session_id: sid(id),
        turn: turn(1),
        envelope: json!({"state":"failed","revision":0,
            "failure":{"class":"deadline_tree"},"cancel":null}),
        event: event("turn.ended", 2),
        steps: Vec::new(),
        link_released: false,
        notice: Some(json!({"state":"failed","failure_class":"deadline_tree","warnings":[]})),
    }
}

/// Ownership §3.8, §6.3: the submission transaction refuses a tree turn at
/// or after its tree's deadline, as known not committed with the gate's
/// reason, and writes nothing; before the deadline it commits.
#[test]
fn o5_the_submission_gate_refuses_a_tree_turn_at_its_deadline() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        for now in [DEADLINE_MS, DEADLINE_MS + 1] {
            let refused = client
                .commit_gated_submission(submission(A), now)
                .await
                .unwrap_err();
            assert_eq!(
                SubmissionGate::of(&refused),
                Some(SubmissionGate::TreeDeadline),
                "{refused:?}"
            );
        }
        // Without a gate time, the event's time is the gate's.
        let mut late = submission(A);
        late.event["at"] = json!("2026-01-01T00:01:00.000Z");
        let refused = client.commit_submission(late).await.unwrap_err();
        assert_eq!(
            SubmissionGate::of(&refused),
            Some(SubmissionGate::TreeDeadline)
        );
        client
            .commit_gated_submission(submission(B), DEADLINE_MS - 1)
            .await
            .unwrap();
    });
    assert_eq!(SubmissionGate::of(&StoreError::Refused("other")), None);
    assert_eq!(
        fixture.turns(),
        format!("{A}:queued:- {B}:running:turn.submitted")
    );
}

/// Ownership §6.3: the expiry batch commits a queued turn
/// `failed(deadline_tree)` with its `turn.ended` and its notice in one
/// transaction; a submitted turn, or a second expiry, is refused as a
/// constraint, nothing written.
#[test]
fn o5_the_expiry_batch_fails_a_queued_tree_turn_with_its_notice() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.run(async {
        client.commit_tree_expiry(expiry(A)).await.unwrap();
        let again = client.commit_tree_expiry(expiry(A)).await;
        assert!(matches!(again, Err(StoreError::Constraint(_))), "{again:?}");
        client
            .commit_gated_submission(submission(B), AT_MS)
            .await
            .unwrap();
        let mut running = expiry(B);
        running.event = event("turn.ended", 3);
        let refused = client.commit_tree_expiry(running).await;
        assert!(
            matches!(refused, Err(StoreError::Constraint(_))),
            "{refused:?}"
        );
    });
    assert_eq!(
        fixture.turns(),
        format!("{A}:failed:turn.ended {B}:running:turn.submitted")
    );
    assert_eq!(fixture.mail(), format!("{A}:failed:deadline_tree"));
}

/// Ownership §6.3: a durable stop intent wins over expiry. A `closing`
/// session's queued turn, and one in the subtree of an open operation on
/// the root, are refused with [`EXPIRY_STOPPED`], nothing written; the
/// stop's owner settles them.
#[test]
fn o5_a_durable_stop_intent_wins_over_expiry() {
    let fixture = Fixture::new();
    let client = fixture.client();
    let stopped = |result: Result<(), StoreError>| matches!(result, Err(StoreError::Refused(reason)) if reason == EXPIRY_STOPPED);
    fixture.run(async {
        client
            .commit_closing(ClosingRecord {
                session_id: sid(A),
                operation: None,
            })
            .await
            .unwrap();
        assert!(stopped(client.commit_tree_expiry(expiry(A)).await));
        client
            .commit_tree_op(TreeOpIntent {
                node: root(),
                kind: TreeOpKind::Cancel,
                key: None,
                deadline_ms: AT_MS + 10_000,
                created_ms: AT_MS,
            })
            .await
            .unwrap();
        assert!(stopped(client.commit_tree_expiry(expiry(B)).await));
    });
    assert_eq!(fixture.turns(), format!("{A}:queued:- {B}:queued:-"));
    assert_eq!(fixture.mail(), "");
}
