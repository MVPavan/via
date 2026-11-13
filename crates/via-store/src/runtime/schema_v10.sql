CREATE TABLE sessions (
    id TEXT PRIMARY KEY, handle_hash BLOB NOT NULL CHECK(length(handle_hash)=32),
    receipt TEXT NOT NULL, params TEXT NOT NULL, state TEXT NOT NULL,
    next_seq INTEGER NOT NULL CHECK(next_seq>=2),
    admission TEXT NOT NULL DEFAULT 'open' CHECK(admission IN ('open','closing')),
    close_result TEXT, created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL,
    harness TEXT NOT NULL, label TEXT, ord INTEGER NOT NULL UNIQUE,
    vendor_session_id TEXT, transcript_hint TEXT, adapter_version TEXT);
 CREATE TABLE session_ord (only INTEGER PRIMARY KEY CHECK(only = 1), next INTEGER NOT NULL);
 INSERT INTO session_ord(only,next) VALUES (1,0);
 CREATE TABLE turns (
    session_id TEXT NOT NULL REFERENCES sessions(id), number INTEGER NOT NULL,
    prompt TEXT, prompt_blob TEXT, effective TEXT NOT NULL, state TEXT NOT NULL,
    queued_at TEXT, queued_seq INTEGER NOT NULL, submitted_at TEXT,
    accepted_at TEXT, correlation TEXT, envelope TEXT,
    cancel_cause TEXT CHECK(cancel_cause IN ('cancel','close')), ended_seq INTEGER,
    evidence_dir TEXT, vendor_version TEXT,
    version_status TEXT CHECK(version_status IN ('tested','untested')),
    CHECK((state IN ('completed','failed','cancelled','unknown')) = (ended_seq IS NOT NULL)),
    CHECK((prompt IS NULL) <> (prompt_blob IS NULL)),
    PRIMARY KEY(session_id,number));
 CREATE UNIQUE INDEX turns_one_running ON turns(session_id) WHERE state='running';
 CREATE TABLE spawn_keys (
    key TEXT PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id),
    identity_len INTEGER NOT NULL,
    identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32), receipt TEXT NOT NULL);
 CREATE TABLE operations (
    session_id TEXT NOT NULL REFERENCES sessions(id), op_key TEXT NOT NULL,
    verb TEXT NOT NULL CHECK(verb IN ('resume','close','steer')), identity_len INTEGER NOT NULL,
    identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32),
    turn INTEGER, result TEXT, PRIMARY KEY(session_id,op_key),
    CHECK(verb IN ('close','steer') OR (turn IS NOT NULL AND result IS NOT NULL)),
    FOREIGN KEY(session_id,turn) REFERENCES turns(session_id,number));
 CREATE INDEX operations_open_steers ON operations(session_id,op_key)
    WHERE verb='steer' AND result IS NULL;
 CREATE TABLE events (
    session_id TEXT NOT NULL REFERENCES sessions(id), seq INTEGER NOT NULL,
    turn INTEGER, type TEXT NOT NULL, event TEXT NOT NULL,
    PRIMARY KEY(session_id,seq),
    FOREIGN KEY(session_id,turn) REFERENCES turns(session_id,number)
        DEFERRABLE INITIALLY DEFERRED);
 CREATE INDEX events_turn ON events(session_id,turn,seq);
 CREATE TABLE steps (
    session_id TEXT NOT NULL,
    turn INTEGER NOT NULL,
    step INTEGER NOT NULL CHECK(step >= 1),
    started_ms INTEGER NOT NULL,
    ended_ms INTEGER NOT NULL,
    tokens INTEGER CHECK(tokens IS NULL OR tokens >= 0),
    PRIMARY KEY(session_id, turn, step),
    FOREIGN KEY(session_id, turn) REFERENCES turns(session_id, number)
 ) WITHOUT ROWID;
 CREATE TABLE anchors (
    anchor_id TEXT PRIMARY KEY, generation TEXT NOT NULL, marker TEXT NOT NULL,
    socket_path TEXT NOT NULL, owner_session TEXT, owner_turn INTEGER, owner_server TEXT,
    uid INTEGER NOT NULL, boot_id TEXT NOT NULL, pid_namespace TEXT NOT NULL,
    phase TEXT NOT NULL, record_version INTEGER NOT NULL,
    pid INTEGER, pgid INTEGER, start_ticks INTEGER, vendor_pid INTEGER,
    absence_time TEXT,
    CHECK((owner_session IS NULL) = (owner_turn IS NULL)),
    CHECK((owner_server IS NULL) <> (owner_session IS NULL)),
    FOREIGN KEY(owner_session,owner_turn) REFERENCES turns(session_id,number));
 CREATE INDEX anchors_unproven ON anchors(anchor_id) WHERE absence_time IS NULL;
 CREATE UNIQUE INDEX anchors_one_server ON anchors(owner_server) WHERE owner_server IS NOT NULL;
 CREATE TABLE server_turns (
    session_id TEXT NOT NULL, turn INTEGER NOT NULL,
    anchor_id TEXT NOT NULL REFERENCES anchors(anchor_id),
    PRIMARY KEY(session_id, turn),
    FOREIGN KEY(session_id, turn) REFERENCES turns(session_id, number)
 ) WITHOUT ROWID;
 CREATE INDEX server_turns_anchor ON server_turns(anchor_id);
 PRAGMA user_version=10;
