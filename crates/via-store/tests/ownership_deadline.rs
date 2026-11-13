//! Ownership O5 in the Store (bead via-dz3.4, ownership §3.3, §3.8, §6.3):
//! every deadline comparison reads the tree deadline clock inside its
//! transaction (the submission gate, the child spawn and tree resume
//! receipts, the expiry batch), never an event's time; the expiry batch
//! `queued → failed(deadline_tree)` with its notice, which a durable stop
//! intent wins over; and the sweep's bounded read of a tree's expirable
//! turns.
#![expect(clippy::unwrap_used, reason = "test fixtures fail loudly")]

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use serde_json::{Value, json};
use tempfile::TempDir;
use via_store::{
    Bounds, ChildSpawn, CloseMode, ClosingRecord, DeadlineClock, EXPIRY_STOPPED, Node,
    ResumeRecord, RootId, RootRecord, SessionId, SpawnRecord, Store, StoreClient, StoreError,
    SubmissionGate, SubmissionRecord, Submitted, TerminalRecord, TreeGuard, TreeLimits,
    TreeOpIntent, TreeOpKind, TreeReceipt, TreeRefusal, TurnNumber,
};

#[path = "support/v10.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod v10;

const ROOT: &str = "r_9c2kq7m1zt4a";
/// A second root, without a deadline.
const PLAIN: &str = "r_0000000000aa";
const A: &str = "s_aaaaaaaaaaaa";
const B: &str = "s_bbbbbbbbbbbb";
const C: &str = "s_cccccccccccc";
const X: &str = "s_xxxxxxxxxxxx";
/// The events' time, Unix ms: 2026-01-01T00:00:00.000Z. Every receipt and
/// submission below carries it, before the deadline.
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

fn root_record(id: &str, hash: u8, deadline_ms: Option<i64>) -> RootRecord {
    RootRecord {
        root_id: RootId::try_from(id).unwrap(),
        handle_hash: [hash; 32],
        receipt: json!({"root_id":id,"state":"open"}),
        label: None,
        limits: TreeLimits {
            max_children: 8,
            max_depth: 2,
        },
        deadline_ms,
        ceiling: None,
        created_ms: AT_MS - 1000,
    }
}

fn spawn_record(id: &str) -> SpawnRecord {
    SpawnRecord {
        session_id: sid(id),
        handle_hash: [id.as_bytes()[2]; 32],
        receipt: json!({"state":"queued"}),
        params: json!({"harness":"fake"}),
        label: None,
        prompt: "p".into(),
        effective: json!({}),
        initial_event: event("turn.queued", 1),
    }
}

struct Fixture {
    state: TempDir,
    store: Store,
    runtime: tokio::runtime::Runtime,
    /// The deadline clock's reading, Unix ms.
    now: Arc<AtomicI64>,
}

impl Fixture {
    /// Root [`ROOT`] with a deadline and children `A` and `B`, each with
    /// turn 1 queued; root [`PLAIN`], without one, and its child `C`. The
    /// clock reads [`AT_MS`].
    fn new() -> Self {
        let state = v10::private_dir();
        let store = Store::open(state.path()).unwrap();
        let now = Arc::new(AtomicI64::new(AT_MS));
        let reading = Arc::clone(&now);
        assert!(store.set_deadline_clock(DeadlineClock::new(move || {
            reading.load(Ordering::SeqCst)
        })));
        let fixture = Self {
            state,
            store,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            now,
        };
        let client = fixture.client();
        fixture.run(async {
            for (id, hash, deadline) in [(ROOT, 1, Some(DEADLINE_MS)), (PLAIN, 2, None)] {
                client
                    .commit_root(root_record(id, hash, deadline), None)
                    .await
                    .unwrap();
            }
            for id in [A, B] {
                assert!(matches!(
                    spawn(&client, id, root()).await,
                    TreeReceipt::Committed(_)
                ));
            }
            let plain = Node::Root(RootId::try_from(PLAIN).unwrap());
            assert!(matches!(
                spawn(&client, C, plain).await,
                TreeReceipt::Committed(_)
            ));
        });
        fixture
    }

    fn client(&self) -> StoreClient {
        self.store.client()
    }

    fn run<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    fn at(&self, now: i64) {
        self.now.store(now, Ordering::SeqCst);
    }

    fn query<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let conn = rusqlite::Connection::open_with_flags(
            v10::store(self.state.path()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        conn.query_row(sql, [], |row| row.get(0)).unwrap()
    }

    /// Every turn, `session/number:state`, with its session's events after
    /// `turn.queued` (each session has one turn when this is read).
    fn turns(&self) -> String {
        self.query(
            "SELECT group_concat(t.session_id||'/'||t.number||':'||t.state||':'||coalesce(\
             (SELECT group_concat(type,',') FROM events e WHERE e.session_id=t.session_id \
             AND e.seq>1),'-'),' ') \
             FROM (SELECT * FROM turns ORDER BY session_id,number) t",
        )
    }

    /// The mailboxes, `child:state:failure_class` in order.
    fn mail(&self) -> String {
        self.query(
            "SELECT coalesce(group_concat(child||':'||json_extract(notice,'$.state')||':'||\
             coalesce(json_extract(notice,'$.failure_class'),'-'),' '),'') \
             FROM (SELECT * FROM mail ORDER BY owner,seq)",
        )
    }
}

async fn spawn(
    client: &StoreClient,
    id: &str,
    parent: Node,
) -> TreeReceipt<via_store::ReceiptRecord> {
    let child = ChildSpawn {
        parent,
        ancestors: Vec::new(),
        bounds: Bounds::Within,
    };
    spawn_child(client, id, child).await
}

async fn spawn_child(
    client: &StoreClient,
    id: &str,
    child: ChildSpawn,
) -> TreeReceipt<via_store::ReceiptRecord> {
    client
        .commit_child_spawn(spawn_record(id), None, child)
        .await
        .unwrap()
}

async fn resume(client: &StoreClient, id: &str) -> TreeReceipt<()> {
    let guard = TreeGuard {
        ancestors: Vec::new(),
        bounds: Bounds::Within,
    };
    resume_guarded(client, id, guard).await
}

async fn resume_guarded(client: &StoreClient, id: &str, guard: TreeGuard) -> TreeReceipt<()> {
    client
        .commit_tree_resume(
            ResumeRecord {
                session_id: sid(id),
                turn: turn(2),
                prompt: "p".into(),
                effective: json!({}),
                event: event("turn.queued", 2),
                operation: None,
            },
            guard,
        )
        .await
        .unwrap()
}

fn refusal<T>(receipt: &TreeReceipt<T>) -> Option<TreeRefusal> {
    match receipt {
        TreeReceipt::Refused(refusal) => Some(*refusal),
        TreeReceipt::Committed(_) => None,
    }
}

fn submission(id: &str) -> SubmissionRecord {
    SubmissionRecord {
        session_id: sid(id),
        turn: turn(1),
        event: event("turn.submitted", 2),
    }
}

/// `id`'s turn 1 expired at sequence `seq`.
fn expiry(id: &str, seq: u64) -> TerminalRecord {
    TerminalRecord {
        session_id: sid(id),
        turn: turn(1),
        envelope: json!({"state":"failed","revision":0,
            "failure":{"class":"deadline_tree"},"cancel":null}),
        event: event("turn.ended", seq),
        steps: Vec::new(),
        link_released: false,
        notice: Some(json!({"state":"failed","failure_class":"deadline_tree","warnings":[]})),
    }
}

fn stopped(result: &Result<(), StoreError>) -> bool {
    matches!(result, Err(StoreError::Refused(reason)) if *reason == EXPIRY_STOPPED)
}

fn constraint(result: &Result<(), StoreError>) -> bool {
    matches!(result, Err(StoreError::Constraint(_)))
}

fn op(kind: TreeOpKind, node: Node) -> TreeOpIntent {
    TreeOpIntent {
        node,
        kind,
        key: None,
        deadline_ms: AT_MS + 10_000,
        created_ms: AT_MS,
    }
}

/// Ownership §3.8, §6.3 (fix round 1 #1): the submission transaction
/// reads the deadline clock itself. Every submission carries an event time
/// before the deadline; with the clock at or past it the tree turn is
/// gated, `TreeDeadline`, writing nothing. Before it, and outside a
/// deadline, it commits.
#[test]
fn o5_the_submission_gate_reads_the_clock_in_its_transaction() {
    let fixture = Fixture::new();
    let client = fixture.client();
    for now in [DEADLINE_MS, DEADLINE_MS + 1] {
        fixture.at(now);
        assert_eq!(
            fixture
                .run(client.commit_submission(submission(A)))
                .unwrap(),
            Submitted::Gated(SubmissionGate::TreeDeadline)
        );
    }
    assert_eq!(
        fixture
            .run(client.commit_submission(submission(C)))
            .unwrap(),
        Submitted::Committed
    );
    fixture.at(DEADLINE_MS - 1);
    assert_eq!(
        fixture
            .run(client.commit_submission(submission(B)))
            .unwrap(),
        Submitted::Committed
    );
    assert_eq!(
        fixture.turns(),
        format!("{A}/1:queued:- {B}/1:running:turn.submitted {C}/1:running:turn.submitted")
    );
}

/// Ownership §3.3, §6.3 (fix round 1 #2, #9): a child spawn and a tree
/// resume read the deadline clock inside their transactions, whatever
/// their events' time; the accepted order holds there: the parent open,
/// then a covering operation, then the deadline. A refusal writes nothing.
#[test]
fn o5_receipts_read_the_clock_in_their_transactions_in_order() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.at(DEADLINE_MS);
    assert_eq!(
        refusal(&fixture.run(spawn(&client, X, root()))),
        Some(TreeRefusal::DeadlinePassed)
    );
    assert_eq!(
        refusal(&fixture.run(resume(&client, A))),
        Some(TreeRefusal::DeadlinePassed)
    );
    // A covering operation comes before the deadline, for both receipts.
    let cancel = fixture.run(client.commit_tree_op(op(TreeOpKind::Cancel, root())));
    let cancel = cancel.unwrap();
    assert_eq!(
        refusal(&fixture.run(spawn(&client, X, root()))),
        Some(TreeRefusal::TreeOperation)
    );
    assert_eq!(
        refusal(&fixture.run(resume(&client, A))),
        Some(TreeRefusal::TreeOperation)
    );
    fixture
        .run(client.commit_tree_op_done(cancel.id, json!({}), AT_MS))
        .unwrap();
    // A closing root comes before both.
    fixture
        .run(client.commit_tree_op(op(TreeOpKind::Close(CloseMode::Graceful), root())))
        .unwrap();
    assert_eq!(
        refusal(&fixture.run(spawn(&client, X, root()))),
        Some(TreeRefusal::ParentClosed)
    );
    let sessions: i64 = fixture.query("SELECT count(*) FROM sessions");
    let turns: i64 = fixture.query("SELECT count(*) FROM turns");
    assert_eq!((sessions, turns), (3, 3), "refusals wrote nothing");

    // Before the deadline both commit, whatever the clock read earlier.
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.at(DEADLINE_MS - 1);
    assert_eq!(refusal(&fixture.run(spawn(&client, X, root()))), None);
    assert_eq!(refusal(&fixture.run(resume(&client, A))), None);
}

/// Integration with O3 (ownership §3.3 order, §8.1): under a session
/// parent, a receipt both past the deadline and refused by its bound
/// verdict is `DeadlinePassed`, since the bound verdict comes last; before
/// the deadline the same receipt is `BoundExceeded`. Both for a child spawn
/// under `A` and for a resume of a child of `A`.
#[test]
fn o5_a_deadline_comes_before_the_bound_verdict_under_a_session_parent() {
    const Y: &str = "s_yyyyyyyyyyyy";
    let fixture = Fixture::new();
    let client = fixture.client();
    let parent = Node::Session(sid(A));
    let child = |bounds| ChildSpawn {
        parent: parent.clone(),
        ancestors: vec![(sid(A), turn(1))],
        bounds,
    };
    let guard = |bounds| TreeGuard {
        ancestors: vec![(sid(A), turn(1))],
        bounds,
    };
    assert!(matches!(
        fixture.run(spawn_child(&client, X, child(Bounds::Within))),
        TreeReceipt::Committed(_)
    ));
    assert_eq!(
        refusal(&fixture.run(spawn_child(&client, Y, child(Bounds::Exceeded)))),
        Some(TreeRefusal::BoundExceeded)
    );
    assert_eq!(
        refusal(&fixture.run(resume_guarded(&client, X, guard(Bounds::Exceeded)))),
        Some(TreeRefusal::BoundExceeded)
    );
    fixture.at(DEADLINE_MS);
    assert_eq!(
        refusal(&fixture.run(spawn_child(&client, Y, child(Bounds::Exceeded)))),
        Some(TreeRefusal::DeadlinePassed)
    );
    assert_eq!(
        refusal(&fixture.run(resume_guarded(&client, X, guard(Bounds::Exceeded)))),
        Some(TreeRefusal::DeadlinePassed)
    );
    let sessions: i64 = fixture.query("SELECT count(*) FROM sessions");
    let turns: i64 = fixture.query("SELECT count(*) FROM turns");
    assert_eq!((sessions, turns), (4, 4), "refusals wrote nothing");
}

/// Ownership §6.3: at or past the deadline, the expiry batch commits a
/// queued turn `failed(deadline_tree)` with its `turn.ended` and its notice
/// in one transaction. A second expiry, or one of a submitted turn, is a
/// constraint failure, nothing written.
#[test]
fn o5_the_expiry_batch_fails_a_queued_tree_turn_with_its_notice() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture
        .run(client.commit_submission(submission(B)))
        .unwrap();
    fixture.at(DEADLINE_MS);
    fixture
        .run(client.commit_tree_expiry(expiry(A, 2)))
        .unwrap();
    assert!(constraint(
        &fixture.run(client.commit_tree_expiry(expiry(A, 3)))
    ));
    assert!(constraint(
        &fixture.run(client.commit_tree_expiry(expiry(B, 3)))
    ));
    assert_eq!(
        fixture.turns(),
        format!("{A}/1:failed:turn.ended {B}/1:running:turn.submitted {C}/1:queued:-")
    );
    assert_eq!(fixture.mail(), format!("{A}:failed:deadline_tree"));
}

/// Ownership §6.3 (fix round 1 #10): the expiry batch takes only its own
/// transition. Another class or state, a turn before its tree's deadline,
/// a tree without a deadline and a session outside every tree are each a
/// constraint failure, nothing written.
#[test]
fn o5_the_expiry_batch_refuses_any_other_transition() {
    let fixture = Fixture::new();
    let client = fixture.client();
    let mut wall = expiry(A, 2);
    wall.envelope["failure"]["class"] = json!("deadline_wall");
    let mut cancelled = expiry(A, 2);
    cancelled.envelope["state"] = json!("cancelled");
    fixture.at(DEADLINE_MS);
    assert!(constraint(&fixture.run(client.commit_tree_expiry(wall))));
    assert!(constraint(
        &fixture.run(client.commit_tree_expiry(cancelled))
    ));
    // Root `PLAIN` has no deadline.
    assert!(constraint(
        &fixture.run(client.commit_tree_expiry(expiry(C, 2)))
    ));
    fixture.at(DEADLINE_MS - 1);
    assert!(constraint(
        &fixture.run(client.commit_tree_expiry(expiry(A, 2)))
    ));
    // A session outside every tree.
    fixture.run(client.commit_spawn(spawn_record(X))).unwrap();
    fixture.at(DEADLINE_MS);
    let mut outside = expiry(X, 2);
    outside.notice = None;
    assert!(constraint(&fixture.run(client.commit_tree_expiry(outside))));
    assert_eq!(
        fixture.turns(),
        format!("{A}/1:queued:- {B}/1:queued:- {C}/1:queued:- {X}/1:queued:-")
    );
    assert_eq!(fixture.mail(), "");
}

/// Ownership §6.3: a durable stop intent wins over expiry. A `closing`
/// session's queued turn, and one in the subtree of an open operation on
/// the root, are refused with [`EXPIRY_STOPPED`], nothing written; a
/// cancel on a session node is not that session's own stop.
#[test]
fn o5_a_durable_stop_intent_wins_over_expiry() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.at(DEADLINE_MS);
    fixture
        .run(client.commit_closing(ClosingRecord {
            session_id: sid(A),
            operation: None,
        }))
        .unwrap();
    assert!(stopped(
        &fixture.run(client.commit_tree_expiry(expiry(A, 2)))
    ));
    let on_b = fixture
        .run(client.commit_tree_op(op(TreeOpKind::Cancel, Node::Session(sid(B)))))
        .unwrap();
    fixture
        .run(client.commit_tree_expiry(expiry(B, 2)))
        .unwrap();
    fixture
        .run(client.commit_tree_op_done(on_b.id, json!({}), AT_MS))
        .unwrap();
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.at(DEADLINE_MS);
    fixture
        .run(client.commit_tree_op(op(TreeOpKind::Cancel, root())))
        .unwrap();
    assert!(stopped(
        &fixture.run(client.commit_tree_expiry(expiry(B, 2)))
    ));
    assert_eq!(fixture.turns().matches(":queued:-").count(), 3);
    assert_eq!(fixture.mail(), "");
}

/// Ownership §3.8, §6.3 (O4 with O5): one submission gate, its stop
/// conditions first, so a stop wins over expiry. Past the deadline, a
/// `closing` session's turn is gated `Closing`, and one an open cancel on
/// the root covers `TreeCancel`; once that operation is done, the deadline
/// gates it, `TreeDeadline`. An open close marks its subtree `closing` in
/// its acceptance, so it gates it `Closing`. Nothing is written by any of
/// them.
#[test]
fn o4_o5_the_one_gate_puts_a_stop_before_the_deadline() {
    let fixture = Fixture::new();
    let client = fixture.client();
    fixture.at(DEADLINE_MS);
    let gate = |id: &str| {
        fixture
            .run(client.commit_submission(submission(id)))
            .unwrap()
    };
    fixture
        .run(client.commit_closing(ClosingRecord {
            session_id: sid(A),
            operation: None,
        }))
        .unwrap();
    assert_eq!(gate(A), Submitted::Gated(SubmissionGate::Closing));
    let cancel = fixture
        .run(client.commit_tree_op(op(TreeOpKind::Cancel, root())))
        .unwrap();
    assert_eq!(gate(B), Submitted::Gated(SubmissionGate::TreeCancel));
    fixture
        .run(client.commit_tree_op_done(cancel.id, json!({}), AT_MS))
        .unwrap();
    assert_eq!(gate(B), Submitted::Gated(SubmissionGate::TreeDeadline));
    fixture
        .run(client.commit_tree_op(op(TreeOpKind::Close(CloseMode::Graceful), root())))
        .unwrap();
    assert_eq!(gate(B), Submitted::Gated(SubmissionGate::Closing));
    assert_eq!(fixture.turns().matches(":queued:-").count(), 3);
}

/// The sweep's rows for [`ROOT`], `session/number`, sorted.
fn expirable(fixture: &Fixture) -> Vec<String> {
    let tree = RootId::try_from(ROOT).unwrap();
    let mut rows: Vec<String> = fixture
        .run(fixture.client().tree_expirable(&tree))
        .unwrap()
        .into_iter()
        .map(|(session, turn)| format!("{session}/{}", turn.get()))
        .collect();
    rows.sort();
    rows
}

/// Ownership §6.3 (fix round 1 #3, #7): the sweep reads the tree's
/// expirable turns from the Store: queued and never submitted, in sessions
/// whose admission is `open`, less those an open operation stops; another
/// tree's are not read.
#[test]
fn o5_the_sweep_reads_the_trees_expirable_turns() {
    let fixture = Fixture::new();
    let client = fixture.client();
    assert_eq!(expirable(&fixture), [format!("{A}/1"), format!("{B}/1")]);
    fixture
        .run(client.commit_submission(submission(A)))
        .unwrap();
    assert_eq!(expirable(&fixture), [format!("{B}/1")]);
    assert_eq!(refusal(&fixture.run(resume(&client, B))), None);
    assert_eq!(expirable(&fixture), [format!("{B}/1"), format!("{B}/2")]);
    fixture
        .run(client.commit_closing(ClosingRecord {
            session_id: sid(B),
            operation: None,
        }))
        .unwrap();
    assert!(expirable(&fixture).is_empty());

    let fixture = Fixture::new();
    let client = fixture.client();
    fixture
        .run(client.commit_tree_op(op(TreeOpKind::Cancel, root())))
        .unwrap();
    assert!(expirable(&fixture).is_empty());
}
