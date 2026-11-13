//! Ownership §7.2 (D1): the v10 → v11 migration is one transaction, so a
//! failure or an abrupt crash inside it (`store.migrate.v11`, after the
//! delta and before `COMMIT`) leaves the v10 Store intact, and the next
//! open migrates it. Each test is its own process under nextest, so the
//! process-wide failpoint controller is private to it.
#![cfg(feature = "test-failpoints")]
#![expect(
    clippy::unwrap_used,
    reason = "test fixtures and assertions fail loudly"
)]

use std::{
    env, fs,
    os::unix::process::ExitStatusExt,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use serde_json::json;
use via_store::{Store, failpoint};

#[path = "support/v10.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod v10;

const TOKEN: &str = "s1-store-v11-seams-token-0123";
const POINT: &str = "store.migrate.v11";
const CHILD: &str = "VIA_STORE_V11_SEAMS_CHILD";

/// One session row and its queued turn, as a v10 build wrote them.
const ROWS: &str = "
 UPDATE session_ord SET next=1;
 INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,created_ms,updated_ms,
     harness,ord)
   VALUES ('s_7f3k9q2mzr4c',zeroblob(32),'{}','{\"harness\":\"fake\"}','active',2,
     1767225600000,1767225600000,'fake',1);
 INSERT INTO turns(session_id,number,prompt,effective,state,queued_at,queued_seq)
   VALUES ('s_7f3k9q2mzr4c',1,'p','{}','queued','2026-01-01T00:00:00.000Z',1);
 INSERT INTO events(session_id,seq,turn,type,event)
   VALUES ('s_7f3k9q2mzr4c',1,1,'turn.queued','{}');";

/// A populated v10 Store in `state`, closed cleanly.
fn populated_v10(state: &Path) {
    let conn = v10::create(state);
    conn.execute_batch(&format!("BEGIN IMMEDIATE; {ROWS} COMMIT;"))
        .unwrap();
}

/// The Store at `state` is still the v10 one: version 10, the v10 schema
/// and its row.
fn assert_intact_v10(state: &Path) {
    let conn = rusqlite::Connection::open_with_flags(
        v10::store(state),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    assert_eq!(v10::user_version(&conn), 10);
    let fresh = v10::private_dir();
    let expected = v10::schema(&v10::create(fresh.path()));
    assert_eq!(v10::schema(&conn), expected);
    let sessions: i64 = conn
        .query_row("SELECT count(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    assert_eq!(sessions, 1);
}

/// Opens the Store with no failpoint armed: it migrates and keeps the row.
fn reopen_migrates(state: &Path) {
    let store = Store::open(state).unwrap();
    assert_eq!(store.open_sessions(), 1);
    drop(store);
    let conn = rusqlite::Connection::open(v10::store(state)).unwrap();
    assert_eq!(v10::user_version(&conn), 11);
    let turn: String = conn
        .query_row("SELECT state FROM turns", [], |row| row.get(0))
        .unwrap();
    assert_eq!(turn, "queued");
}

fn arm(points: &Path, action: &str) {
    fs::write(
        points.join(format!("{POINT}.json")),
        json!({"token":TOKEN,"occurrence":1,"action":action}).to_string(),
    )
    .unwrap();
}

/// A known failure inside the migration rolls it back: the open fails, the
/// Store stays v10, and the next open migrates it.
#[test]
fn s1_store_v11_a_failed_migration_leaves_the_v10_store() {
    let points = v10::private_dir();
    failpoint::activate(points.path(), TOKEN).unwrap();
    let state = v10::private_dir();
    populated_v10(state.path());
    arm(points.path(), "fail_io");
    let Err(error) = Store::open(state.path()) else {
        panic!("the migration committed through its failpoint");
    };
    assert!(error.to_string().contains("v10 → v11 migration"), "{error}");
    assert!(points.path().join(format!("{POINT}.1.ack")).exists());
    assert_intact_v10(state.path());
    fs::remove_file(points.path().join(format!("{POINT}.json"))).unwrap();
    reopen_migrates(state.path());
}

/// An abrupt crash inside the migration (the process aborts after the delta,
/// before `COMMIT`) leaves a v10 Store that opens again, then migrated.
#[test]
fn s1_store_v11_a_crash_inside_the_migration_leaves_a_v10_store_that_opens_again() {
    if let Some(root) = env::var_os(CHILD) {
        let root = Path::new(&root);
        failpoint::activate(&root.join("points"), TOKEN).unwrap();
        let _ = Store::open(&root.join("state"));
        panic!("the migration did not reach its crash point");
    }
    let root = v10::private_dir();
    for part in ["points", "state"] {
        fs::create_dir(root.path().join(part)).unwrap();
        fs::set_permissions(
            root.path().join(part),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
    }
    let (points, state) = (root.path().join("points"), root.path().join("state"));
    populated_v10(&state);
    arm(&points, "crash");
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "--exact",
            "s1_store_v11_a_crash_inside_the_migration_leaves_a_v10_store_that_opens_again",
            "--nocapture",
        ])
        .env(CHILD, root.path())
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < limit, "the child did not end within 60 s");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(status.signal(), Some(6), "the child aborts: {status}");
    assert!(points.join(format!("{POINT}.1.ack")).exists());
    assert_intact_v10(&state);
    reopen_migrates(&state);
}
