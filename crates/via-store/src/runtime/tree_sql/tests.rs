//! Bounded work of the live-tree reads (ownership §6.2, §3.11) and of the
//! queued-turn reads a tree receipt, snapshot or cancellation runs: each one
//! seeks the live rows through an index, so closed sessions, terminal turns,
//! completed operations and a large server-link group add no work. Checked
//! deterministically on the bundled SQLite: the query plan names its index
//! and has no full scan, and the statement's VM step count is the same with
//! light and with heavy history.

use rusqlite::{Connection, StatementStatus, ToSql};

use super::{
    CHILD_COUNTS, CHILDREN_OPEN, EVIDENCE_ROWS, LIVE_TURNS, OPEN_OPERATION, OPEN_OPS_PAGE,
    SUBTREE_OPEN, TREE_HAS_OPEN, TREE_OPEN, TREE_QUEUED, TREE_TURNS, UNPROVEN_TURN,
    read_cleanup_evidence,
};
use crate::{
    EVIDENCE_SCAN, EvidenceScope, Node, RootId, STATUS_QUEUE,
    runtime::sql::{
        QUEUED_NUMBERS, QUEUED_PAGE, RESUME_HEAD, SCHEMA_V10, SCHEMA_V11, STATUS_QUEUE_TURNS,
        snapshot_sql,
    },
};

const ROOT: &str = "r_000000000001";
/// A live child of the root, with terminal history, a running turn and two
/// queued ones.
const PARENT: &str = "s_100000000001";
/// A live child of `PARENT`.
const CHILD: &str = "s_100000000002";

fn session(conn: &Connection, id: &str, state: &str, parent: Option<&str>, depth: u32) {
    conn.execute(
        "INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,created_ms,updated_ms,
            harness,ord,tree_root,parent_session,depth)
         VALUES (?1,zeroblob(32),'{}','{}',?2,2,0,0,'fake',
            (SELECT coalesce(max(ord),0)+1 FROM sessions),?3,?4,?5)",
        rusqlite::params![id, state, ROOT, parent, depth],
    )
    .unwrap();
}

/// A v11 Store whose tree has two live sessions and `churn` closed sessions
/// under each live level, `churn` terminal turns of `PARENT`, `churn`
/// completed operations and proven anchors, and one unproven server anchor
/// with `links` turn links.
fn store(churn: u32, links: u32) -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    // The link rows name turns that do not exist; only reads run here.
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys=OFF;BEGIN;{SCHEMA_V10}{SCHEMA_V11}COMMIT;"
    ))
    .unwrap();
    conn.execute_batch(&format!(
        "INSERT INTO roots(id,handle_hash,receipt,state,max_children,max_depth,created_ms,updated_ms)
         VALUES ('{ROOT}',zeroblob(32),'{{}}','open',32,4,0,0);"
    ))
    .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    session(&tx, PARENT, "active", None, 1);
    session(&tx, CHILD, "idle", Some(PARENT), 2);
    for index in 0..churn {
        session(&tx, &format!("s_2{index:011}"), "closed", None, 1);
        session(&tx, &format!("s_3{index:011}"), "closed", Some(PARENT), 2);
    }
    let mut turn = tx
        .prepare(
            "INSERT INTO turns(session_id,number,prompt,effective,state,queued_seq,ended_seq)
             VALUES (?1,?2,'p','{}',?3,?2,?4)",
        )
        .unwrap();
    for number in 1..=churn {
        turn.execute(rusqlite::params![PARENT, number, "completed", number])
            .unwrap();
    }
    for (offset, state) in [(1, "running"), (2, "queued"), (3, "queued")] {
        turn.execute(rusqlite::params![
            PARENT,
            churn + offset,
            state,
            None::<u32>
        ])
        .unwrap();
    }
    drop(turn);
    let mut op = tx
        .prepare(
            "INSERT INTO tree_ops(root,kind,deadline_ms,targets,created_ms,done_ms)
             VALUES (?1,'cancel',0,'[]',0,?2)",
        )
        .unwrap();
    for _ in 0..churn {
        op.execute(rusqlite::params![ROOT, 1]).unwrap();
    }
    op.execute(rusqlite::params![ROOT, None::<i64>]).unwrap();
    drop(op);
    let mut anchor = tx
        .prepare(
            "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,owner_turn,
                owner_server,uid,boot_id,pid_namespace,phase,record_version,absence_time)
             VALUES (?1,'g','m','/s',?2,?3,?4,1000,'b','n','intent',1,?5)",
        )
        .unwrap();
    for number in 1..=churn {
        let id = format!("a{number:08}");
        anchor
            .execute(rusqlite::params![
                id,
                PARENT,
                number,
                None::<&str>,
                "proven"
            ])
            .unwrap();
    }
    anchor
        .execute(rusqlite::params![
            "z",
            None::<&str>,
            None::<u32>,
            "v_000000000001",
            None::<&str>
        ])
        .unwrap();
    drop(anchor);
    let mut link = tx
        .prepare("INSERT INTO server_turns VALUES (?1,1,'z')")
        .unwrap();
    for index in 0..links {
        link.execute([format!("s_4{index:011}")]).unwrap();
    }
    drop(link);
    tx.commit().unwrap();
    conn
}

/// One read: its name, SQL, parameters and the index its plan must use.
struct Read {
    name: &'static str,
    sql: String,
    params: Vec<Box<dyn ToSql>>,
    index: &'static str,
}

fn read(name: &'static str, sql: &str, params: Vec<Box<dyn ToSql>>, index: &'static str) -> Read {
    Read {
        name,
        sql: sql.to_owned(),
        params,
        index,
    }
}

/// O2: the `status` counts read live rows only (ownership §3.11).
fn status_reads() -> Vec<Read> {
    vec![
        read(
            "status children of the root",
            CHILD_COUNTS,
            vec![Box::new(ROOT), Box::new(None::<&str>)],
            "sessions_children",
        ),
        read(
            "status children of a session",
            CHILD_COUNTS,
            vec![Box::new(ROOT), Box::new(PARENT)],
            "sessions_children",
        ),
        read(
            "status tree turns",
            TREE_TURNS,
            vec![Box::new(ROOT)],
            "sessions_tree",
        ),
        read(
            "expiry sweep",
            TREE_QUEUED,
            vec![Box::new(ROOT)],
            "sessions_tree",
        ),
        // O4: a cancel target's own cleanup evidence (ownership §3.9).
        read(
            "target cleanup evidence",
            UNPROVEN_TURN,
            vec![Box::new(PARENT), Box::new(1)],
            "anchors_unproven_turn",
        ),
    ]
}

fn reads() -> Vec<Read> {
    let mut reads = vec![
        read(
            "fan-out of the root",
            CHILDREN_OPEN,
            vec![Box::new(ROOT), Box::new(None::<&str>)],
            "sessions_children",
        ),
        read(
            "fan-out of a session",
            CHILDREN_OPEN,
            vec![Box::new(ROOT), Box::new(PARENT)],
            "sessions_children",
        ),
        read("tree cap", TREE_OPEN, vec![Box::new(ROOT)], "sessions_tree"),
        read(
            "root closure",
            TREE_HAS_OPEN,
            vec![Box::new(ROOT)],
            "sessions_tree",
        ),
        read(
            "subtree of the root",
            SUBTREE_OPEN,
            vec![Box::new(ROOT), Box::new(None::<&str>)],
            "sessions_tree",
        ),
        read(
            "subtree of a session",
            SUBTREE_OPEN,
            vec![Box::new(ROOT), Box::new(PARENT)],
            "sessions_tree",
        ),
        read(
            "cancel targets",
            LIVE_TURNS,
            vec![Box::new(PARENT)],
            "turns_live",
        ),
        read(
            "open operation",
            OPEN_OPERATION,
            vec![Box::new(ROOT)],
            "tree_ops_open",
        ),
        read(
            "recovery page",
            OPEN_OPS_PAGE,
            vec![Box::new(""), Box::new(256)],
            "tree_ops_open",
        ),
        read(
            "cleanup evidence",
            EVIDENCE_ROWS,
            vec![Box::new(i64::try_from(EVIDENCE_SCAN).unwrap())],
            "anchors_unproven",
        ),
        // The queued-only turn reads name the live states too, so they
        // seek `turns_live` (a plain `state='queued'` does not qualify).
        read(
            "resume receipt head",
            RESUME_HEAD,
            vec![Box::new(PARENT)],
            "turns_live",
        ),
        read(
            "snapshot",
            &snapshot_sql(),
            vec![Box::new(PARENT)],
            "turns_live",
        ),
        read(
            "queued page",
            QUEUED_PAGE,
            vec![Box::new(None::<&str>), Box::new(0), Box::new(256)],
            "turns_live",
        ),
        read(
            "queued page after a cursor",
            QUEUED_PAGE,
            vec![Box::new(PARENT), Box::new(0), Box::new(256)],
            "turns_live",
        ),
        read(
            "failure cancellation capture",
            QUEUED_NUMBERS,
            vec![Box::new(PARENT)],
            "turns_live",
        ),
        read(
            "status queue",
            STATUS_QUEUE_TURNS,
            vec![Box::new(PARENT), Box::new(STATUS_QUEUE)],
            "turns_live",
        ),
    ];
    reads.extend(status_reads());
    reads
}

fn params(read: &Read) -> Vec<&dyn ToSql> {
    read.params.iter().map(AsRef::as_ref).collect()
}

/// The plan's detail lines.
fn plan(conn: &Connection, read: &Read) -> Vec<String> {
    let mut statement = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {}", read.sql))
        .unwrap();
    statement
        .query_map(params(read).as_slice(), |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The rows a read returns and the VM steps it took.
fn run(conn: &Connection, read: &Read) -> (usize, i32) {
    let mut statement = conn.prepare(&read.sql).unwrap();
    let mut rows = statement.query(params(read).as_slice()).unwrap();
    let mut count = 0;
    while rows.next().unwrap().is_some() {
        count += 1;
    }
    drop(rows);
    (count, statement.get_status(StatementStatus::VmStep))
}

#[test]
fn o1_live_tree_reads_seek_an_index_and_never_scan() {
    let conn = store(10, 10);
    for read in reads() {
        let plan = plan(&conn, &read);
        assert!(
            plan.iter().any(|line| line.contains(read.index)),
            "{}: {plan:?}",
            read.name
        );
        // No table is scanned: a scan is only of a constant row or of the
        // read's own partial index, whose rows are the live ones (the
        // cleanup read walks `anchors_unproven` under its limit). A sort
        // only orders the at most 256 live sessions of a subtree.
        assert!(
            plan.iter().all(|line| !line.starts_with("SCAN")
                || line == "SCAN CONSTANT ROW"
                || line.ends_with(&format!("USING INDEX {}", read.index))),
            "{}: {plan:?}",
            read.name
        );
        assert!(
            plan.iter()
                .all(|line| !line.contains("TEMP B-TREE") || read.sql == SUBTREE_OPEN),
            "{}: {plan:?}",
            read.name
        );
    }
}

#[test]
fn o1_live_tree_reads_do_the_same_work_after_heavy_closed_history() {
    let light = store(10, 5_000);
    let heavy = store(5_000, 20_000);
    for read in reads() {
        let (rows, steps) = run(&light, &read);
        assert_eq!(run(&heavy, &read), (rows, steps), "{}", read.name);
    }
    // The reads see only the live rows.
    let rows = |read: &str| {
        let read = reads().into_iter().find(|r| r.name == read).unwrap();
        run(&heavy, &read).0
    };
    assert_eq!(rows("subtree of the root"), 2);
    assert_eq!(rows("subtree of a session"), 1);
    assert_eq!(rows("cancel targets"), 3);
    assert_eq!(rows("recovery page"), 1);
    assert_eq!(rows("queued page"), 2);
    assert_eq!(rows("failure cancellation capture"), 2);
    assert_eq!(rows("status queue"), 2);
}

/// Ownership §3.11: at most [`EVIDENCE_SCAN`] evidence rows are examined;
/// a read that reaches the cap is incomplete.
#[test]
fn o1_cleanup_evidence_examines_at_most_the_scan_bound() {
    let conn = store(10, 20_000);
    let read = reads()
        .into_iter()
        .find(|read| read.name == "cleanup evidence")
        .unwrap();
    assert_eq!(run(&conn, &read).0, EVIDENCE_SCAN);
    let root = Node::Root(RootId::try_from(ROOT).unwrap());
    let evidence = read_cleanup_evidence(&conn, &root, EvidenceScope::Descendants).unwrap();
    assert!(evidence.incomplete);
    // Exactly at the cap is incomplete too: rows past it were not read.
    let conn = store(0, u32::try_from(EVIDENCE_SCAN).unwrap() - 1);
    let evidence = read_cleanup_evidence(&conn, &root, EvidenceScope::Descendants).unwrap();
    assert!(!evidence.incomplete);
    let conn = store(0, u32::try_from(EVIDENCE_SCAN).unwrap());
    let evidence = read_cleanup_evidence(&conn, &root, EvidenceScope::Descendants).unwrap();
    assert!(evidence.incomplete);
}

/// Adds `count` unproven turn anchors that are not `PARENT`'s turn 1: half
/// of other sessions, half of other turns of `PARENT`.
fn unrelated_evidence(conn: &Connection, count: u32) {
    let tx = conn.unchecked_transaction().unwrap();
    let mut anchor = tx
        .prepare(
            "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,owner_turn,
                uid,boot_id,pid_namespace,phase,record_version)
             VALUES (?1,'g','m','/s',?2,?3,1000,'b','n','intent',1)",
        )
        .unwrap();
    for index in 0..count {
        let (session, turn) = if index % 2 == 0 {
            (format!("s_5{index:011}"), 1)
        } else {
            (PARENT.to_owned(), 100_000 + index)
        };
        anchor
            .execute(rusqlite::params![format!("0u{index:08}"), session, turn])
            .unwrap();
    }
    drop(anchor);
    tx.commit().unwrap();
}

/// Fix round 5 #6 (ownership §1, §3.9, §7.1): a cancel target's own cleanup
/// evidence is one seek by its turn, never a walk of other evidence. With
/// 10,000 unrelated unproven turn anchors, sorted before any other, the
/// read seeks `anchors_unproven_turn` and takes the VM steps it takes with
/// ten, and still finds the target's own unproven anchor or link.
#[test]
fn o4_target_evidence_seeks_its_turn_whatever_other_evidence_exists() {
    let few = store(10, 10);
    unrelated_evidence(&few, 10);
    let many = store(10, 10);
    unrelated_evidence(&many, 10_000);
    let read = reads()
        .into_iter()
        .find(|read| read.name == "target cleanup evidence")
        .unwrap();
    let plan = plan(&many, &read);
    assert!(
        plan.iter().any(|line| line
            == "SEARCH anchors USING INDEX anchors_unproven_turn (owner_session=? AND owner_turn=?)"),
        "{plan:?}"
    );
    // Seeks only: the one scan is the outer `SELECT`'s constant row.
    assert!(
        plan.iter()
            .all(|line| !line.starts_with("SCAN") || line == "SCAN CONSTANT ROW"),
        "{plan:?}"
    );
    assert_eq!(run(&few, &read), run(&many, &read));
    let unproven = |conn: &Connection| -> bool {
        conn.query_row(UNPROVEN_TURN, rusqlite::params![PARENT, 1], |row| {
            row.get(0)
        })
        .unwrap()
    };
    assert!(!unproven(&many));
    // Its own unproven anchor counts; so does a link to an unproven server.
    many.execute(
        "INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,owner_turn,
            uid,boot_id,pid_namespace,phase,record_version)
         VALUES ('zz','g','m','/s',?1,1,1000,'b','n','intent',1)",
        [PARENT],
    )
    .unwrap();
    assert!(unproven(&many));
    few.execute("INSERT INTO server_turns VALUES (?1,1,'z')", [PARENT])
        .unwrap();
    assert!(unproven(&few));
}
