CREATE TABLE roots (
    id TEXT PRIMARY KEY,
    handle_hash BLOB NOT NULL CHECK(length(handle_hash)=32),
    receipt TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('open','closing','closed')),
    max_children INTEGER NOT NULL CHECK(max_children BETWEEN 1 AND 32),
    max_depth INTEGER NOT NULL CHECK(max_depth BETWEEN 1 AND 4),
    deadline_ms INTEGER,
    ceiling TEXT,
    mail_head INTEGER NOT NULL DEFAULT 0,
    mail_acked INTEGER NOT NULL DEFAULT 0 CHECK(mail_acked BETWEEN 0 AND mail_head),
    close_result TEXT, label TEXT,
    created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
 CREATE TABLE root_keys (
    key TEXT PRIMARY KEY, root_id TEXT NOT NULL REFERENCES roots(id),
    identity_len INTEGER NOT NULL,
    identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32),
    receipt TEXT NOT NULL);
 ALTER TABLE sessions ADD COLUMN tree_root TEXT REFERENCES roots(id);
 ALTER TABLE sessions ADD COLUMN parent_session TEXT REFERENCES sessions(id);
 ALTER TABLE sessions ADD COLUMN depth INTEGER NOT NULL DEFAULT 0 CHECK(depth BETWEEN 0 AND 4);
 ALTER TABLE sessions ADD COLUMN mail_head INTEGER NOT NULL DEFAULT 0;
 ALTER TABLE sessions ADD COLUMN mail_acked INTEGER NOT NULL DEFAULT 0;
 CREATE INDEX sessions_tree ON sessions(tree_root, state) WHERE tree_root IS NOT NULL;
 CREATE INDEX sessions_children ON sessions(tree_root, parent_session, state)
    WHERE tree_root IS NOT NULL;
 CREATE INDEX turns_live ON turns(session_id, number) WHERE state IN ('queued','running');
 CREATE INDEX anchors_unproven_turn ON anchors(owner_session, owner_turn)
    WHERE absence_time IS NULL;
 CREATE TABLE mail (
    owner TEXT NOT NULL,
    seq INTEGER NOT NULL CHECK(seq >= 1),
    child TEXT NOT NULL, turn INTEGER NOT NULL,
    revision INTEGER NOT NULL CHECK(revision >= 0),
    notice TEXT NOT NULL, at_ms INTEGER NOT NULL,
    PRIMARY KEY(owner, seq), UNIQUE(child, turn, revision),
    FOREIGN KEY(child, turn) REFERENCES turns(session_id, number)) WITHOUT ROWID;
 CREATE TABLE tree_ops (
    id INTEGER PRIMARY KEY,
    root TEXT NOT NULL REFERENCES roots(id),
    node_session TEXT REFERENCES sessions(id),
    kind TEXT NOT NULL CHECK(kind IN ('cancel','close')),
    op_key TEXT, identity_len INTEGER, identity_sha256 BLOB,
    mode TEXT CHECK(mode IN ('graceful','force')),
    deadline_ms INTEGER NOT NULL,
    targets TEXT NOT NULL,
    created_ms INTEGER NOT NULL, done_ms INTEGER, result TEXT, error TEXT,
    CHECK((op_key IS NULL) = (identity_sha256 IS NULL)));
 CREATE UNIQUE INDEX tree_ops_key ON tree_ops(root, op_key) WHERE op_key IS NOT NULL;
 CREATE UNIQUE INDEX tree_ops_open ON tree_ops(root) WHERE done_ms IS NULL;
 PRAGMA user_version=11;
