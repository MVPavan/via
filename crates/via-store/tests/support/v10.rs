//! A Store as a v10 build left it (ownership §7.2, D1): built from the
//! frozen v10 DDL the build itself runs first for a new Store
//! (`src/runtime/schema_v10.sql`), with the connection settings a v10
//! build's `configure` applied. `s1_store_v10_fixture_is_the_frozen_v10_schema`
//! checks it against the v10 golden schema.

use std::{
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use tempfile::TempDir;

/// The frozen v10 DDL, byte for byte the file the v10 build ran.
pub(crate) const SCHEMA_V10: &str = include_str!("../../src/runtime/schema_v10.sql");

/// A private State directory, as `Store::open` requires.
pub(crate) fn private_dir() -> TempDir {
    let root = TempDir::new().unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
    root
}

/// Creates `<state>/store.sqlite3` at v10, as a v10 build's first open
/// did: a new 0600 file, WAL, `synchronous=FULL`, foreign keys on, and the
/// DDL in one immediate transaction. Returns the open connection.
pub(crate) fn create(state: &Path) -> rusqlite::Connection {
    let db = store(state);
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&db)
        .unwrap();
    let mut conn = rusqlite::Connection::open(&db).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    conn.execute_batch("PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;")
        .unwrap();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    tx.execute_batch(SCHEMA_V10).unwrap();
    tx.commit().unwrap();
    conn
}

/// A v10 table's columns, in order, as the v10 DDL declares them.
pub(crate) fn create_columns(table: &str) -> Vec<String> {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(SCHEMA_V10).unwrap();
    let mut query = conn
        .prepare(&format!("SELECT name FROM pragma_table_info('{table}')"))
        .unwrap();
    query
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(crate) fn store(state: &Path) -> PathBuf {
    state.join("store.sqlite3")
}

/// Every `sqlite_master` entry as `type name tbl_name sql`, the SQL's
/// whitespace collapsed, in `type, name` order.
pub(crate) fn schema(conn: &rusqlite::Connection) -> Vec<(String, String, String, String)> {
    let mut query = conn
        .prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap();
    query
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                collapse(&row.get::<_, Option<String>>(3)?.unwrap_or_default()),
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

pub(crate) fn collapse(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn user_version(conn: &rusqlite::Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}
