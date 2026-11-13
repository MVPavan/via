//! Ownership §7 (bead via-dz3.1, roadmap O1): schema v11, frozen by a golden
//! DDL, and the one-way v10 → v11 migration (§7.2, decision D1). The v10
//! Stores here are built from the frozen v10 DDL (`support/v10.rs`).
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test fixtures and assertions fail loudly"
)]

use std::{
    env, fs,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use via_store::{ListQuery, SessionId, SessionTree, Store};

#[path = "support/v10.rs"]
mod v10;

/// The child re-run of a test that populates a v10 Store and crashes.
const CHILD: &str = "VIA_STORE_V11_CHILD";

/// Every `sqlite_master` entry of v11 as `type name tbl_name sql`, with the
/// SQL's whitespace collapsed: v10's, with the tables, columns and indexes
/// of ownership §7.1. Changing it is a schema change.
const GOLDEN: &[(&str, &str, &str, &str)] = &[
    (
        "index",
        "anchors_one_server",
        "anchors",
        "CREATE UNIQUE INDEX anchors_one_server ON anchors(owner_server) WHERE owner_server IS NOT NULL",
    ),
    (
        "index",
        "anchors_unproven",
        "anchors",
        "CREATE INDEX anchors_unproven ON anchors(anchor_id) WHERE absence_time IS NULL",
    ),
    (
        "index",
        "anchors_unproven_turn",
        "anchors",
        "CREATE INDEX anchors_unproven_turn ON anchors(owner_session, owner_turn) WHERE absence_time IS NULL",
    ),
    (
        "index",
        "events_turn",
        "events",
        "CREATE INDEX events_turn ON events(session_id,turn,seq)",
    ),
    (
        "index",
        "operations_open_steers",
        "operations",
        "CREATE INDEX operations_open_steers ON operations(session_id,op_key) WHERE verb='steer' AND result IS NULL",
    ),
    (
        "index",
        "server_turns_anchor",
        "server_turns",
        "CREATE INDEX server_turns_anchor ON server_turns(anchor_id)",
    ),
    (
        "index",
        "sessions_children",
        "sessions",
        "CREATE INDEX sessions_children ON sessions(tree_root, parent_session, state) \
         WHERE tree_root IS NOT NULL",
    ),
    (
        "index",
        "sessions_tree",
        "sessions",
        "CREATE INDEX sessions_tree ON sessions(tree_root, state) WHERE tree_root IS NOT NULL",
    ),
    ("index", "sqlite_autoindex_anchors_1", "anchors", ""),
    ("index", "sqlite_autoindex_events_1", "events", ""),
    ("index", "sqlite_autoindex_mail_2", "mail", ""),
    ("index", "sqlite_autoindex_operations_1", "operations", ""),
    ("index", "sqlite_autoindex_root_keys_1", "root_keys", ""),
    ("index", "sqlite_autoindex_roots_1", "roots", ""),
    ("index", "sqlite_autoindex_sessions_1", "sessions", ""),
    ("index", "sqlite_autoindex_sessions_2", "sessions", ""),
    ("index", "sqlite_autoindex_spawn_keys_1", "spawn_keys", ""),
    ("index", "sqlite_autoindex_turns_1", "turns", ""),
    (
        "index",
        "tree_ops_key",
        "tree_ops",
        "CREATE UNIQUE INDEX tree_ops_key ON tree_ops(root, op_key) WHERE op_key IS NOT NULL",
    ),
    (
        "index",
        "tree_ops_open",
        "tree_ops",
        "CREATE UNIQUE INDEX tree_ops_open ON tree_ops(root) WHERE done_ms IS NULL",
    ),
    (
        "index",
        "turns_live",
        "turns",
        "CREATE INDEX turns_live ON turns(session_id, number) WHERE state IN ('queued','running')",
    ),
    (
        "index",
        "turns_one_running",
        "turns",
        "CREATE UNIQUE INDEX turns_one_running ON turns(session_id) WHERE state='running'",
    ),
    (
        "table",
        "anchors",
        "anchors",
        "CREATE TABLE anchors ( anchor_id TEXT PRIMARY KEY, generation TEXT NOT NULL, \
         marker TEXT NOT NULL, socket_path TEXT NOT NULL, owner_session TEXT, \
         owner_turn INTEGER, owner_server TEXT, uid INTEGER NOT NULL, boot_id TEXT NOT NULL, \
         pid_namespace TEXT NOT NULL, phase TEXT NOT NULL, record_version INTEGER NOT NULL, \
         pid INTEGER, pgid INTEGER, start_ticks INTEGER, vendor_pid INTEGER, absence_time TEXT, \
         CHECK((owner_session IS NULL) = (owner_turn IS NULL)), \
         CHECK((owner_server IS NULL) <> (owner_session IS NULL)), \
         FOREIGN KEY(owner_session,owner_turn) REFERENCES turns(session_id,number))",
    ),
    (
        "table",
        "events",
        "events",
        "CREATE TABLE events ( session_id TEXT NOT NULL REFERENCES sessions(id), \
         seq INTEGER NOT NULL, turn INTEGER, type TEXT NOT NULL, event TEXT NOT NULL, \
         PRIMARY KEY(session_id,seq), FOREIGN KEY(session_id,turn) REFERENCES \
         turns(session_id,number) DEFERRABLE INITIALLY DEFERRED)",
    ),
    (
        "table",
        "mail",
        "mail",
        "CREATE TABLE mail ( owner TEXT NOT NULL, seq INTEGER NOT NULL CHECK(seq >= 1), \
         child TEXT NOT NULL, turn INTEGER NOT NULL, \
         revision INTEGER NOT NULL CHECK(revision >= 0), notice TEXT NOT NULL, \
         at_ms INTEGER NOT NULL, PRIMARY KEY(owner, seq), UNIQUE(child, turn, revision), \
         FOREIGN KEY(child, turn) REFERENCES turns(session_id, number)) WITHOUT ROWID",
    ),
    (
        "table",
        "operations",
        "operations",
        "CREATE TABLE operations ( session_id TEXT NOT NULL REFERENCES sessions(id), \
         op_key TEXT NOT NULL, verb TEXT NOT NULL CHECK(verb IN ('resume','close','steer')), \
         identity_len INTEGER NOT NULL, identity_sha256 BLOB NOT NULL \
         CHECK(length(identity_sha256)=32), turn INTEGER, result TEXT, \
         PRIMARY KEY(session_id,op_key), \
         CHECK(verb IN ('close','steer') OR (turn IS NOT NULL AND result IS NOT NULL)), \
         FOREIGN KEY(session_id,turn) REFERENCES turns(session_id,number))",
    ),
    (
        "table",
        "root_keys",
        "root_keys",
        "CREATE TABLE root_keys ( key TEXT PRIMARY KEY, root_id TEXT NOT NULL REFERENCES roots(id), \
         identity_len INTEGER NOT NULL, \
         identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32), receipt TEXT NOT NULL)",
    ),
    (
        "table",
        "roots",
        "roots",
        "CREATE TABLE roots ( id TEXT PRIMARY KEY, \
         handle_hash BLOB NOT NULL CHECK(length(handle_hash)=32), receipt TEXT NOT NULL, \
         state TEXT NOT NULL CHECK(state IN ('open','closing','closed')), \
         max_children INTEGER NOT NULL CHECK(max_children BETWEEN 1 AND 32), \
         max_depth INTEGER NOT NULL CHECK(max_depth BETWEEN 1 AND 4), deadline_ms INTEGER, \
         ceiling TEXT, mail_head INTEGER NOT NULL DEFAULT 0, \
         mail_acked INTEGER NOT NULL DEFAULT 0 CHECK(mail_acked BETWEEN 0 AND mail_head), \
         close_result TEXT, label TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL)",
    ),
    (
        "table",
        "server_turns",
        "server_turns",
        "CREATE TABLE server_turns ( session_id TEXT NOT NULL, turn INTEGER NOT NULL, \
         anchor_id TEXT NOT NULL REFERENCES anchors(anchor_id), \
         PRIMARY KEY(session_id, turn), \
         FOREIGN KEY(session_id, turn) REFERENCES turns(session_id, number) ) WITHOUT ROWID",
    ),
    (
        "table",
        "session_ord",
        "session_ord",
        "CREATE TABLE session_ord (only INTEGER PRIMARY KEY CHECK(only = 1), next INTEGER NOT NULL)",
    ),
    (
        "table",
        "sessions",
        "sessions",
        "CREATE TABLE sessions ( id TEXT PRIMARY KEY, \
         handle_hash BLOB NOT NULL CHECK(length(handle_hash)=32), receipt TEXT NOT NULL, \
         params TEXT NOT NULL, state TEXT NOT NULL, next_seq INTEGER NOT NULL CHECK(next_seq>=2), \
         admission TEXT NOT NULL DEFAULT 'open' CHECK(admission IN ('open','closing')), \
         close_result TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL, \
         harness TEXT NOT NULL, label TEXT, ord INTEGER NOT NULL UNIQUE, \
         vendor_session_id TEXT, transcript_hint TEXT, adapter_version TEXT, \
         tree_root TEXT REFERENCES roots(id), parent_session TEXT REFERENCES sessions(id), \
         depth INTEGER NOT NULL DEFAULT 0 CHECK(depth BETWEEN 0 AND 4), \
         mail_head INTEGER NOT NULL DEFAULT 0, mail_acked INTEGER NOT NULL DEFAULT 0)",
    ),
    (
        "table",
        "spawn_keys",
        "spawn_keys",
        "CREATE TABLE spawn_keys ( key TEXT PRIMARY KEY, \
         session_id TEXT NOT NULL REFERENCES sessions(id), identity_len INTEGER NOT NULL, \
         identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32), receipt TEXT NOT NULL)",
    ),
    (
        "table",
        "steps",
        "steps",
        "CREATE TABLE steps ( session_id TEXT NOT NULL, turn INTEGER NOT NULL, \
         step INTEGER NOT NULL CHECK(step >= 1), started_ms INTEGER NOT NULL, \
         ended_ms INTEGER NOT NULL, tokens INTEGER CHECK(tokens IS NULL OR tokens >= 0), \
         PRIMARY KEY(session_id, turn, step), \
         FOREIGN KEY(session_id, turn) REFERENCES turns(session_id, number) ) WITHOUT ROWID",
    ),
    (
        "table",
        "tree_ops",
        "tree_ops",
        "CREATE TABLE tree_ops ( id INTEGER PRIMARY KEY, root TEXT NOT NULL REFERENCES roots(id), \
         node_session TEXT REFERENCES sessions(id), \
         kind TEXT NOT NULL CHECK(kind IN ('cancel','close')), \
         op_key TEXT, identity_len INTEGER, identity_sha256 BLOB, \
         mode TEXT CHECK(mode IN ('graceful','force')), deadline_ms INTEGER NOT NULL, \
         targets TEXT NOT NULL, created_ms INTEGER NOT NULL, done_ms INTEGER, result TEXT, \
         error TEXT, CHECK((op_key IS NULL) = (identity_sha256 IS NULL)))",
    ),
    (
        "table",
        "turns",
        "turns",
        "CREATE TABLE turns ( session_id TEXT NOT NULL REFERENCES sessions(id), \
         number INTEGER NOT NULL, prompt TEXT, prompt_blob TEXT, effective TEXT NOT NULL, \
         state TEXT NOT NULL, queued_at TEXT, queued_seq INTEGER NOT NULL, submitted_at TEXT, \
         accepted_at TEXT, correlation TEXT, envelope TEXT, \
         cancel_cause TEXT CHECK(cancel_cause IN ('cancel','close')), ended_seq INTEGER, \
         evidence_dir TEXT, vendor_version TEXT, \
         version_status TEXT CHECK(version_status IN ('tested','untested')), \
         CHECK((state IN ('completed','failed','cancelled','unknown')) = (ended_seq IS NOT NULL)), \
         CHECK((prompt IS NULL) <> (prompt_blob IS NULL)), PRIMARY KEY(session_id,number))",
    ),
];

/// The v10 tables, each with an order over its key: what the migration
/// must keep row for row.
const V10_TABLES: &[(&str, &str)] = &[
    ("sessions", "id"),
    ("session_ord", "only"),
    ("turns", "session_id,number"),
    ("spawn_keys", "key"),
    ("operations", "session_id,op_key"),
    ("events", "session_id,seq"),
    ("steps", "session_id,turn,step"),
    ("anchors", "anchor_id"),
    ("server_turns", "session_id,turn"),
];

/// A v10 Store's rows, written as v10 batches write them: two sessions (one
/// closed after a close), terminal, running and queued turns, a spawn key,
/// resume, close and steer operation rows, events, step rows, a turn
/// anchor, a server anchor and a turn → server link.
const V10_ROWS: &str = "
 UPDATE session_ord SET next=2;
 INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,admission,close_result,
     created_ms,updated_ms,harness,label,ord,vendor_session_id,transcript_hint,adapter_version)
   VALUES ('s_7f3k9q2mzr4c',zeroblob(32),'{\"state\":\"queued\"}','{\"harness\":\"fake\"}',
     'active',6,'open',NULL,1767225600000,1767225601000,'fake','alpha',1,'vs-1','t.jsonl','1.0'),
          ('s_7f3k9q2mzr4d',zeroblob(32),'{\"state\":\"queued\"}','{\"harness\":\"fake\"}',
     'closed',4,'closing','{\"state\":\"closed\"}',1767225600000,1767225602000,'fake',NULL,2,
     NULL,NULL,NULL);
 INSERT INTO turns(session_id,number,prompt,prompt_blob,effective,state,queued_at,queued_seq,
     submitted_at,accepted_at,correlation,envelope,cancel_cause,ended_seq,evidence_dir,
     vendor_version,version_status)
   VALUES ('s_7f3k9q2mzr4c',1,'p',NULL,'{}','completed','2026-01-01T00:00:00.000Z',1,
     '2026-01-01T00:00:00.000Z','2026-01-01T00:00:01.000Z','t:1','{\"state\":\"completed\"}',
     NULL,3,'evidence/s_7f3k9q2mzr4c/1','1.0','tested'),
          ('s_7f3k9q2mzr4c',2,'p',NULL,'{}','running','2026-01-01T00:00:00.000Z',4,
     '2026-01-01T00:00:00.000Z',NULL,NULL,NULL,NULL,NULL,'evidence/s_7f3k9q2mzr4c/2',NULL,NULL),
          ('s_7f3k9q2mzr4c',3,'p',NULL,'{}','queued','2026-01-01T00:00:00.000Z',5,
     NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL),
          ('s_7f3k9q2mzr4d',1,'p',NULL,'{}','cancelled','2026-01-01T00:00:00.000Z',1,
     NULL,NULL,NULL,'{\"state\":\"cancelled\"}','close',2,NULL,NULL,NULL);
 INSERT INTO spawn_keys VALUES ('k1','s_7f3k9q2mzr4c',12,zeroblob(32),'{\"state\":\"queued\"}');
 INSERT INTO operations VALUES ('s_7f3k9q2mzr4c','r1','resume',3,zeroblob(32),2,'{}'),
     ('s_7f3k9q2mzr4c','st1','steer',4,zeroblob(32),NULL,NULL),
     ('s_7f3k9q2mzr4d','c1','close',5,zeroblob(32),NULL,'{\"state\":\"closed\"}');
 INSERT INTO events(session_id,seq,turn,type,event) VALUES
     ('s_7f3k9q2mzr4c',1,1,'turn.queued','{}'),('s_7f3k9q2mzr4c',2,1,'turn.submitted','{}'),
     ('s_7f3k9q2mzr4c',3,1,'turn.ended','{}'),('s_7f3k9q2mzr4c',4,2,'turn.queued','{}'),
     ('s_7f3k9q2mzr4c',5,3,'turn.queued','{}'),('s_7f3k9q2mzr4d',1,1,'turn.queued','{}'),
     ('s_7f3k9q2mzr4d',2,1,'turn.ended','{}'),('s_7f3k9q2mzr4d',3,NULL,'session.closed','{}');
 INSERT INTO steps VALUES ('s_7f3k9q2mzr4c',1,1,1767225600000,1767225600500,42);
 INSERT INTO anchors(anchor_id,generation,marker,socket_path,owner_session,owner_turn,
     owner_server,uid,boot_id,pid_namespace,phase,record_version,pid,pgid,start_ticks,
     vendor_pid,absence_time)
   VALUES ('a1','g1','m1','/run/a1','s_7f3k9q2mzr4c',1,NULL,1000,'b','n','arm_intent',3,
     10,10,99,11,'2026-01-01T00:00:02.000Z'),
          ('a2','g2','m2','/run/a2',NULL,NULL,'v_7f3k9q2mzr4c',1000,'b','n','identified',2,
     20,20,98,NULL,NULL);
 INSERT INTO server_turns VALUES ('s_7f3k9q2mzr4c',2,'a2');";

/// A session's tree root, parent, depth and mailbox cursor columns.
type Edge = (Option<String>, Option<String>, i64, i64, i64);

/// Every row of every v10 table, each row's v10 columns as one JSON text.
fn v10_rows(conn: &rusqlite::Connection) -> Vec<(String, Vec<String>)> {
    V10_TABLES
        .iter()
        .map(|(table, order)| {
            let columns: Vec<String> = v10::create_columns(table);
            let select = columns
                .iter()
                .map(|column| format!("'{column}',quote({column})"))
                .collect::<Vec<_>>()
                .join(",");
            let mut query = conn
                .prepare(&format!(
                    "SELECT json_object({select}) FROM {table} ORDER BY {order}"
                ))
                .unwrap();
            let rows = query
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            ((*table).to_owned(), rows)
        })
        .collect()
}

fn read_only(state: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open_with_flags(
        v10::store(state),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap()
}

fn wal(state: &Path) -> PathBuf {
    state.join("store.sqlite3-wal")
}

/// Re-runs test `name` in a child process with [`CHILD`] set to `root`,
/// and waits for it; returns its exit status.
fn run_child(name: &str, root: &Path) -> std::process::ExitStatus {
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(CHILD, root)
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{name} child did not finish within 60 s");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The child half: a v10 Store populated through a WAL that is never
/// checkpointed, left by an abrupt end as a crashed v10 daemon leaves it.
fn populate_and_crash(state: &Path) -> ! {
    let conn = v10::create(state);
    conn.execute_batch("PRAGMA wal_autocheckpoint=0;").unwrap();
    conn.execute_batch(&format!("BEGIN IMMEDIATE; {V10_ROWS} COMMIT;"))
        .unwrap();
    std::process::abort();
}

/// Ownership §7.1: a new Store is v11 exactly as frozen here, with the
/// `session_ord` counter at `(1, 0)` and the evidence root beside it.
#[test]
fn s1_store_v11_schema_is_frozen() {
    let root = v10::private_dir();
    drop(Store::open(root.path()).unwrap());
    let conn = rusqlite::Connection::open(v10::store(root.path())).unwrap();
    assert_eq!(v10::user_version(&conn), 11);
    let actual = v10::schema(&conn);
    let golden: Vec<(String, String, String, String)> = GOLDEN
        .iter()
        .map(|(kind, name, table, sql)| {
            (
                (*kind).to_owned(),
                (*name).to_owned(),
                (*table).to_owned(),
                v10::collapse(sql),
            )
        })
        .collect();
    for (actual, golden) in actual.iter().zip(&golden) {
        assert_eq!(actual, golden);
    }
    assert_eq!(actual.len(), golden.len(), "{actual:#?}");
    let counter: (i64, i64) = conn
        .query_row("SELECT only,next FROM session_ord", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(counter, (1, 0));
    let evidence = fs::symlink_metadata(root.path().join("evidence")).unwrap();
    assert!(evidence.is_dir());
}

/// Ownership §7.2 (D1): a migrated v10 Store's schema is a new v11 Store's,
/// statement for statement, uncollapsed.
#[test]
fn s1_store_v11_migrated_schema_equals_a_new_one() {
    let fresh = v10::private_dir();
    drop(Store::open(fresh.path()).unwrap());
    let migrated = v10::private_dir();
    drop(v10::create(migrated.path()));
    drop(Store::open(migrated.path()).unwrap());
    let raw = |state: &Path| -> Vec<(String, String, Option<String>)> {
        let conn = read_only(state);
        let mut query = conn
            .prepare("SELECT type,name,sql FROM sqlite_master ORDER BY type,name")
            .unwrap();
        query
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    assert_eq!(raw(migrated.path()), raw(fresh.path()));
    assert_eq!(v10::user_version(&read_only(migrated.path())), 11);
}

/// Ownership §7.2 (D1): a populated v10 Store whose committed rows are still
/// only in its WAL, as a crashed v10 daemon left it, migrates in place and
/// keeps every row of every v10 table; every session starts outside any
/// tree with an empty mailbox, and the Store's own reads see them.
#[test]
fn s1_store_v11_migration_of_a_live_wal_keeps_every_row() {
    if let Some(state) = env::var_os(CHILD) {
        populate_and_crash(Path::new(&state));
    }
    let root = v10::private_dir();
    let status = run_child(
        "s1_store_v11_migration_of_a_live_wal_keeps_every_row",
        root.path(),
    );
    assert_eq!(status.signal(), Some(6), "the child aborts: {status}");
    // The rows are committed in the WAL only, never checkpointed.
    assert!(fs::metadata(wal(root.path())).unwrap().len() > 0);
    let before = {
        let conn = read_only(root.path());
        assert_eq!(v10::user_version(&conn), 10);
        v10_rows(&conn)
    };
    assert_eq!(before[0].1.len(), 2, "two sessions: {before:?}");
    assert!(wal(root.path()).exists());

    let store = Store::open(root.path()).unwrap();
    // `open_sessions` counts sessions not closed: the migration kept them.
    assert_eq!(store.open_sessions(), 1);
    let client = store.client();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        for id in ["s_7f3k9q2mzr4c", "s_7f3k9q2mzr4d"] {
            let session = SessionId::try_from(id).unwrap();
            assert_eq!(
                client.session_tree(&session).await.unwrap(),
                Some(SessionTree::Outside)
            );
        }
        let page = client
            .list_page(ListQuery {
                before: None,
                state: None,
                harness: None,
                label: None,
                since_ms: None,
                limit: 10,
                parent: None,
                root: None,
            })
            .await
            .unwrap();
        assert_eq!(page.sessions.len(), 2);
    });
    drop(client);
    drop(store);

    let conn = read_only(root.path());
    assert_eq!(v10::user_version(&conn), 11);
    assert_eq!(v10_rows(&conn), before);
    let edges: Vec<Edge> = conn
        .prepare("SELECT tree_root,parent_session,depth,mail_head,mail_acked FROM sessions")
        .unwrap()
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(edges, vec![(None, None, 0, 0, 0); 2]);
    for table in ["roots", "root_keys", "mail", "tree_ops"] {
        let rows: i64 = conn
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table}");
    }
}

/// Ownership §7.2 (D1): older than v10 keeps today's refusal, named, with
/// the recreate instruction and the bytes untouched; the migration is not
/// attempted.
#[test]
fn s1_store_v11_a_v9_store_is_refused_untouched() {
    let root = v10::private_dir();
    {
        let conn = v10::create(root.path());
        conn.pragma_update(None, "user_version", 9).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }
    let db = v10::store(root.path());
    let before = fs::read(&db).unwrap();
    let Err(error) = Store::open(root.path()) else {
        panic!("a v9 Store opened");
    };
    let message = error.to_string();
    assert!(
        message.contains("schema v9") && message.contains("recreate"),
        "{message}"
    );
    assert_eq!(fs::read(&db).unwrap(), before);
    assert!(!wal(root.path()).exists());
}

/// Runtime §6: a Store newer than v11 is refused as newer, its bytes
/// untouched, as a v10 build refuses a migrated v11 Store (D1).
#[test]
fn s1_store_v11_a_newer_store_is_refused_untouched() {
    let root = v10::private_dir();
    drop(Store::open(root.path()).unwrap());
    let db = v10::store(root.path());
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.pragma_update(None, "user_version", 12).unwrap();
        conn.pragma_update(None, "journal_mode", "DELETE").unwrap();
    }
    let before = fs::read(&db).unwrap();
    let Err(error) = Store::open(root.path()) else {
        panic!("a v12 Store opened");
    };
    assert!(error.to_string().contains("newer Store schema"), "{error}");
    assert_eq!(fs::read(&db).unwrap(), before);
    assert!(!wal(root.path()).exists());
}

/// Ownership O3 (§3.4, C1 §3.6) across the v10 → v11 upgrade: a session
/// closed before O3 has a cached close result of five members and no
/// `mailbox` or `open_children`. Reading it for a close (an unkeyed close of
/// a closed session) adds both, read now; a keyed close's replay still
/// returns its stored result unchanged.
#[test]
fn s1_store_v11_a_pre_o3_close_result_gains_the_ownership_members() {
    let old = r#"{"session_id":"s_7f3k9q2mzr4d","state":"closed","cancelled_turns":["s_7f3k9q2mzr4d/1"],"cleanup":"quiescent","leftovers":null}"#;
    let root = v10::private_dir();
    {
        let conn = v10::create(root.path());
        conn.execute_batch(&format!(
            "BEGIN IMMEDIATE;
             UPDATE session_ord SET next=1;
             INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,admission,
                 close_result,created_ms,updated_ms,harness,label,ord,vendor_session_id,
                 transcript_hint,adapter_version)
               VALUES ('s_7f3k9q2mzr4d',zeroblob(32),'{{\"state\":\"queued\"}}',
                 '{{\"harness\":\"fake\"}}','closed',4,'closing','{old}',1767225600000,
                 1767225602000,'fake',NULL,1,NULL,NULL,NULL);
             INSERT INTO turns(session_id,number,prompt,prompt_blob,effective,state,queued_at,
                 queued_seq,submitted_at,accepted_at,correlation,envelope,cancel_cause,
                 ended_seq,evidence_dir,vendor_version,version_status)
               VALUES ('s_7f3k9q2mzr4d',1,'p',NULL,'{{}}','cancelled',
                 '2026-01-01T00:00:00.000Z',1,NULL,NULL,NULL,'{{\"state\":\"cancelled\"}}',
                 'close',2,NULL,NULL,NULL);
             INSERT INTO operations VALUES ('s_7f3k9q2mzr4d','c1','close',5,zeroblob(32),NULL,
                 '{old}');
             COMMIT;"
        ))
        .unwrap();
    }
    let store = Store::open(root.path()).unwrap();
    let client = store.client();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let session = SessionId::try_from("s_7f3k9q2mzr4d").unwrap();
    let (unkeyed, keyed) = runtime.block_on(async {
        (
            client
                .session_close_result(&session)
                .await
                .unwrap()
                .unwrap(),
            client
                .keyed_operation(&session, "c1")
                .await
                .unwrap()
                .unwrap(),
        )
    });
    let mut expected: serde_json::Value = serde_json::from_str(old).unwrap();
    expected["mailbox"] = serde_json::json!({"head":0,"acked_through":0,"pending":0});
    expected["open_children"] = serde_json::json!(0);
    assert_eq!(unkeyed, expected);
    assert_eq!(
        keyed.result.unwrap(),
        serde_json::from_str::<serde_json::Value>(old).unwrap(),
        "a keyed replay returns the stored result"
    );
    drop(client);
    drop(store);
    // The read wrote nothing: the cached result is still the old one.
    let conn = read_only(root.path());
    let cached: String = conn
        .query_row(
            "SELECT close_result FROM sessions WHERE id='s_7f3k9q2mzr4d'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(cached, old);
}
