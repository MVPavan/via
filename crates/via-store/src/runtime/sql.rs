//! SQLite migration and single-writer transaction implementation.

use std::sync::OnceLock;

use super::disk::{PAGE_BYTES, Wal, WalLimits};
use super::{
    AcceptanceRecord, ActiveTurn, CancelCause, ClosedOutcome, ClosedRecord, ClosingOutcome,
    ClosingRecord, Command, CommitOutcome, Connection, Duration, EventRecord, EventsPage,
    EventsQuery, EventsRead, EvidenceRefs, EvidenceRoot, FAILURE_BATCH_CANCELLATIONS,
    FailureResolutionRecord, Identity, InstanceRecord, KeyedOperation, ListPage, ListQuery,
    MIGRATABLE_VERSION, MetadataExt, OperationRecord, OperationVerb, OptionalExtension, PAGE_MAX,
    PAGE_SCAN, PAGE_WRAPPER, Path, Predecessors, Prompt, QueuedSummary, QueuedTurn, ReadCorruption,
    ReceiptRecord, ResumeRecord, RevisableTurn, RevisionRecord, SESSION_QUEUE_LIMIT,
    STATUS_ANCHORS, STATUS_QUEUE, STATUS_TURNS, SessionEventRecord, SessionId, SessionRoute,
    SessionSnapshot, SessionStatus, SessionSummary, SpawnKey, SpawnRecord, StatusQuery, StatusTurn,
    StepRow, StepsRecord, StoreError, StoreFailureKind, StoredEvent, StoredSpawnKey,
    SubmissionRecord, SubmitFailedRecord, Submitted, TerminalCancel, TerminalExtras, TerminalFacts,
    TerminalRecord, TransactionBehavior, TreeReceipt, TurnNumber, UnfinishedTurn, Value,
    check_schema_version, commit_anchor_identified, commit_anchor_intent, commit_arm_intent,
    commit_group_absence, commit_server_turn, commit_vendor_facts, count_unproven_anchors, fs,
    oneshot, params, read_anchor_cohort, read_anchor_owners, read_anchor_records,
    read_server_links,
    steer::{
        commit_steer_intent, commit_steer_outcome, record_steer_outcome, resolve_steer_intents,
    },
    tree::{ChildSpawn, DeadlineClock, TreeExpiry, TreeGuard, deadline_now},
    tree_sql::{
        append_notice, authenticate_node, check_child_spawn, check_tree_resume, commit_mail_ack,
        commit_root, commit_root_closed, commit_tree_op, commit_tree_op_done,
        commit_tree_op_escalation, expiry_stop, open_children, read_cleanup_evidence,
        read_mail_page, read_open_tree_ops, read_root, read_root_key, read_root_status,
        read_session_tree, read_session_tree_status, read_target_turns, read_tree_expirable,
        read_tree_op, read_tree_settle, session_mail, submission_gate, tree_deadline,
    },
};
use crate::{
    blob::{BlobRef, Blobs},
    lanes::{DeadGuard, Lanes},
};

/// Classifies a SQLite error before `COMMIT`: corruption is `Corrupt`, which
/// always latches; anything else rolled the transaction back (design §7.1).
#[expect(
    clippy::needless_pass_by_value,
    reason = "the map_err adapter receives the error by value"
)]
pub(super) fn sql_error(error: rusqlite::Error) -> StoreError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase) => {
            StoreError::Corrupt(error.to_string())
        }
        _ => StoreError::Write(error.to_string()),
    }
}

/// Classifies a failed `COMMIT` step (design §7.1): corruption is `Corrupt`,
/// which always latches. `SQLITE_FULL` (SQLite's unix VFS reports `ENOSPC`
/// as it) rolls back and is known not committed (Task 4 design §5.3):
/// `Write`, which [`settled`] turns `Uncertain` if the rollback failed. Any
/// other failure leaves the outcome unknown, so it is `Uncertain`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "the map_err adapter receives the error by value"
)]
pub(super) fn commit_error(error: rusqlite::Error) -> StoreError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase) => {
            StoreError::Corrupt(error.to_string())
        }
        Some(rusqlite::ErrorCode::DiskFull) => StoreError::Write(error.to_string()),
        _ => StoreError::Uncertain(error.to_string()),
    }
}

/// A mutation's result once its transaction ended (Task 4 design §5.3): a
/// failure that wrote nothing is known only if the transaction is rolled
/// back. rusqlite rolls back a dropped transaction and ignores a failed
/// rollback, so the writer checks: a connection still inside a transaction
/// gets one more `ROLLBACK`, and if that fails too the outcome is
/// `Uncertain`, which latches. The test-only `store.rollback.fail` point
/// reports a failed rollback.
fn settled<T>(conn: &Connection, result: Result<T, StoreError>) -> Result<T, StoreError> {
    let error = match result {
        Ok(value) => return Ok(value),
        Err(
            error @ (StoreError::Uncertain(_) | StoreError::WriterLost | StoreError::Corrupt(_)),
        ) => return Err(error),
        Err(error) => error,
    };
    #[cfg(feature = "test-failpoints")]
    if crate::failpoint::hit("store.rollback.fail").is_err() {
        return Err(StoreError::Uncertain(format!(
            "rollback failed after: {error}"
        )));
    }
    if conn.is_autocommit() {
        return Err(error);
    }
    match conn.execute_batch("ROLLBACK") {
        Ok(()) if conn.is_autocommit() => Err(error),
        _ => Err(StoreError::Uncertain(format!(
            "rollback failed after: {error}"
        ))),
    }
}

/// Commits `tx`; every Store transaction commits through here, so every
/// commit site classifies a failure alike ([`commit_error`]).
pub(super) fn commit(tx: rusqlite::Transaction<'_>) -> Result<(), StoreError> {
    tx.commit().map_err(commit_error)
}

/// Test-only seams inside a transaction, just before `COMMIT` (design §10):
/// a `fail_io` at `point` or at `store.commit.fail_persistent` rolls the
/// transaction back, so the write is not committed; a pause holds the writer.
#[cfg(feature = "test-failpoints")]
pub(super) fn commit_seam(point: &'static str) -> Result<(), StoreError> {
    for point in [point, "store.commit.fail_persistent"] {
        crate::failpoint::hit(point).map_err(|error| StoreError::Write(error.to_string()))?;
    }
    Ok(())
}

/// [`commit_seam`] at a named point; nothing at all, not even the point's
/// name, in a release build.
macro_rules! before_commit {
    ($point:expr) => {
        #[cfg(feature = "test-failpoints")]
        crate::runtime::sql::commit_seam($point)?;
    };
}
pub(super) use before_commit;

pub(super) fn validate_state(path: &Path) -> Result<(), StoreError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|error| StoreError::Open(error.to_string()))?;
    if !metadata.file_type().is_dir()
        || metadata.mode() & 0o777 != 0o700
        || metadata.uid() != current_uid()?
    {
        return Err(StoreError::Open(format!(
            "unsafe State directory: mode {:o}, uid {}, expected uid {}",
            metadata.mode() & 0o777,
            metadata.uid(),
            current_uid()?
        )));
    }
    Ok(())
}

pub(super) fn current_uid() -> Result<u32, StoreError> {
    // Linux S1 reads its own kernel process metadata; no vendor environment is inspected.
    let status = fs::read_to_string("/proc/self/status")
        .map_err(|error| StoreError::Open(error.to_string()))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .and_then(|value| value.split_whitespace().next())
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| StoreError::Open("current uid unavailable".to_owned()))
}

pub(super) fn validate_regular(path: &Path) -> Result<(), StoreError> {
    let metadata =
        fs::symlink_metadata(path).map_err(|error| StoreError::Open(error.to_string()))?;
    if !metadata.file_type().is_file()
        || metadata.mode() & 0o777 != 0o600
        || metadata.uid() != current_uid()?
    {
        return Err(StoreError::Open("unsafe Store file".to_owned()));
    }
    Ok(())
}

/// Schema v10 (runtime §6; Task 4 design §6.6 plus the session's persisted
/// `adapter_version`, the instance each turn's `turn.started` recorded,
/// server-owned anchors, the turn → server-anchor link and keyed `steer`
/// operation rows), frozen by `s1_store_v10_fixture_is_the_frozen_v10_schema`.
/// A new Store runs it and then [`SCHEMA_V11`], in one transaction, so a new
/// and a migrated Store have the same schema.
pub(super) const SCHEMA_V10: &str = include_str!("schema_v10.sql");

/// The v10 → v11 delta (ownership §7.1, decision D1): roots, root keys,
/// the child edge and mailbox columns of `sessions`, notices and tree
/// operations; purely additive, so existing rows are untouched and every
/// session starts outside any tree. Frozen by `s1_store_v11_schema_is_frozen`.
pub(super) const SCHEMA_V11: &str = include_str!("schema_v11.sql");

/// Configures the sole writable connection; initializes the schema only in
/// a database this open `created`. The version is checked again before the
/// first mutation, the journal-mode switch. The checkpoint policy is
/// `wal`'s (Task 4 design §5.4): a passive checkpoint after
/// `checkpoint_bytes` of growth, in whole pages, and a WAL cut to
/// `checkpoint_bytes` when it resets (`journal_size_limit`).
pub(super) fn configure(
    conn: &mut Connection,
    created: bool,
    wal: &WalLimits,
) -> Result<(), StoreError> {
    conn.busy_timeout(Duration::from_millis(250))
        .map_err(|error| StoreError::Open(error.to_string()))?;
    let version: i64 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(|error| StoreError::Open(error.to_string()))?;
    check_schema_version(version, created)?;
    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .map_err(|error| StoreError::Open(error.to_string()))?;
    if journal != "wal" {
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|error| StoreError::Open(error.to_string()))?;
        let changed: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .map_err(|error| StoreError::Open(error.to_string()))?;
        if changed != "wal" {
            return Err(StoreError::Open("WAL mode unavailable".to_owned()));
        }
    }
    conn.execute_batch(
        "PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON; PRAGMA cache_size=-8192; PRAGMA mmap_size=0;",
    )
    .map_err(|error| StoreError::Open(error.to_string()))?;
    let pages = i64::try_from(wal.checkpoint_bytes / PAGE_BYTES)
        .map_err(|error| StoreError::Open(error.to_string()))?;
    let limit =
        i64::try_from(wal.checkpoint_bytes).map_err(|error| StoreError::Open(error.to_string()))?;
    conn.execute_batch(&format!(
        "PRAGMA wal_autocheckpoint={pages}; PRAGMA journal_size_limit={limit};"
    ))
    .map_err(|error| StoreError::Open(error.to_string()))?;
    if version == 0 {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| StoreError::Open(error.to_string()))?;
        tx.execute_batch(SCHEMA_V10)
            .and_then(|()| tx.execute_batch(SCHEMA_V11))
            .map_err(|error| StoreError::Open(error.to_string()))?;
        commit(tx)?;
    } else if version == MIGRATABLE_VERSION {
        migrate_v11(conn)?;
    }
    Ok(())
}

/// The v10 → v11 migration (ownership §7.2, decision D1): one transaction
/// with the `user_version` bump, run only after the read-only version
/// inspection. One-way: once committed, a v10 build refuses the Store as
/// newer. A failure or crash before `COMMIT` leaves the v10 Store intact.
/// Test builds: `store.migrate.v11` acts inside the transaction, after the
/// delta and before `COMMIT`.
fn migrate_v11(conn: &mut Connection) -> Result<(), StoreError> {
    let open = |error: rusqlite::Error| StoreError::Open(format!("v10 → v11 migration: {error}"));
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(open)?;
    tx.execute_batch(SCHEMA_V11).map_err(open)?;
    #[cfg(feature = "test-failpoints")]
    crate::failpoint::hit("store.migrate.v11")
        .map_err(|error| StoreError::Open(format!("v10 → v11 migration: {error}")))?;
    commit(tx).map_err(|error| StoreError::Open(format!("v10 → v11 migration: {error}")))
}

/// The SQLite thread's body (design §6.1, §6.3): serves the lanes in
/// service order until the fence drains them. It runs under a
/// [`DeadGuard`], so however it ends, unwinding included, the writer is
/// marked dead and the request in hand and every queued one fail
/// `WriterLost`. Every mutation passes `wal`'s policy (Task 4 design
/// §5.4) before and after it, and then changes `commits` (§4.1).
pub(super) fn writer_loop(
    mut conn: Connection,
    lanes: &Lanes,
    corruption: &ReadCorruption,
    blobs: &Blobs,
    mut wal: Wal,
    commits: &tokio::sync::watch::Sender<u64>,
    clock: &OnceLock<DeadlineClock>,
) {
    let mut guard = DeadGuard::new(lanes);
    while let Some(command) = lanes.pop() {
        guard.in_flight = Some(command);
        // Test-only `store.writer.before_serve`: a pause holds the request
        // in hand; `fail_io` kills the writer with it (design §13.1).
        #[cfg(feature = "test-failpoints")]
        if crate::failpoint::hit("store.writer.before_serve").is_err() {
            writer_died();
        }
        let Some(command) = guard.in_flight.take() else {
            continue;
        };
        // Test-only `store.writer.lost`: the worker drops the request and its
        // reply unserved, as a writer that is gone would (design §7.1).
        #[cfg(feature = "test-failpoints")]
        if crate::failpoint::hit("store.writer.lost").is_err() {
            drop(command);
            continue;
        }
        // Test builds: each read is counted (`Store::read_count`) and
        // `store.read.delay_ms` may delay it (design §13.1).
        #[cfg(feature = "test-failpoints")]
        if command.is_read() {
            lanes.count_read();
            let _ = crate::failpoint::hit("store.read.delay_ms");
        }
        // Reads are served first; anything else is a mutation.
        let Some(command) = serve_read(&conn, command, corruption) else {
            continue;
        };
        let Some(command) = wal.admit(&conn, command) else {
            continue;
        };
        serve_write(&mut conn, command, blobs, clock);
        wal.committed(&conn);
        // Also after a failed write: a waiter only re-reads.
        commits.send_modify(|count| *count = count.wrapping_add(1));
    }
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
    drop(guard);
}

/// Test builds: the writer thread dies, unwinding, as a failed SQLite
/// thread would.
#[cfg(feature = "test-failpoints")]
#[expect(clippy::panic, reason = "the seam kills the writer thread")]
fn writer_died() -> ! {
    panic!("store.writer.before_serve: the writer died");
}

impl Command {
    /// Whether the command only reads.
    fn is_read(&self) -> bool {
        matches!(
            self,
            Self::SpawnKey(..)
                | Self::Operation(..)
                | Self::KeyedOperation(..)
                | Self::Snapshot(..)
                | Self::QueuedTurn(..)
                | Self::Predecessors(..)
                | Self::NextSeq(..)
                | Self::ResultText(..)
                | Self::TerminalFacts(..)
                | Self::Revisable(..)
                | Self::CloseResult(..)
                | Self::ClosingSessions(..)
                | Self::Terminated(..)
                | Self::Events(..)
                | Self::EventsPage(..)
                | Self::ListPage(..)
                | Self::EvidenceRefs(..)
                | Self::Status(..)
                | Self::Authenticate(..)
                | Self::Unfinished(..)
                | Self::AnchorOwners(..)
                | Self::UnprovenAnchors(..)
                | Self::AnchorCohort(..)
                | Self::QueuedTurns(..)
                | Self::AnchorRecords(..)
                | Self::ServerLinks(..)
                | Self::SessionAnchorsUnproven(..)
                | Self::RootKey(..)
                | Self::Root(..)
                | Self::RootStatus(..)
                | Self::TreeExpirable(..)
                | Self::AuthenticateNode(..)
                | Self::SessionTree(..)
                | Self::MailPage(..)
                | Self::TreeOpRead(..)
                | Self::OpenTreeOps(..)
                | Self::CleanupEvidence(..)
                | Self::TreeSettle(..)
                | Self::TargetTurns(..)
        )
    }

    /// The test-only seam that reports SQLite corruption on this read
    /// command alone (design §10); `None` for a mutation.
    #[cfg(feature = "test-failpoints")]
    fn corrupt_point(&self) -> Option<&'static str> {
        Some(match self {
            Self::SpawnKey(..) => "store.read.corrupt.spawn_key",
            Self::Operation(..) => "store.read.corrupt.operation",
            Self::KeyedOperation(..) => "store.read.corrupt.keyed_operation",
            Self::Snapshot(..) => "store.read.corrupt.snapshot",
            Self::QueuedTurn(..) => "store.read.corrupt.queued_turn",
            Self::Predecessors(..) => "store.read.corrupt.predecessors",
            Self::NextSeq(..) => "store.read.corrupt.next_seq",
            Self::ResultText(..) => "store.read.corrupt.result",
            Self::TerminalFacts(..) => "store.read.corrupt.terminal_facts",
            Self::Revisable(..) => "store.read.corrupt.revisable",
            Self::CloseResult(..) => "store.read.corrupt.close_result",
            Self::ClosingSessions(..) => "store.read.corrupt.closing_sessions",
            Self::Terminated(..) => "store.read.corrupt.terminated",
            Self::Events(..) => "store.read.corrupt.events",
            Self::EventsPage(..) => "store.read.corrupt.events_page",
            Self::ListPage(..) => "store.read.corrupt.list",
            Self::EvidenceRefs(..) => "store.read.corrupt.logs",
            Self::Status(..) => "store.read.corrupt.status",
            Self::Authenticate(..) => "store.read.corrupt.authenticate",
            Self::Unfinished(..) => "store.read.corrupt.unfinished",
            Self::AnchorOwners(..) => "store.read.corrupt.anchor_owners",
            Self::UnprovenAnchors(..) => "store.read.corrupt.unproven_anchors",
            Self::AnchorCohort(..) => "store.read.corrupt.anchor_cohort",
            Self::QueuedTurns(..) => "store.read.corrupt.queued_turns",
            Self::AnchorRecords(..) => "store.read.corrupt.anchor_records",
            Self::ServerLinks(..) => "store.read.corrupt.server_links",
            Self::SessionAnchorsUnproven(..) => "store.read.corrupt.session_anchors",
            Self::RootKey(..) => "store.read.corrupt.root_key",
            Self::Root(..) => "store.read.corrupt.root",
            Self::RootStatus(..) => "store.read.corrupt.root_status",
            Self::TreeExpirable(..) => "store.read.corrupt.tree_expirable",
            Self::AuthenticateNode(..) => "store.read.corrupt.authenticate_node",
            Self::SessionTree(..) => "store.read.corrupt.session_tree",
            Self::MailPage(..) => "store.read.corrupt.mail",
            Self::TreeOpRead(..) => "store.read.corrupt.tree_op",
            Self::OpenTreeOps(..) => "store.read.corrupt.open_tree_ops",
            Self::CleanupEvidence(..) => "store.read.corrupt.cleanup_evidence",
            Self::TreeSettle(..) => "store.read.corrupt.tree_settle",
            Self::TargetTurns(..) => "store.read.corrupt.target_turns",
            Self::Spawn(..)
            | Self::Resume(..)
            | Self::Submission(..)
            | Self::Acceptance(..)
            | Self::Event(..)
            | Self::SessionEvent(..)
            | Self::Steps(..)
            | Self::Terminal(..)
            | Self::Revision(..)
            | Self::Closing(..)
            | Self::Closed(..)
            | Self::SteerIntent(..)
            | Self::SteerOutcome(..)
            | Self::SteerIntentsResolved(..)
            | Self::SubmitFailed(..)
            | Self::TreeExpiry(..)
            | Self::FailureResolution(..)
            | Self::ClosingTerminal(..)
            | Self::SessionClosed(..)
            | Self::AnchorIntent(..)
            | Self::AnchorIdentified(..)
            | Self::ArmIntent(..)
            | Self::VendorFacts(..)
            | Self::GroupAbsence(..)
            | Self::ServerTurn(..)
            | Self::VerifyBlobs(..)
            | Self::SweepBlobs(..)
            | Self::RootOpen(..)
            | Self::MailAck(..)
            | Self::TreeOp(..)
            | Self::TreeOpEscalation(..)
            | Self::TreeOpDone(..)
            | Self::RootClosed(..) => return None,
        })
    }
}

/// Test-only seams on a read the worker dequeued (design §6.7, §7.1, §7.3):
/// `store.read.stall` pauses the worker; `store.sqlite.corrupt` reports
/// corruption on every read, and `store.read.corrupt.<command>` only on
/// that read command ([`Command::corrupt_point`]); `store.read.dispatch`
/// fails the dispatcher's head reads (predecessors, the queued row, the
/// head's next sequence) and `store.read.queued_turn` only the queued-row
/// read.
#[cfg(feature = "test-failpoints")]
fn read_seams(command: &Command) -> Result<(), StoreError> {
    use crate::failpoint::hit;
    let injected = |error: std::io::Error| StoreError::Write(error.to_string());
    let corrupt = |error: std::io::Error| StoreError::Corrupt(error.to_string());
    hit("store.read.stall").map_err(injected)?;
    hit("store.sqlite.corrupt").map_err(corrupt)?;
    if let Some(point) = command.corrupt_point() {
        hit(point).map_err(corrupt)?;
    }
    if matches!(
        command,
        Command::Predecessors(..) | Command::QueuedTurn(..) | Command::NextSeq(..)
    ) {
        hit("store.read.dispatch").map_err(injected)?;
    }
    if matches!(command, Command::QueuedTurn(..)) {
        hit("store.read.queued_turn").map_err(injected)?;
    }
    Ok(())
}

/// Serves a read command; returns any other command unserved. Every read
/// reply, a test seam's failure included, passes [`answer`], so SQLite
/// corruption on any read reaches the observer before the reply.
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive match over every command"
)]
fn serve_read(conn: &Connection, command: Command, corruption: &ReadCorruption) -> Option<Command> {
    if !command.is_read() {
        return Some(command);
    }
    // A seam's failure is the read's reply, through the same `answer`.
    #[cfg(feature = "test-failpoints")]
    let seam = read_seams(&command);
    #[cfg(not(feature = "test-failpoints"))]
    let seam: Result<(), StoreError> = Ok(());
    // Every reply below passes `answer`, after the seam.
    macro_rules! reply {
        ($reply:expr, $read:expr) => {{
            answer(corruption, $reply, seam.and_then(|()| $read));
        }};
    }

    match command {
        Command::SpawnKey(key, reply) => reply!(reply, read_spawn_key(conn, &key)),
        Command::Operation(session, op_key, reply) => {
            reply!(reply, read_operation(conn, &session, &op_key));
        }
        Command::KeyedOperation(session, op_key, reply) => {
            reply!(reply, read_keyed_operation(conn, &session, &op_key));
        }
        Command::Snapshot(session, reply) => reply!(reply, read_snapshot(conn, &session)),
        Command::QueuedTurn(session, turn, reply) => {
            reply!(reply, read_queued_turn(conn, &session, turn));
        }
        Command::Predecessors(session, turn, reply) => {
            reply!(reply, read_predecessors(conn, &session, turn));
        }
        Command::NextSeq(session, reply) => reply!(reply, read_next_seq(conn, &session)),
        Command::ResultText(session, turn, reply) => {
            reply!(reply, read_result_text(conn, &session, turn));
        }
        Command::TerminalFacts(session, turn, reply) => {
            reply!(reply, read_terminal_facts(conn, &session, turn));
        }
        Command::Revisable(session, turn, reply) => {
            reply!(reply, read_revisable(conn, &session, turn));
        }
        Command::CloseResult(session, reply) => reply!(reply, read_close_result(conn, &session)),
        Command::ClosingSessions(after, limit, reply) => {
            reply!(reply, read_closing_sessions(conn, after.as_ref(), limit));
        }
        Command::Terminated(turns, reply) => reply!(reply, read_terminated(conn, turns)),
        Command::Events(session, from, limit, reply) => {
            reply!(reply, read_events(conn, &session, from, limit));
        }
        Command::EventsPage(query, reply) => reply!(reply, read_events_page(conn, &query)),
        Command::ListPage(query, reply) => reply!(reply, read_list_page(conn, &query)),
        Command::EvidenceRefs(session, turn, reply) => {
            reply!(reply, read_evidence_refs(conn, &session, turn));
        }
        Command::Status(query, reply) => reply!(reply, read_session_status(conn, &query)),
        Command::Authenticate(session, hash, reply) => {
            reply!(reply, authenticate(conn, &session, &hash));
        }
        Command::Unfinished(reply) => reply!(reply, read_unfinished(conn)),
        Command::AnchorOwners(after, limit, cohort, reply) => reply!(
            reply,
            read_anchor_owners(conn, after.as_deref(), limit, cohort)
        ),
        Command::UnprovenAnchors(after, limit, cohort, reply) => reply!(
            reply,
            count_unproven_anchors(conn, after.as_deref(), limit, cohort)
        ),
        Command::AnchorCohort(reply) => reply!(reply, read_anchor_cohort(conn)),
        Command::QueuedTurns(after, limit, reply) => {
            reply!(reply, read_queued_turns(conn, after.as_ref(), limit));
        }
        Command::AnchorRecords(query, reply) => {
            let records = seam.and_then(|()| read_anchor_records(conn, &query));
            answer_journal(corruption, reply, records);
        }
        Command::ServerLinks(turns, reply) => {
            let links = seam.and_then(|()| read_server_links(conn, &turns));
            answer_journal(corruption, reply, links);
        }
        Command::SessionAnchorsUnproven(session, reply) => {
            let unproven = seam.and_then(|()| session_anchors_unproven(conn, session.as_str()));
            answer_journal(corruption, reply, unproven);
        }
        Command::RootKey(key, reply) => reply!(reply, read_root_key(conn, &key)),
        Command::Root(root, reply) => reply!(reply, read_root(conn, &root)),
        Command::RootStatus(root, reply) => reply!(reply, read_root_status(conn, &root)),
        Command::TreeExpirable(root, reply) => reply!(reply, read_tree_expirable(conn, &root)),
        Command::AuthenticateNode(node, hash, reply) => {
            reply!(reply, authenticate_node(conn, &node, &hash));
        }
        Command::SessionTree(session, reply) => reply!(reply, read_session_tree(conn, &session)),
        Command::MailPage(query, reply) => reply!(reply, read_mail_page(conn, &query)),
        Command::TreeOpRead(lookup, reply) => reply!(reply, read_tree_op(conn, &lookup)),
        Command::OpenTreeOps(after, limit, reply) => {
            reply!(reply, read_open_tree_ops(conn, after.as_ref(), limit));
        }
        Command::CleanupEvidence(node, scope, reply) => {
            reply!(reply, read_cleanup_evidence(conn, &node, scope));
        }
        Command::TreeSettle(node, reply) => reply!(reply, read_tree_settle(conn, &node)),
        Command::TargetTurns(turns, reply) => reply!(reply, read_target_turns(conn, &turns)),
        // `is_read` returned every other command above.
        command @ (Command::Spawn(..)
        | Command::Resume(..)
        | Command::Submission(..)
        | Command::Acceptance(..)
        | Command::Event(..)
        | Command::SessionEvent(..)
        | Command::Steps(..)
        | Command::Terminal(..)
        | Command::Revision(..)
        | Command::ClosingTerminal(..)
        | Command::SessionClosed(..)
        | Command::Closing(..)
        | Command::Closed(..)
        | Command::SteerIntent(..)
        | Command::SteerOutcome(..)
        | Command::SteerIntentsResolved(..)
        | Command::SubmitFailed(..)
        | Command::TreeExpiry(..)
        | Command::FailureResolution(..)
        | Command::AnchorIntent(..)
        | Command::AnchorIdentified(..)
        | Command::ArmIntent(..)
        | Command::VendorFacts(..)
        | Command::GroupAbsence(..)
        | Command::ServerTurn(..)
        | Command::VerifyBlobs(..)
        | Command::SweepBlobs(..)
        | Command::RootOpen(..)
        | Command::MailAck(..)
        | Command::TreeOp(..)
        | Command::TreeOpEscalation(..)
        | Command::TreeOpDone(..)
        | Command::RootClosed(..)) => return Some(command),
    }
    None
}

/// Sends a journal read's reply as its failure kind; SQLite corruption
/// reaches the observer first (design §7.1).
fn answer_journal<T>(
    corruption: &ReadCorruption,
    reply: oneshot::Sender<Result<T, StoreFailureKind>>,
    result: Result<T, StoreError>,
) {
    if matches!(result, Err(StoreError::Corrupt(_))) {
        corruption.report();
    }
    let _ = reply.send(result.map_err(|error| error.kind()));
}

/// Sends a read reply; SQLite corruption reaches the observer first
/// (design §7.1).
fn answer<T>(
    corruption: &ReadCorruption,
    reply: oneshot::Sender<Result<T, StoreError>>,
    result: Result<T, StoreError>,
) {
    if matches!(result, Err(StoreError::Corrupt(_))) {
        corruption.report();
    }
    let _ = reply.send(result);
}

/// Serves one mutation command, or a blob check or the steer intents'
/// recovery the thread runs before admission. Every mutation's result
/// passes [`settled`] before its reply.
fn serve_write(
    conn: &mut Connection,
    command: Command,
    blobs: &Blobs,
    clock: &OnceLock<DeadlineClock>,
) {
    if let Command::VerifyBlobs(reply) = command {
        let _ = reply.send(verify_blobs(conn, blobs));
        return;
    }
    if let Command::SweepBlobs(reply) = command {
        let _ = reply.send(sweep_blobs(conn, blobs));
        return;
    }
    // Restart recovery's bookkeeping before admission, like the blob
    // sweep: no per-mutation test seam, so it moves no seam's hit count.
    if let Command::SteerIntentsResolved(result, reply) = command {
        let resolved = resolve_steer_intents(conn, &result);
        let _ = reply.send(settled(conn, resolved));
        return;
    }
    #[cfg(feature = "test-failpoints")]
    let full = full_seam(conn);
    serve_mutation(conn, command, clock);
    #[cfg(feature = "test-failpoints")]
    if full {
        let _ = conn.pragma_update(None, "max_page_count", 4_294_967_294_i64);
    }
}

/// Test builds: `fail_io` at `store.sqlite.full` caps the database at its
/// current size for the next mutation, so a transaction that needs a new
/// page meets a real `SQLITE_FULL` (design §5.3, §13.2). True when armed.
#[cfg(feature = "test-failpoints")]
fn full_seam(conn: &Connection) -> bool {
    if crate::failpoint::hit("store.sqlite.full").is_ok() {
        return false;
    }
    let Ok(pages) = conn.pragma_query_value(None, "page_count", |row| row.get::<_, i64>(0)) else {
        return false;
    };
    conn.pragma_update(None, "max_page_count", pages).is_ok()
}

/// Serves one mutation command; its reply follows [`settled`].
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive match over every command"
)]
fn serve_mutation(conn: &mut Connection, command: Command, clock: &OnceLock<DeadlineClock>) {
    macro_rules! reply {
        ($reply:expr, $result:expr) => {{
            let result = $result;
            send_commit($reply, settled(conn, result));
        }};
    }
    macro_rules! journal {
        ($reply:expr, $result:expr) => {{
            let result = $result;
            let _ = $reply.send(as_commit(settled(conn, result)));
        }};
    }
    match command {
        Command::Spawn(record, key, child, reply) => {
            reply!(
                reply,
                commit_spawn(conn, record, key, (child.as_ref(), clock))
            );
        }
        Command::Resume(record, guard, reply) => {
            reply!(reply, commit_resume(conn, &record, guard.as_ref(), clock));
        }
        Command::RootOpen(record, key, reply) => {
            reply!(reply, commit_root(conn, record, key.as_ref()));
        }
        Command::MailAck(owner, through, reply) => {
            reply!(reply, commit_mail_ack(conn, &owner, through));
        }
        Command::TreeOp(intent, reply) => reply!(reply, commit_tree_op(conn, &intent, clock)),
        Command::TreeOpEscalation(op, mode, after, reply) => {
            reply!(
                reply,
                commit_tree_op_escalation(conn, (op, mode, after), clock)
            );
        }
        Command::TreeOpDone(op, result, done, reply) => {
            reply!(reply, commit_tree_op_done(conn, op, &result, done));
        }
        Command::RootClosed(closure, reply) => reply!(reply, commit_root_closed(conn, &closure)),
        Command::Submission(record, reply) => {
            reply!(reply, commit_submission(conn, &record, clock));
        }
        Command::Acceptance(record, reply) => reply!(reply, commit_acceptance(conn, &record)),
        Command::Event(record, reply) => reply!(reply, commit_event(conn, &record)),
        Command::SessionEvent(record, reply) => {
            reply!(reply, commit_session_event(conn, &record));
        }
        Command::Steps(record, reply) => reply!(reply, commit_steps(conn, &record)),
        Command::Terminal(record, extras, reply) => {
            reply!(
                reply,
                commit_terminal(conn, &record, &extras, None).map(drop)
            );
        }
        Command::SessionClosed(session, closed, reply) => {
            reply!(reply, commit_session_closed(conn, &session, &closed));
        }
        Command::Revision(record, reply) => reply!(reply, commit_revision(conn, &record)),
        Command::ClosingTerminal(record, closed, reply) => {
            let extras = TerminalExtras::default();
            reply!(
                reply,
                commit_terminal(conn, &record, &extras, Some(&closed))
            );
        }
        Command::Closing(record, reply) => reply!(reply, commit_closing(conn, &record)),
        Command::Closed(record, reply) => reply!(reply, commit_closed(conn, &record)),
        Command::SteerIntent(intent, reply) => reply!(reply, commit_steer_intent(conn, &intent)),
        Command::SteerOutcome(session, outcome, reply) => {
            reply!(reply, commit_steer_outcome(conn, &session, &outcome));
        }
        Command::SubmitFailed(record, reply) => reply!(reply, commit_submit_failed(conn, &record)),
        Command::TreeExpiry(record, reply) => {
            reply!(reply, commit_tree_expiry(conn, &record, clock));
        }
        Command::FailureResolution(record, reply) => {
            reply!(reply, commit_failure_resolution(conn, &record));
        }
        Command::AnchorIntent(intent, reply) => {
            journal!(reply, commit_anchor_intent(conn, &intent));
        }
        Command::AnchorIdentified(id, generation, version, identity, reply) => {
            journal!(
                reply,
                commit_anchor_identified(conn, &id, &generation, version, &identity)
            );
        }
        Command::ArmIntent(id, generation, version, reply) => {
            journal!(reply, commit_arm_intent(conn, &id, &generation, version));
        }
        Command::VendorFacts(id, generation, pid, reply) => {
            journal!(reply, commit_vendor_facts(conn, &id, &generation, pid));
        }
        Command::GroupAbsence(proof, reply) => journal!(reply, commit_group_absence(conn, &proof)),
        Command::ServerTurn(anchor_id, session, turn, reply) => {
            journal!(reply, commit_server_turn(conn, &anchor_id, &session, turn));
        }
        // `writer_loop` serves reads first and `serve_write` the blob checks
        // and the steer intents' recovery.
        Command::SpawnKey(..)
        | Command::Operation(..)
        | Command::KeyedOperation(..)
        | Command::Snapshot(..)
        | Command::QueuedTurn(..)
        | Command::NextSeq(..)
        | Command::Predecessors(..)
        | Command::ResultText(..)
        | Command::TerminalFacts(..)
        | Command::Revisable(..)
        | Command::CloseResult(..)
        | Command::ClosingSessions(..)
        | Command::Terminated(..)
        | Command::Events(..)
        | Command::EventsPage(..)
        | Command::ListPage(..)
        | Command::EvidenceRefs(..)
        | Command::Status(..)
        | Command::Authenticate(..)
        | Command::Unfinished(..)
        | Command::AnchorOwners(..)
        | Command::UnprovenAnchors(..)
        | Command::AnchorCohort(..)
        | Command::QueuedTurns(..)
        | Command::AnchorRecords(..)
        | Command::ServerLinks(..)
        | Command::SessionAnchorsUnproven(..)
        | Command::RootKey(..)
        | Command::Root(..)
        | Command::RootStatus(..)
        | Command::TreeExpirable(..)
        | Command::AuthenticateNode(..)
        | Command::SessionTree(..)
        | Command::MailPage(..)
        | Command::TreeOpRead(..)
        | Command::OpenTreeOps(..)
        | Command::CleanupEvidence(..)
        | Command::TreeSettle(..)
        | Command::TargetTurns(..)
        | Command::VerifyBlobs(..)
        | Command::SweepBlobs(..)
        | Command::SteerIntentsResolved(..) => {}
    }
}

/// Every blob a row names (design §6.5 recovery).
fn referenced_blobs(conn: &Connection) -> Result<Vec<BlobRef>, StoreError> {
    let mut statement = conn
        .prepare("SELECT prompt_blob FROM turns WHERE prompt_blob IS NOT NULL")
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(sql_error)?;
    rows.map(|row| {
        let stored = row.map_err(sql_error)?;
        BlobRef::decode(&stored).map_err(|_| StoreError::Corrupt("blob reference".to_owned()))
    })
    .collect()
}

/// Checks every referenced blob: a regular file of its recorded length and
/// SHA-256, else `Corrupt`.
fn verify_blobs(conn: &Connection, blobs: &Blobs) -> Result<(), StoreError> {
    for blob in referenced_blobs(conn)? {
        blobs.verify(&blob)?;
    }
    Ok(())
}

/// Unlinks every blob file no row names.
fn sweep_blobs(conn: &Connection, blobs: &Blobs) -> Result<u64, StoreError> {
    let referenced = referenced_blobs(conn)?
        .into_iter()
        .map(|blob| blob.id().to_owned())
        .collect();
    blobs.sweep(&referenced)
}

/// Replies to a Core lifecycle mutation after its transaction ended. The
/// test-only `store.commit.reply_lost` point can lose that reply: the caller
/// then learns nothing about a mutation that may be durable.
fn send_commit<T>(reply: oneshot::Sender<T>, result: T) {
    #[cfg(feature = "test-failpoints")]
    if crate::failpoint::hit("store.commit.reply_lost").is_err() {
        return;
    }
    let _ = reply.send(result);
}

fn as_commit<T>(result: Result<T, StoreError>) -> CommitOutcome<T> {
    match result {
        Ok(value) => CommitOutcome::Committed(value),
        Err(error) => error.journal_outcome(),
    }
}

fn seq(event: &Value) -> Result<u64, StoreError> {
    event
        .get("seq")
        .and_then(Value::as_u64)
        .ok_or(StoreError::Constraint("event sequence missing"))
}

pub(super) fn json(value: &Value) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|error| StoreError::Write(error.to_string()))
}

/// A stored identity length; one past `i64` cannot be stored.
pub(super) fn identity_len(identity: &Identity) -> Result<i64, StoreError> {
    i64::try_from(identity.len).map_err(|_| StoreError::Constraint("identity too long"))
}

/// Reads back a stored identity pair.
pub(super) fn stored_identity(len: i64, sha256: &[u8]) -> Result<Identity, StoreError> {
    Ok(Identity {
        len: u64::try_from(len).map_err(|_| StoreError::CorruptEvidence)?,
        sha256: sha256.try_into().map_err(|_| StoreError::CorruptEvidence)?,
    })
}

/// Parses an event's `at`, strictly `YYYY-MM-DDTHH:MM:SS.mmmZ` as Core
/// writes it, to Unix milliseconds (design §6.6); anything else is
/// `Constraint`.
pub(super) fn at_ms(at: &str) -> Result<i64, StoreError> {
    const BAD: StoreError = StoreError::Constraint("event time is not RFC 3339 UTC milliseconds");
    let bytes = at.as_bytes();
    if bytes.len() != 24
        || [
            (4, b'-'),
            (7, b'-'),
            (10, b'T'),
            (13, b':'),
            (16, b':'),
            (19, b'.'),
            (23, b'Z'),
        ]
        .iter()
        .any(|&(index, byte)| bytes[index] != byte)
    {
        return Err(BAD);
    }
    let number = |from: usize, to: usize| -> Result<i64, StoreError> {
        let digits = &bytes[from..to];
        if !digits.iter().all(u8::is_ascii_digit) {
            return Err(BAD);
        }
        Ok(digits
            .iter()
            .fold(0_i64, |value, digit| value * 10 + i64::from(digit - b'0')))
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second, milli) = (
        number(11, 13)?,
        number(14, 16)?,
        number(17, 19)?,
        number(20, 23)?,
    );
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return Err(BAD),
    };
    if !(1..=month_days).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return Err(BAD);
    }
    // Days from civil (H. Hinnant), the inverse of Core's `rfc3339`.
    let shifted = if month <= 2 { year - 1 } else { year };
    let era = shifted.div_euclid(400);
    let year_of_era = shifted - era * 400;
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Ok(((days * 24 + hour) * 60 + minute) * 60_000 + second * 1000 + milli)
}

/// Commits a spawn receipt; with `child`, after the tree checks
/// ([`check_child_spawn`]) in the same transaction, which refuse with
/// nothing written, and with the child's edge (ownership §3.3, §7.1).
fn commit_spawn(
    conn: &mut Connection,
    record: SpawnRecord,
    key: Option<SpawnKey>,
    (child, clock): (Option<&ChildSpawn>, &OnceLock<DeadlineClock>),
) -> Result<TreeReceipt<ReceiptRecord>, StoreError> {
    if seq(&record.initial_event)? != 1 {
        return Err(StoreError::Constraint("initial event sequence must be one"));
    }
    let receipt = json(&record.receipt)?;
    let params_json = json(&record.params)?;
    let effective = json(&record.effective)?;
    let harness = record
        .params
        .get("harness")
        .and_then(Value::as_str)
        .ok_or(StoreError::Constraint("frozen params name no harness"))?;
    let queued_at = event_at(&record.initial_event)?;
    let created = at_ms(queued_at)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let edge = match child {
        // Ownership §6.3: the deadline clock, read inside the transaction.
        Some(child) => match check_child_spawn(&tx, child, deadline_now(clock))? {
            Ok(edge) => Some(edge),
            Err(refusal) => return Ok(TreeReceipt::Refused(refusal)),
        },
        None => None,
    };
    // Design §6.6: the session's creation ordinal, from a counter that is
    // never decremented, so no ordinal is ever reused.
    let ord: i64 = tx
        .query_row(
            "UPDATE session_ord SET next=next+1 WHERE only=1 RETURNING next",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO sessions(id,handle_hash,receipt,params,state,next_seq,created_ms,updated_ms,harness,ord,label,tree_root,parent_session,depth)
         VALUES (?1,?2,?3,?4,'active',2,?5,?5,?6,?7,?8,?9,?10,?11)",
        params![
            record.session_id.as_str(),
            &record.handle_hash[..],
            receipt,
            params_json,
            created,
            harness,
            ord,
            record.label,
            edge.as_ref().map(|edge| edge.root.as_str()),
            edge.as_ref().and_then(|edge| edge.parent_session.as_deref()),
            edge.as_ref().map_or(0, |edge| edge.depth)
        ],
    )
    .map_err(sql_error)?;
    let (prompt, prompt_blob) = prompt_columns(&record.prompt);
    tx.execute(
        "INSERT INTO turns(session_id,number,prompt,prompt_blob,effective,state,queued_at,queued_seq) VALUES (?1,1,?2,?3,?4,'queued',?5,1)",
        params![record.session_id.as_str(), prompt, prompt_blob, effective, queued_at],
    )
    .map_err(sql_error)?;
    insert_event_row(&tx, &record.session_id, 1, &record.initial_event)?;
    if let Some(key) = key {
        tx.execute(
            "INSERT INTO spawn_keys(key,session_id,identity_len,identity_sha256,receipt) VALUES (?1,?2,?3,?4,?5)",
            params![
                key.key,
                record.session_id.as_str(),
                identity_len(&key.identity)?,
                &key.identity.sha256[..],
                receipt
            ],
        )
        .map_err(sql_error)?;
    }
    // Every row is written but uncommitted: none may survive a crash here.
    #[cfg(feature = "test-failpoints")]
    crate::failpoint::hit("store.spawn.before_commit")
        .map_err(|error| StoreError::Write(error.to_string()))?;
    before_commit!("store.commit.receipt");
    commit(tx)?;
    // Committed but unacknowledged: all rows survive together.
    #[cfg(feature = "test-failpoints")]
    crate::failpoint::hit("store.spawn.after_commit")
        .map_err(|error| StoreError::Uncertain(error.to_string()))?;
    Ok(TreeReceipt::Committed(ReceiptRecord {
        receipt: record.receipt,
    }))
}

/// A prompt's `turns.prompt` and `turns.prompt_blob`: exactly one is set.
fn prompt_columns(prompt: &Prompt) -> (Option<&str>, Option<String>) {
    match prompt {
        Prompt::Inline(text) => (Some(text), None),
        Prompt::Blob(blob) => (None, Some(blob.encode())),
    }
}

fn read_spawn_key(conn: &Connection, key: &str) -> Result<Option<StoredSpawnKey>, StoreError> {
    let row: Option<(String, i64, Vec<u8>, String)> = conn
        .query_row(
            "SELECT session_id,identity_len,identity_sha256,receipt FROM spawn_keys WHERE key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|(session, len, sha256, receipt)| {
        Ok(StoredSpawnKey {
            session_id: SessionId::try_from(session.as_str())
                .map_err(|_| StoreError::CorruptEvidence)?,
            identity: stored_identity(len, &sha256)?,
            receipt: serde_json::from_str(&receipt).map_err(|_| StoreError::CorruptEvidence)?,
        })
    })
    .transpose()
}

/// A session's state, admission, latest turn number and queued turn count
/// for a resume receipt. The count names the live states, so it seeks
/// `turns_live` and never reads terminal history; the latest number is
/// the primary key's last entry.
pub(super) const RESUME_HEAD: &str = "SELECT state,admission,
        (SELECT coalesce(max(number),0) FROM turns WHERE session_id=?1),
        (SELECT count(*) FROM turns
            WHERE session_id=?1 AND state IN ('queued','running') AND state='queued')
     FROM sessions WHERE id=?1";

/// Commits a queued turn at the session's next number with its frozen
/// effective values, its `turn.queued` event and, when keyed, the `op_key`
/// result, in one transaction. Checking that the turn is the session's next
/// inside the transaction also proves that the latest turn Core inherited
/// from under admission is still the latest (C1 P5).
/// A tree session's batch carries its `guard` and is refused, with nothing
/// written, by its tree rule ([`check_tree_resume`], ownership §7.1).
fn commit_resume(
    conn: &mut Connection,
    record: &ResumeRecord,
    guard: Option<&TreeGuard>,
    clock: &OnceLock<DeadlineClock>,
) -> Result<TreeReceipt<()>, StoreError> {
    let session = &record.session_id;
    let queued_at = event_at(&record.event)?;
    let queued_seq = i64::try_from(seq(&record.event)?).map_err(|_| StoreError::CorruptEvidence)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let (state, admission, turns, queued): (String, String, u32, u32) = tx
        .query_row(RESUME_HEAD, [session.as_str()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if state == "closed" {
        return Err(StoreError::Constraint("session is closed"));
    }
    // Design §4: a closing session admits no turn; a refusal, not a failure.
    if admission == "closing" {
        return Err(StoreError::Refused("session is closing"));
    }
    // Ownership §6.3: the deadline clock, read inside the transaction.
    if let Some(refusal) = check_tree_resume(&tx, session, guard, deadline_now(clock))? {
        return Ok(TreeReceipt::Refused(refusal));
    }
    if record.turn.get() != turns + 1 {
        return Err(StoreError::Constraint("turn is not the session's next"));
    }
    if queued >= SESSION_QUEUE_LIMIT {
        return Err(StoreError::Constraint("session queue is full"));
    }
    let (prompt, prompt_blob) = prompt_columns(&record.prompt);
    tx.execute(
        "INSERT INTO turns(session_id,number,prompt,prompt_blob,effective,state,queued_at,queued_seq) VALUES (?1,?2,?3,?4,?5,'queued',?6,?7)",
        params![
            session.as_str(),
            record.turn.get(),
            prompt,
            prompt_blob,
            json(&record.effective)?,
            queued_at,
            queued_seq
        ],
    )
    .map_err(sql_error)?;
    insert_event(&tx, session, &record.event)?;
    if let Some(operation) = &record.operation {
        tx.execute(
            "INSERT INTO operations(session_id,op_key,verb,identity_len,identity_sha256,turn,result) VALUES (?1,?2,'resume',?3,?4,?5,?6)",
            params![
                session.as_str(),
                operation.op_key,
                identity_len(&operation.identity)?,
                &operation.identity.sha256[..],
                record.turn.get(),
                json(&operation.result)?
            ],
        )
        .map_err(sql_error)?;
    }
    tx.execute(
        "UPDATE sessions SET state='active' WHERE id=?1",
        [session.as_str()],
    )
    .map_err(sql_error)?;
    before_commit!("store.commit.receipt");
    commit(tx)?;
    Ok(TreeReceipt::Committed(()))
}

fn read_operation(
    conn: &Connection,
    session: &SessionId,
    op_key: &str,
) -> Result<Option<OperationRecord>, StoreError> {
    Ok(
        read_keyed_operation(conn, session, op_key)?.map(|operation| OperationRecord {
            op_key: op_key.to_owned(),
            identity: operation.identity,
            // A close still in progress has no result yet (design §4).
            result: operation.result.unwrap_or(Value::Null),
        }),
    )
}

fn read_keyed_operation(
    conn: &Connection,
    session: &SessionId,
    op_key: &str,
) -> Result<Option<KeyedOperation>, StoreError> {
    let row: Option<(String, i64, Vec<u8>, Option<String>)> = conn
        .query_row(
            "SELECT verb,identity_len,identity_sha256,result FROM operations WHERE session_id=?1 AND op_key=?2",
            params![session.as_str(), op_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|(verb, len, sha256, result)| {
        Ok(KeyedOperation {
            verb: match verb.as_str() {
                "resume" => OperationVerb::Resume,
                "close" => OperationVerb::Close,
                "steer" => OperationVerb::Steer,
                _ => return Err(StoreError::CorruptEvidence),
            },
            identity: stored_identity(len, &sha256)?,
            result: result
                .map(|result| serde_json::from_str(&result))
                .transpose()
                .map_err(|_| StoreError::CorruptEvidence)?,
        })
    })
    .transpose()
}

/// The selected columns of a session's [`SessionRoute`], for a query whose
/// row is `sessions` (decision H3): the adapter version the latest
/// `turn.started` commit persisted, else the receipt's (runtime §6), with
/// the confirmed identity its `session.opened`/`session.reopened` wrote,
/// and the frozen session parameters and capabilities as stored text.
const ROUTE_COLUMNS: &str = "harness,json_extract(receipt,'$.route'),
    coalesce(adapter_version,json_extract(receipt,'$.adapter_version')),
    vendor_session_id,transcript_hint,params,json_extract(receipt,'$.capabilities'),
    label,tree_root IS NOT NULL,(SELECT deadline_ms FROM roots WHERE roots.id=tree_root)";

/// The route identity read at `first` and the nine columns after it.
fn route_at(row: &rusqlite::Row<'_>, first: usize) -> rusqlite::Result<SessionRoute> {
    Ok(SessionRoute {
        harness: row.get(first)?,
        route: row.get(first + 1)?,
        adapter_version: row.get(first + 2)?,
        vendor_session_id: row.get(first + 3)?,
        transcript: row.get(first + 4)?,
        params: row.get(first + 5)?,
        capabilities: row.get(first + 6)?,
        label: row.get(first + 7)?,
        in_tree: row.get(first + 8)?,
        tree_deadline_ms: row.get(first + 9)?,
    })
}

/// A session's snapshot row: state, admission, turns, queued turns,
/// latest effective, `cwd` and route identity. The queued count seeks
/// `turns_live`, as [`RESUME_HEAD`]'s does.
pub(super) fn snapshot_sql() -> String {
    format!(
        "SELECT state,admission,
            (SELECT coalesce(max(number),0) FROM turns WHERE session_id=?1),
            (SELECT count(*) FROM turns
                WHERE session_id=?1 AND state IN ('queued','running') AND state='queued'),
            (SELECT effective FROM turns WHERE session_id=?1 ORDER BY number DESC LIMIT 1),
            json_extract(params,'$.cwd'),{ROUTE_COLUMNS}
         FROM sessions WHERE id=?1"
    )
}

fn read_snapshot(
    conn: &Connection,
    session: &SessionId,
) -> Result<Option<SessionSnapshot>, StoreError> {
    /// State, admission, turns, queued turns, latest effective, `cwd`,
    /// route identity.
    type Row = (
        String,
        String,
        u32,
        u32,
        Option<String>,
        Option<String>,
        SessionRoute,
    );
    let row: Option<Row> = conn
        .query_row(&snapshot_sql(), [session.as_str()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                route_at(row, 6)?,
            ))
        })
        .optional()
        .map_err(sql_error)?;
    row.map(|(state, admission, turns, queued, latest, cwd, route)| {
        Ok(SessionSnapshot {
            closed: state == "closed",
            closing: admission == "closing",
            turns,
            queued,
            cwd,
            route,
            latest_effective: latest
                .map(|value| serde_json::from_str(&value))
                .transpose()
                .map_err(|_| StoreError::CorruptEvidence)?,
        })
    })
    .transpose()
}

/// One page of durable `queued` turns in `(session, turn)` order after the
/// turn (?1, ?2): a range of `turns_live`, so neither terminal history nor
/// the live turns before the cursor are read. With no cursor, ?1 is null
/// and the range starts before every session id.
pub(super) const QUEUED_PAGE: &str = "SELECT session_id,number FROM turns
     WHERE state IN ('queued','running') AND state='queued'
       AND (session_id,number)>(coalesce(?1,''),?2)
     ORDER BY session_id,number LIMIT ?3";

/// One page of durable `queued` turns in `(session, turn)` order after `after`.
fn read_queued_turns(
    conn: &Connection,
    after: Option<&(SessionId, TurnNumber)>,
    limit: u32,
) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
    let (session, number) = after.map_or((None, 0), |(session, turn)| {
        (Some(session.as_str()), turn.get())
    });
    let mut query = conn.prepare_cached(QUEUED_PAGE).map_err(sql_error)?;
    let rows = query
        .query_map(params![session, number, limit], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })
        .map_err(sql_error)?;
    let mut turns = Vec::new();
    for row in rows {
        let (session, number) = row.map_err(sql_error)?;
        turns.push((
            SessionId::try_from(session.as_str()).map_err(|_| StoreError::CorruptEvidence)?,
            TurnNumber::try_from(number).map_err(|_| StoreError::CorruptEvidence)?,
        ));
    }
    Ok(turns)
}

fn read_queued_turn(
    conn: &Connection,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Option<QueuedTurn>, StoreError> {
    /// Prompt, prompt blob, effective values, `queued_at`, `queued_seq`,
    /// the session's frozen `cwd` and route identity.
    type Row = (
        Option<String>,
        Option<String>,
        String,
        Option<String>,
        i64,
        Option<String>,
        SessionRoute,
    );
    let row: Option<Row> = conn
        .query_row(
            &format!(
                "SELECT t.prompt,t.prompt_blob,t.effective,t.queued_at,t.queued_seq,
                        json_extract(s.params,'$.cwd'),{ROUTE_COLUMNS}
                 FROM turns t JOIN sessions s ON s.id=t.session_id
                 WHERE t.session_id=?1 AND t.number=?2 AND t.state='queued'"
            ),
            params![session.as_str(), turn.get()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    route_at(row, 6)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    row.map(
        |(prompt, blob, effective, queued_at, queued_seq, cwd, route)| {
            let prompt = match (prompt, blob) {
                (Some(text), None) => Prompt::Inline(text),
                (None, Some(blob)) => Prompt::Blob(BlobRef::decode(&blob)?),
                _ => return Err(StoreError::CorruptEvidence),
            };
            Ok(QueuedTurn {
                prompt,
                cwd,
                effective: serde_json::from_str(&effective)
                    .map_err(|_| StoreError::CorruptEvidence)?,
                queued_at: queued_at.ok_or(StoreError::CorruptEvidence)?,
                queued_seq: u64::try_from(queued_seq).map_err(|_| StoreError::CorruptEvidence)?,
                route,
            })
        },
    )
    .transpose()
}

fn read_predecessors(
    conn: &Connection,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Predecessors, StoreError> {
    let unresolved: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM turns WHERE session_id=?1 AND number<?2 AND state IN ('queued','running'))",
            params![session.as_str(), turn.get()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let latest: Option<u32> = conn
        .query_row(
            "SELECT number FROM turns WHERE session_id=?1 AND number<?2 AND submitted_at IS NOT NULL ORDER BY number DESC LIMIT 1",
            params![session.as_str(), turn.get()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let last_submitted = match latest {
        Some(number) => read_terminal_facts(
            conn,
            session,
            TurnNumber::try_from(number).map_err(|_| StoreError::CorruptEvidence)?,
        )?,
        None => None,
    };
    Ok(Predecessors {
        unresolved,
        last_submitted,
    })
}

fn read_next_seq(conn: &Connection, session: &SessionId) -> Result<Option<u64>, StoreError> {
    let next: Option<i64> = conn
        .query_row(
            "SELECT next_seq FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    next.map(|next| u64::try_from(next).map_err(|_| StoreError::CorruptEvidence))
        .transpose()
}

/// Commits submission intent with `turn.submitted`, after the submission
/// gate (ownership §3.8, §6.3) on the deadline clock, read inside the
/// transaction: a gated turn stays `queued` and nothing is written.
fn commit_submission(
    conn: &mut Connection,
    record: &SubmissionRecord,
    clock: &OnceLock<DeadlineClock>,
) -> Result<Submitted, StoreError> {
    let session = &record.session_id;
    let at = event_at(&record.event)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    // Ownership §3.8, §6.3, §7.1: the one submission gate, under the single
    // writer, so an intent committed first refuses this turn; dropping `tx`
    // rolls back, with nothing written.
    if let Some(gate) = submission_gate(&tx, session, deadline_now(clock))? {
        return Ok(Submitted::Gated(gate));
    }
    // Design §7.1: the turn's evidence folder, relative to the State
    // directory, commits with `turn.submitted`.
    let changed = tx
        .execute(
            "UPDATE turns SET state='running',submitted_at=?3,evidence_dir=?4 WHERE session_id=?1 AND number=?2 AND state='queued'",
            params![
                session.as_str(),
                record.turn.get(),
                at,
                EvidenceRoot::relative(session, record.turn)
            ],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint("turn is not queued"));
    }
    insert_event(&tx, session, &record.event)?;
    before_commit!("store.commit.submission");
    commit(tx)?;
    Ok(Submitted::Committed)
}

fn commit_acceptance(conn: &mut Connection, record: &AcceptanceRecord) -> Result<(), StoreError> {
    let session = &record.session_id;
    let turn = record.turn;
    let correlation = record.correlation.as_str();
    let at = event_at(&record.event)?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let existing: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT state,correlation FROM turns WHERE session_id=?1 AND number=?2",
            params![session.as_str(), turn.get()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let Some((state, recorded_correlation)) = existing else {
        return Err(StoreError::Constraint("turn does not exist"));
    };
    if recorded_correlation.as_deref() == Some(correlation) {
        return Ok(());
    }
    if state != "running" || recorded_correlation.is_some() {
        return Err(StoreError::Constraint(
            "acceptance phase or correlation mismatch",
        ));
    }
    // The vendor correlation and accepted_at stay as internal C2 evidence; the
    // public event is Core's canonical one. The instance running the turn
    // is recorded with it (C2 §4 `turn.accepted`, C1 §3.7).
    let (vendor_version, version_status) =
        record.instance.as_ref().map_or((None, None), |instance| {
            (
                instance.vendor_version.as_deref(),
                Some(if instance.tested {
                    "tested"
                } else {
                    "untested"
                }),
            )
        });
    tx.execute(
        "UPDATE turns SET correlation=?3,accepted_at=?4,vendor_version=?5,version_status=?6
         WHERE session_id=?1 AND number=?2",
        params![
            session.as_str(),
            turn.get(),
            correlation,
            at,
            vendor_version,
            version_status
        ],
    )
    .map_err(sql_error)?;
    // C1 §3.3: the turn.started commit advances the session's recorded
    // adapter version to the running adapter's (decision H3).
    if let Some(version) = record.adapter_version.as_deref() {
        tx.execute(
            "UPDATE sessions SET adapter_version=?2 WHERE id=?1",
            params![session.as_str(), version],
        )
        .map_err(sql_error)?;
    }
    insert_event(&tx, session, &record.event)?;
    // Test builds: SQLite reports corruption on the acceptance write itself,
    // after its prerequisite read (design §7.1); the transaction rolls back.
    #[cfg(feature = "test-failpoints")]
    crate::failpoint::hit("store.commit.corrupt.acceptance")
        .map_err(|error| StoreError::Corrupt(error.to_string()))?;
    before_commit!("store.commit.event");
    commit(tx)
}

fn event_at(event: &Value) -> Result<&str, StoreError> {
    event
        .get("at")
        .and_then(Value::as_str)
        .ok_or(StoreError::Constraint("event time missing"))
}

/// Appends one event at the session's dense next sequence inside `tx`.
fn insert_event(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    event: &Value,
) -> Result<(), StoreError> {
    let next: i64 = tx
        .query_row(
            "SELECT next_seq FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let next = u64::try_from(next).map_err(|_| StoreError::CorruptEvidence)?;
    if seq(event)? != next {
        return Err(StoreError::Constraint("event sequence is not the next one"));
    }
    insert_event_row(tx, session, next, event)?;
    tx.execute(
        "UPDATE sessions SET next_seq=next_seq+1 WHERE id=?1",
        [session.as_str()],
    )
    .map_err(sql_error)?;
    Ok(())
}

/// Writes event `seq` with its v6 `turn` and `type` columns, both from the
/// event document, and moves the session's `updated_ms` to the event's time
/// (design §6.6). Events are written in sequence order, so a transaction
/// leaves `updated_ms` at the time of its highest-`seq` event.
fn insert_event_row(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    seq: u64,
    event: &Value,
) -> Result<(), StoreError> {
    let kind = event
        .get("type")
        .and_then(Value::as_str)
        .ok_or(StoreError::Constraint("event type missing"))?;
    let turn = match event.get("turn") {
        None | Some(Value::Null) => None,
        Some(turn) => Some(
            turn.as_u64()
                .and_then(|turn| u32::try_from(turn).ok())
                .ok_or(StoreError::Constraint("event turn invalid"))?,
        ),
    };
    let at = at_ms(event_at(event)?)?;
    let seq = i64::try_from(seq).map_err(|_| StoreError::Constraint("event sequence too large"))?;
    tx.execute(
        "INSERT INTO events(session_id,seq,turn,type,event) VALUES (?1,?2,?3,?4,?5)",
        params![session.as_str(), seq, turn, kind, json(event)?],
    )
    .map_err(sql_error)?;
    tx.execute(
        "UPDATE sessions SET updated_ms=?2 WHERE id=?1",
        params![session.as_str(), at],
    )
    .map_err(sql_error)?;
    Ok(())
}

fn commit_event(conn: &mut Connection, record: &EventRecord) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let state: Option<String> = tx
        .query_row(
            "SELECT state FROM turns WHERE session_id=?1 AND number=?2",
            params![record.session_id.as_str(), record.turn.get()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    if state.as_deref() != Some("running") {
        return Err(StoreError::Constraint("turn is not running"));
    }
    insert_event(&tx, &record.session_id, &record.event)?;
    if let Some(steer) = &record.steer {
        record_steer_outcome(&tx, &record.session_id, steer)?;
    }
    before_commit!("store.commit.event");
    commit(tx)
}

/// Commits a session-level event at the session's next sequence, with a
/// confirmed identity's columns when it carries one, unless the session is
/// closed (C2 §2, decision H3 as narrowed).
fn commit_session_event(
    conn: &mut Connection,
    record: &SessionEventRecord,
) -> Result<(), StoreError> {
    let session = &record.session_id;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let state: String = tx
        .query_row(
            "SELECT state FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if state == "closed" {
        return Err(StoreError::Refused("session is closed"));
    }
    if let Some(event) = &record.event {
        insert_event(&tx, session, event)?;
    }
    if let Some(steer) = &record.steer {
        record_steer_outcome(&tx, session, steer)?;
    }
    if let Some(identity) = &record.identity {
        tx.execute(
            "UPDATE sessions SET vendor_session_id=?2,transcript_hint=?3 WHERE id=?1",
            params![
                session.as_str(),
                identity.vendor_session_id,
                identity.transcript
            ],
        )
        .map_err(sql_error)?;
    }
    before_commit!("store.commit.session_event");
    commit(tx)
}

/// Commits completed step rows of a turn that is still running (design
/// §3.2); a terminal turn takes none.
fn commit_steps(conn: &mut Connection, record: &StepsRecord) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    if turn_state(&tx, &record.session_id, record.turn)?.as_deref() != Some("running") {
        return Err(StoreError::Constraint("turn is not running"));
    }
    insert_steps(&tx, &record.session_id, record.turn, &record.rows)?;
    commit(tx)
}

/// Inserts step rows of `turn` (design §3.1).
fn insert_steps(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    turn: TurnNumber,
    rows: &[StepRow],
) -> Result<(), StoreError> {
    let mut insert = tx
        .prepare_cached(
            "INSERT INTO steps(session_id,turn,step,started_ms,ended_ms,tokens) VALUES (?1,?2,?3,?4,?5,?6)",
        )
        .map_err(sql_error)?;
    for row in rows {
        let tokens = row
            .tokens
            .map(i64::try_from)
            .transpose()
            .map_err(|_| StoreError::Constraint("step tokens too large"))?;
        insert
            .execute(params![
                session.as_str(),
                turn.get(),
                row.step,
                row.started_ms,
                row.ended_ms,
                tokens
            ])
            .map_err(sql_error)?;
    }
    Ok(())
}

/// Commits `session.closed` alone once every turn of the session has a
/// terminal, and marks the session closed. A session already closed or
/// holding a queued or running turn commits nothing and reports the close as
/// not written; that is not a Store failure.
fn commit_session_closed(
    conn: &mut Connection,
    session: &SessionId,
    closed: &Value,
) -> Result<bool, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let open: bool = tx
        .query_row(
            "SELECT state!='closed' FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if !open || unfinished_turns(&tx, session)? {
        return Ok(false);
    }
    insert_event(&tx, session, closed)?;
    tx.execute(
        "UPDATE sessions SET state='closed' WHERE id=?1",
        [session.as_str()],
    )
    .map_err(sql_error)?;
    before_commit!("store.commit.session_closed");
    commit(tx)?;
    Ok(true)
}

/// Commits the terminal and, when `closed` is given, the session's
/// `session.closed` event after it, in the same transaction. `extras` adds
/// the turn's `cancel_cause` (design §10).
fn commit_terminal(
    conn: &mut Connection,
    record: &TerminalRecord,
    extras: &TerminalExtras,
    closed: Option<&Value>,
) -> Result<bool, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    // A queued turn can only be cancelled: that is `store.commit.cancel`.
    #[cfg(feature = "test-failpoints")]
    let queued = turn_state(&tx, &record.session_id, record.turn)?.as_deref() == Some("queued");
    let closed = insert_terminal(&tx, record, extras, closed)?;
    // Test builds: SQLite reports corruption on the terminal write itself
    // (design §7.1); the transaction rolls back.
    #[cfg(feature = "test-failpoints")]
    crate::failpoint::hit("store.commit.corrupt.terminal")
        .map_err(|error| StoreError::Corrupt(error.to_string()))?;
    before_commit!(if queued {
        "store.commit.cancel"
    } else {
        "store.commit.terminal"
    });
    commit(tx)?;
    Ok(closed)
}

/// Commits a tree turn's expiry `queued → failed(deadline_tree)` with its
/// `turn.ended` and notice (ownership §6.3), unless a durable stop intent
/// holds it ([`expiry_stop`]): then nothing is written and the outcome is
/// [`TreeExpiry::Stopped`] with that stop. Only a turn never submitted, of a tree whose
/// deadline has passed on the deadline clock, expires, and only to
/// `failed(deadline_tree)`.
fn commit_tree_expiry(
    conn: &mut Connection,
    record: &TerminalRecord,
    clock: &OnceLock<DeadlineClock>,
) -> Result<TreeExpiry, StoreError> {
    if record.envelope.get("state").and_then(Value::as_str) != Some("failed")
        || record.envelope["failure"]["class"].as_str() != Some("deadline_tree")
    {
        return Err(StoreError::Constraint(
            "an expired turn ends failed(deadline_tree)",
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    if let Some(stop) = expiry_stop(&tx, &record.session_id)? {
        return Ok(TreeExpiry::Stopped(stop));
    }
    let deadline = tree_deadline(&tx, &record.session_id)?
        .ok_or(StoreError::Constraint("the session's tree has no deadline"))?;
    if deadline_now(clock) < deadline {
        return Err(StoreError::Constraint("the tree's deadline has not passed"));
    }
    let ended_seq = i64::try_from(seq(&record.event)?)
        .map_err(|_| StoreError::Constraint("event sequence too large"))?;
    let changed = tx
        .execute(
            "UPDATE turns SET state='failed',envelope=?3,ended_seq=?4
             WHERE session_id=?1 AND number=?2 AND state='queued' AND submitted_at IS NULL",
            params![
                record.session_id.as_str(),
                record.turn.get(),
                json(&record.envelope)?,
                ended_seq
            ],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint("turn is not queued"));
    }
    insert_event(&tx, &record.session_id, &record.event)?;
    append_notice(
        &tx,
        (&record.session_id, record.turn),
        envelope_revision(&record.envelope)?,
        record.notice.as_ref(),
        event_at(&record.event)?,
    )?;
    update_session_state(&tx, &record.session_id, false)?;
    before_commit!("store.commit.tree_expiry");
    commit(tx)?;
    Ok(TreeExpiry::Committed)
}

fn turn_state(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Option<String>, StoreError> {
    tx.query_row(
        "SELECT state FROM turns WHERE session_id=?1 AND number=?2",
        params![session.as_str(), turn.get()],
        |row| row.get(0),
    )
    .optional()
    .map_err(sql_error)
}

/// Writes one terminal inside `tx`: the turn's state, envelope,
/// `cancel_cause` and `ended_seq` (the sequence of its `turn.ended`, design
/// §6.6), `turn.ended` and, with `closed`, `session.closed` when no other
/// turn of the session is queued or running. Returns whether the close was
/// written.
fn insert_terminal(
    tx: &rusqlite::Transaction<'_>,
    record: &TerminalRecord,
    extras: &TerminalExtras,
    closed: Option<&Value>,
) -> Result<bool, StoreError> {
    let state = record
        .envelope
        .get("state")
        .and_then(Value::as_str)
        .ok_or(StoreError::Constraint("terminal state missing"))?;
    if !matches!(state, "completed" | "failed" | "cancelled" | "unknown") {
        return Err(StoreError::Constraint("terminal state invalid"));
    }
    let envelope = json(&record.envelope)?;
    let ended_seq = i64::try_from(seq(&record.event)?)
        .map_err(|_| StoreError::Constraint("event sequence too large"))?;
    let changed = tx
        .execute(
            "UPDATE turns SET state=?3,envelope=?4,cancel_cause=?5,ended_seq=?6 WHERE session_id=?1 AND number=?2 AND (?3!='completed' OR correlation IS NOT NULL) AND (state='running' OR (state='queued' AND ?3='cancelled'))",
            params![
                record.session_id.as_str(),
                record.turn.get(),
                state,
                envelope,
                extras.cancel_cause.map(CancelCause::as_str),
                ended_seq
            ],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint("turn is not running"));
    }
    insert_event(tx, &record.session_id, &record.event)?;
    append_notice(
        tx,
        (&record.session_id, record.turn),
        envelope_revision(&record.envelope)?,
        record.notice.as_ref(),
        event_at(&record.event)?,
    )?;
    insert_steps(tx, &record.session_id, record.turn, &record.steps)?;
    // Runtime §6 `server_turns`: a turn whose cleanup is known quiescent
    // releases its link with its terminal; otherwise the link stays, read
    // by the close and status cleanup predicate.
    if record.link_released {
        tx.execute(
            "DELETE FROM server_turns WHERE session_id=?1 AND turn=?2",
            params![record.session_id.as_str(), record.turn.get()],
        )
        .map_err(sql_error)?;
    }
    // `session.closed` only when no other turn of the session is queued or
    // running (this turn is already terminal); otherwise the terminal commits
    // alone and the close is reported as not written.
    let closed = match closed {
        Some(closed) => {
            if unfinished_turns(tx, &record.session_id)? {
                false
            } else {
                insert_event(tx, &record.session_id, closed)?;
                // Design §10 [r3.6]: the rider seam fails the combined
                // transaction after the terminal and the close are inserted,
                // before `COMMIT`; a terminal committing alone never reaches it.
                before_commit!("store.commit.rider");
                true
            }
        }
        None => false,
    };
    // C1 §7.1: a session with queued or running work stays active; closed is final.
    update_session_state(tx, &record.session_id, closed)?;
    Ok(closed)
}

/// Commits the guarded revision batch of an `unknown` turn (C1 §7.6,
/// [`RevisionRecord`]): the turn's state and envelope are replaced and
/// `turn.revised` appended, only while the turn is `unknown` with an
/// envelope naming no vendor stop reason (its end retained no terminal)
/// and holding the revision before the new envelope's, and its session is
/// not closed. A guard that does not hold is `Refused`. Any revision needs
/// the turn's acceptance correlation: its late terminal is attributed only
/// through the vendor turn recorded there (C1 §7.6). The turn's
/// `cancel_cause` is kept.
fn commit_revision(conn: &mut Connection, record: &RevisionRecord) -> Result<(), StoreError> {
    let state = record
        .envelope
        .get("state")
        .and_then(Value::as_str)
        .ok_or(StoreError::Constraint("revised state missing"))?;
    if !matches!(state, "completed" | "failed" | "cancelled") {
        return Err(StoreError::Constraint("revised state invalid"));
    }
    let revision = record
        .envelope
        .get("revision")
        .and_then(Value::as_u64)
        .filter(|revision| *revision >= 1)
        .and_then(|revision| i64::try_from(revision).ok())
        .ok_or(StoreError::Constraint("revision invalid"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let session = tx
        .query_row(
            "SELECT state FROM sessions WHERE id=?1",
            [record.session_id.as_str()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if session == "closed" {
        return Err(StoreError::Refused("session is closed"));
    }
    let changed = tx
        .execute(
            "UPDATE turns SET state=?3,envelope=?4 WHERE session_id=?1 AND number=?2
               AND state='unknown' AND json_extract(envelope,'$.vendor_stop_reason') IS NULL
               AND coalesce(json_extract(envelope,'$.revision'),0)=?5-1
               AND correlation IS NOT NULL",
            params![
                record.session_id.as_str(),
                record.turn.get(),
                state,
                json(&record.envelope)?,
                revision
            ],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Refused("turn is not revisable"));
    }
    insert_event(&tx, &record.session_id, &record.event)?;
    append_notice(
        &tx,
        (&record.session_id, record.turn),
        u32::try_from(revision).map_err(|_| StoreError::Constraint("revision invalid"))?,
        record.notice.as_ref(),
        event_at(&record.event)?,
    )?;
    before_commit!("store.commit.revision");
    commit(tx)
}

/// A terminal envelope's `revision` (C1 §7.6): 0 when it names none.
fn envelope_revision(envelope: &Value) -> Result<u32, StoreError> {
    match envelope.get("revision") {
        None | Some(Value::Null) => Ok(0),
        Some(revision) => revision
            .as_u64()
            .and_then(|revision| u32::try_from(revision).ok())
            .ok_or(StoreError::Constraint("terminal revision invalid")),
    }
}

/// Recomputes a session's state after a terminal; `closed` makes it final.
fn update_session_state(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    closed: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE sessions SET state=CASE
            WHEN ?2 OR state='closed' THEN 'closed'
            WHEN EXISTS(SELECT 1 FROM turns WHERE session_id=?1 AND state IN ('queued','running')) THEN 'active'
            ELSE 'idle' END WHERE id=?1",
        params![session.as_str(), closed],
    )
    .map_err(sql_error)?;
    Ok(())
}

/// Design §4 step 6: the `closing` gate and a keyed close's intent row. A
/// closed session is refused; one with open children (ownership §3.4)
/// writes nothing; a session already closing only gains the row.
fn commit_closing(
    conn: &mut Connection,
    record: &ClosingRecord,
) -> Result<ClosingOutcome, StoreError> {
    let session = &record.session_id;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let state: String = tx
        .query_row(
            "SELECT state FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if state == "closed" {
        return Err(StoreError::Refused("session is closed"));
    }
    let children = open_children(&tx, session)?;
    if children > 0 {
        return Ok(ClosingOutcome::ChildrenOpen(children));
    }
    tx.execute(
        "UPDATE sessions SET admission='closing' WHERE id=?1",
        [session.as_str()],
    )
    .map_err(sql_error)?;
    if let Some(operation) = &record.operation {
        tx.execute(
            "INSERT INTO operations(session_id,op_key,verb,identity_len,identity_sha256,turn,result) VALUES (?1,?2,'close',?3,?4,NULL,NULL)",
            params![
                session.as_str(),
                operation.op_key,
                identity_len(&operation.identity)?,
                &operation.identity.sha256[..]
            ],
        )
        .map_err(sql_error)?;
    }
    before_commit!("store.commit.closing");
    commit(tx)?;
    Ok(ClosingOutcome::Closing)
}

/// Design §4 dispatcher step 5: `Closed` with the close result derived in
/// the transaction. Refused while a turn of the session is unfinished.
fn commit_closed(
    conn: &mut Connection,
    record: &ClosedRecord,
) -> Result<ClosedOutcome, StoreError> {
    let session = &record.session_id;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let (state, admission): (String, String) = tx
        .query_row(
            "SELECT state,admission FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if state == "closed" {
        return Err(StoreError::Refused("session is closed"));
    }
    if admission != "closing" {
        return Err(StoreError::Refused("session is not closing"));
    }
    if unfinished_turns(&tx, session)? {
        return Ok(ClosedOutcome::Unfinished);
    }
    insert_event(&tx, session, &record.event)?;
    let result = derive_close_result(&tx, session)?;
    let encoded = json(&result)?;
    tx.execute(
        "UPDATE sessions SET state='closed',close_result=?2 WHERE id=?1",
        params![session.as_str(), encoded],
    )
    .map_err(sql_error)?;
    if let Some(operation) = &record.operation {
        // The intent row `Closing` wrote, or a new one for a key first seen
        // on a session already closing.
        let len = identity_len(&operation.identity)?;
        let sha256 = &operation.identity.sha256[..];
        let completed = tx
            .execute(
                "UPDATE operations SET result=?5 WHERE session_id=?1 AND op_key=?2 AND verb='close' AND identity_len=?3 AND identity_sha256=?4 AND result IS NULL",
                params![session.as_str(), operation.op_key, len, sha256, encoded],
            )
            .map_err(sql_error)?;
        if completed == 0 {
            tx.execute(
                "INSERT INTO operations(session_id,op_key,verb,identity_len,identity_sha256,turn,result) VALUES (?1,?2,'close',?3,?4,NULL,?5)",
                params![session.as_str(), operation.op_key, len, sha256, encoded],
            )
            .map_err(sql_error)?;
        }
    }
    before_commit!("store.commit.closed");
    commit(tx)?;
    Ok(ClosedOutcome::Closed(result))
}

/// C1 §3.6 close result from durable rows only [r1.6, r1.8]: the turns a
/// close cancelled, in turn order (state `cancelled` with cause `close`:
/// a close-stopped `unknown` turn counts once revised to `cancelled`), and
/// `quiescent` cleanup only when [`session_cleanup_uncertain`] is false;
/// `leftovers` always present, null; the session's mailbox cursor and its
/// open children (ownership §3.4: non-zero only after a forced daemon
/// stop, §8.6).
fn derive_close_result(conn: &Connection, session: &SessionId) -> Result<Value, StoreError> {
    let mut query = conn
        .prepare_cached(
            "SELECT number FROM turns WHERE session_id=?1 AND state='cancelled' AND cancel_cause='close' ORDER BY number",
        )
        .map_err(sql_error)?;
    let cancelled = query
        .query_map([session.as_str()], |row| row.get::<_, u32>(0))
        .map_err(sql_error)?
        .map(|number| {
            number
                .map(|number| Value::String(format!("{}/{number}", session.as_str())))
                .map_err(sql_error)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let unproven = session_cleanup_uncertain(conn, session.as_str())?;
    let mut result = serde_json::json!({
        "session_id": session.as_str(),
        "state": "closed",
        "cancelled_turns": cancelled,
        "cleanup": if unproven { "uncertain" } else { "quiescent" },
        // No close here reports a stopped server yet (via-jm4.28).
        "leftovers": Value::Null,
    });
    add_ownership_members(conn, session, &mut result)?;
    Ok(result)
}

/// Adds the close result's ownership members (ownership §3.4), read now,
/// where `result` lacks them: the session's mailbox cursor and its open
/// children. A result cached before O3 has neither.
fn add_ownership_members(
    conn: &Connection,
    session: &SessionId,
    result: &mut Value,
) -> Result<(), StoreError> {
    let Some(members) = result.as_object_mut() else {
        return Err(StoreError::CorruptEvidence);
    };
    if !members.contains_key("mailbox") {
        let mail = session_mail(conn, session)?;
        members.insert(
            "mailbox".to_owned(),
            serde_json::json!({
                "head": mail.head,
                "acked_through": mail.acked_through,
                "pending": mail.head - mail.acked_through,
            }),
        );
    }
    if !members.contains_key("open_children") {
        members.insert(
            "open_children".to_owned(),
            Value::from(open_children(conn, session)?),
        );
    }
    Ok(())
}

/// A closed session's close result: the cached one, with the ownership
/// members added now where it was stored without them (before O3); else,
/// after a forced close, derived now. Keyed replays read
/// `operations.result`, never this.
fn read_close_result(conn: &Connection, session: &SessionId) -> Result<Option<Value>, StoreError> {
    let row: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT state,close_result FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    match row {
        Some((state, Some(result))) if state == "closed" => {
            let mut result: Value =
                serde_json::from_str(&result).map_err(|_| StoreError::CorruptEvidence)?;
            add_ownership_members(conn, session, &mut result)?;
            Ok(Some(result))
        }
        Some((state, None)) if state == "closed" => derive_close_result(conn, session).map(Some),
        Some(_) | None => Ok(None),
    }
}

fn read_closing_sessions(
    conn: &Connection,
    after: Option<&SessionId>,
    limit: u32,
) -> Result<Vec<SessionId>, StoreError> {
    let mut query = conn
        .prepare_cached(
            "SELECT id FROM sessions WHERE admission='closing' AND state!='closed'
             AND (?1 IS NULL OR id>?1) ORDER BY id LIMIT ?2",
        )
        .map_err(sql_error)?;
    let rows = query
        .query_map(params![after.map(SessionId::as_str), limit], |row| {
            row.get::<_, String>(0)
        })
        .map_err(sql_error)?;
    rows.map(|row| {
        let id = row.map_err(sql_error)?;
        SessionId::try_from(id.as_str()).map_err(|_| StoreError::CorruptEvidence)
    })
    .collect()
}

/// Design §7.2 row 2 and §7.3: `queued → running → failed` in one
/// transaction, with `turn.submitted` and `turn.ended`.
fn commit_submit_failed(
    conn: &mut Connection,
    record: &SubmitFailedRecord,
) -> Result<(), StoreError> {
    let session = &record.session_id;
    let at = event_at(&record.submitted)?;
    if record.envelope.get("state").and_then(Value::as_str) != Some("failed") {
        return Err(StoreError::Constraint("a failed submission ends failed"));
    }
    let envelope = json(&record.envelope)?;
    let ended_seq = i64::try_from(seq(&record.ended)?)
        .map_err(|_| StoreError::Constraint("event sequence too large"))?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    // No agent I/O, so no evidence folder: `evidence_dir` stays NULL.
    let changed = tx
        .execute(
            "UPDATE turns SET state='failed',submitted_at=?3,envelope=?4,ended_seq=?5 WHERE session_id=?1 AND number=?2 AND state='queued'",
            params![session.as_str(), record.turn.get(), at, envelope, ended_seq],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint("turn is not queued"));
    }
    insert_event(&tx, session, &record.submitted)?;
    insert_event(&tx, session, &record.ended)?;
    append_notice(
        &tx,
        (session, record.turn),
        envelope_revision(&record.envelope)?,
        record.notice.as_ref(),
        event_at(&record.ended)?,
    )?;
    update_session_state(&tx, session, false)?;
    before_commit!("store.commit.terminal");
    commit(tx)
}

/// Design §7.4: one running turn's terminal, then its session's queued
/// cancellations, in one transaction and within the event bound.
fn commit_failure_resolution(
    conn: &mut Connection,
    record: &FailureResolutionRecord,
) -> Result<(), StoreError> {
    let session = &record.terminal.session_id;
    if record.cancellations.len() > FAILURE_BATCH_CANCELLATIONS {
        return Err(StoreError::Constraint(
            "a failure batch carries at most 8 cancellations",
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    // Both checks read the durable turns before any write: a refused batch
    // writes nothing and never leaves queued work behind.
    if turn_state(&tx, session, record.terminal.turn)?.as_deref() != Some("running") {
        return Err(StoreError::Refused(
            "a failure batch resolves a running turn",
        ));
    }
    let mut cancelled: Vec<u32> = record
        .cancellations
        .iter()
        .map(|cancellation| cancellation.turn.get())
        .collect();
    cancelled.sort_unstable();
    if record
        .cancellations
        .iter()
        .any(|cancellation| cancellation.session_id != *session)
        || cancelled != queued_turn_numbers(&tx, session)?
    {
        return Err(StoreError::Refused(
            "a failure batch cancels exactly its session's queued turns",
        ));
    }
    insert_terminal(&tx, &record.terminal, &TerminalExtras::default(), None)?;
    for cancellation in &record.cancellations {
        if cancellation.envelope.get("state").and_then(Value::as_str) != Some("cancelled") {
            return Err(StoreError::Constraint(
                "a failure batch cancels only its session's queued turns",
            ));
        }
        insert_terminal(&tx, cancellation, &TerminalExtras::default(), None)?;
    }
    before_commit!("store.commit.terminal");
    commit(tx)
}

/// The session's queued turn numbers, ascending, through `turns_live`.
pub(super) const QUEUED_NUMBERS: &str = "SELECT number FROM turns
     WHERE session_id=?1 AND state IN ('queued','running') AND state='queued' ORDER BY number";

/// The session's queued turn numbers, ascending.
fn queued_turn_numbers(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
) -> Result<Vec<u32>, StoreError> {
    let mut statement = tx.prepare_cached(QUEUED_NUMBERS).map_err(sql_error)?;
    statement
        .query_map([session.as_str()], |row| row.get(0))
        .map_err(sql_error)?
        .collect::<Result<Vec<u32>, _>>()
        .map_err(sql_error)
}

/// Whether any turn of the session is queued or running.
fn unfinished_turns(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
) -> Result<bool, StoreError> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM turns WHERE session_id=?1 AND state IN ('queued','running'))",
        [session.as_str()],
        |row| row.get(0),
    )
    .map_err(sql_error)
}

/// The stored envelope text, checked as one JSON value without building
/// it (design §6.7 `result_text`); anything else is corrupt evidence.
fn read_result_text(
    conn: &Connection,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Option<Box<serde_json::value::RawValue>>, StoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT envelope FROM turns WHERE session_id=?1 AND number=?2",
            params![session.as_str(), turn.get()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .flatten();
    raw.map(|text| {
        serde_json::value::RawValue::from_string(text).map_err(|_| StoreError::CorruptEvidence)
    })
    .transpose()
}

/// A committed terminal's state and `cancel`, extracted by SQLite from the
/// stored envelope (design §6.7): no value is built from it.
pub(super) fn read_terminal_facts(
    conn: &Connection,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Option<TerminalFacts>, StoreError> {
    /// State, the type of `cancel`, and its four members.
    type Row = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT json_extract(envelope,'$.state'),json_type(envelope,'$.cancel'),
                json_extract(envelope,'$.cancel.outcome'),json_extract(envelope,'$.cancel.cleanup'),
                json_extract(envelope,'$.cancel.requested_at'),json_extract(envelope,'$.cancel.settled_at')
             FROM turns WHERE session_id=?1 AND number=?2 AND envelope IS NOT NULL",
            params![session.as_str(), turn.get()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    let Some((state, kind, outcome, cleanup, requested_at, settled_at)) = row else {
        return Ok(None);
    };
    let cancel = match kind.as_deref() {
        None | Some("null") => None,
        Some("object") => Some(TerminalCancel {
            outcome: outcome.ok_or(StoreError::CorruptEvidence)?,
            cleanup: cleanup.ok_or(StoreError::CorruptEvidence)?,
            requested_at: requested_at.ok_or(StoreError::CorruptEvidence)?,
            settled_at: settled_at.ok_or(StoreError::CorruptEvidence)?,
        }),
        Some(_) => return Err(StoreError::CorruptEvidence),
    };
    Ok(Some(TerminalFacts {
        state: state.ok_or(StoreError::CorruptEvidence)?,
        cancel,
    }))
}

/// Reads `turn` when a late vendor terminal may revise it (C1 §7.6):
/// `unknown`, its envelope naming no vendor stop reason; `None` otherwise.
fn read_revisable(
    conn: &Connection,
    session: &SessionId,
    turn: TurnNumber,
) -> Result<Option<RevisableTurn>, StoreError> {
    let row: Option<(String, String, Option<String>, SessionRoute)> = conn
        .query_row(
            &format!(
                "SELECT t.envelope,t.effective,t.cancel_cause,{ROUTE_COLUMNS}
                 FROM turns t JOIN sessions s ON s.id=t.session_id
                 WHERE t.session_id=?1 AND t.number=?2 AND t.state='unknown'
                   AND t.correlation IS NOT NULL
                   AND json_extract(t.envelope,'$.vendor_stop_reason') IS NULL"
            ),
            params![session.as_str(), turn.get()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, route_at(row, 3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|(envelope, effective, cause, route)| {
        let parse = |text: &str| {
            serde_json::from_str::<Value>(text).map_err(|_| StoreError::CorruptEvidence)
        };
        Ok(RevisableTurn {
            envelope: parse(&envelope)?,
            effective: parse(&effective)?,
            route,
            cancel_cause: cause
                .map(|cause| CancelCause::of(&cause).ok_or(StoreError::CorruptEvidence))
                .transpose()?,
        })
    })
    .transpose()
}

fn read_unfinished(conn: &Connection) -> Result<Vec<UnfinishedTurn>, StoreError> {
    let mut statement = conn
        .prepare_cached(
            "SELECT t.session_id,t.number,t.submitted_at,t.correlation,t.effective,t.vendor_version,t.version_status,l.anchor_id
             FROM turns t LEFT JOIN server_turns l ON l.session_id=t.session_id AND l.turn=t.number
             WHERE t.state='running' ORDER BY t.session_id,t.number LIMIT 1000",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
            ))
        })
        .map_err(sql_error)?;
    let mut turns = Vec::new();
    for row in rows {
        let (session, number, submitted_at, correlation, effective, vendor_version, status, link) =
            row.map_err(sql_error)?;
        // The acceptance records a status with every instance it records.
        let instance = match status.as_deref() {
            None => None,
            Some(status @ ("tested" | "untested")) => Some(InstanceRecord {
                vendor_version,
                tested: status == "tested",
            }),
            Some(_) => return Err(StoreError::CorruptEvidence),
        };
        turns.push(UnfinishedTurn {
            session_id: SessionId::try_from(session.as_str())
                .map_err(|_| StoreError::CorruptEvidence)?,
            turn: TurnNumber::try_from(number).map_err(|_| StoreError::CorruptEvidence)?,
            // A running turn always has its submission time.
            submitted_at: submitted_at.ok_or(StoreError::CorruptEvidence)?,
            correlation,
            // Critical r1 #10, r2 #10: the stored text, which Core
            // decodes, never absence.
            effective,
            instance,
            server_anchor: link,
        });
    }
    Ok(turns)
}

fn read_terminated(
    conn: &Connection,
    turns: Vec<(SessionId, TurnNumber)>,
) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
    let mut statement = conn
        .prepare_cached(
            "SELECT 1 FROM turns WHERE session_id=?1 AND number=?2 AND envelope IS NOT NULL",
        )
        .map_err(sql_error)?;
    let mut terminated = Vec::new();
    for (session, turn) in turns {
        let found = statement
            .exists(params![session.as_str(), turn.get()])
            .map_err(sql_error)?;
        if found {
            terminated.push((session, turn));
        }
    }
    Ok(terminated)
}

fn read_events(
    conn: &Connection,
    session: &SessionId,
    from: u64,
    limit: u32,
) -> Result<Vec<StoredEvent>, StoreError> {
    let from =
        i64::try_from(from).map_err(|_| StoreError::Constraint("event sequence too large"))?;
    let mut query = conn
        .prepare(
            "SELECT seq,event FROM events WHERE session_id=?1 AND seq>=?2 ORDER BY seq LIMIT ?3",
        )
        .map_err(sql_error)?;
    let rows = query
        .query_map(params![session.as_str(), from, limit], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(sql_error)?;
    let mut events = Vec::new();
    for row in rows {
        let (seq, event) = row.map_err(sql_error)?;
        events.push(StoredEvent {
            seq: u64::try_from(seq).map_err(|_| StoreError::CorruptEvidence)?,
            event: serde_json::from_str(&event).map_err(|_| StoreError::CorruptEvidence)?,
        });
    }
    Ok(events)
}

/// `events`' one read (design §4.3): the window `after < seq ≤ after +
/// 1000` with `turn` and `types` as SQL predicates, stopping at `limit`
/// matches or before [`PAGE_MAX`], each row's borrowed length checked
/// before it is copied; the array is written as one JSON text. The writer
/// serves it alone, so the head is read in the same state.
fn read_events_page(conn: &Connection, query: &EventsQuery) -> Result<EventsRead, StoreError> {
    let session = query.session.as_str();
    let next_seq: Option<i64> = conn
        .query_row(
            "SELECT next_seq FROM sessions WHERE id=?1",
            [session],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let Some(next_seq) = next_seq else {
        return Ok(EventsRead::SessionNotFound);
    };
    let head = u64::try_from(next_seq - 1).map_err(|_| StoreError::CorruptEvidence)?;
    let turn = query.turn.map(TurnNumber::get);
    if let Some(number) = turn {
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM turns WHERE session_id=?1 AND number=?2",
                params![session, number],
                |row| row.get(0),
            )
            .optional()
            .map_err(sql_error)?;
        if exists.is_none() {
            return Ok(EventsRead::TurnNotFound);
        }
    }
    // Nothing follows the head: an empty page that stays at `after`, also
    // for a cursor above `i64::MAX`, past every sequence SQLite stores.
    if query.after >= head {
        return Ok(EventsRead::Page(EventsPage {
            events: "[]".to_owned(),
            next_after: query.after,
            more: false,
        }));
    }
    let too_large = || StoreError::Constraint("event sequence too large");
    let end = query.after.saturating_add(PAGE_SCAN);
    let after = i64::try_from(query.after).map_err(|_| too_large())?;
    let last = i64::try_from(end).unwrap_or(i64::MAX);
    let types = if query.types.is_empty() {
        None
    } else {
        Some(serde_json::to_string(&query.types).map_err(|_| too_large())?)
    };
    let mut statement = conn
        .prepare(
            "SELECT seq,event FROM events WHERE session_id=?1 AND seq>?2 AND seq<=?3
               AND (?4 IS NULL OR turn=?4)
               AND (?5 IS NULL OR type IN (SELECT value FROM json_each(?5)))
             ORDER BY seq LIMIT ?6",
        )
        .map_err(sql_error)?;
    let mut rows = statement
        .query(params![session, after, last, turn, types, query.limit])
        .map_err(sql_error)?;
    let mut events = String::from("[");
    let mut count = 0_u32;
    let mut last_returned = None;
    let mut first_left_out = None;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let seq: i64 = row.get(0).map_err(sql_error)?;
        let seq = u64::try_from(seq).map_err(|_| StoreError::CorruptEvidence)?;
        let event = row
            .get_ref(1)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| StoreError::CorruptEvidence)?;
        // The array's comma and closing bracket, and the page's members.
        if events.len() + event.len() + 2 > PAGE_MAX - PAGE_WRAPPER {
            debug_assert!(count > 0, "the first match always fits a page");
            first_left_out = Some(seq);
            break;
        }
        if count > 0 {
            events.push(',');
        }
        events.push_str(event);
        count += 1;
        last_returned = Some(seq);
    }
    events.push(']');
    let next_after = match (first_left_out, last_returned) {
        (Some(left_out), _) => left_out - 1,
        (None, Some(returned)) if count == query.limit => returned,
        _ => end.min(head).max(query.after),
    };
    Ok(EventsRead::Page(EventsPage {
        events,
        next_after,
        more: next_after < head,
    }))
}

/// `list`'s one read (design §6.8): at most 1000 sessions below `before`
/// by `ord`, newest first, the filters applied to each row in order,
/// stopping at `limit` matches or before [`PAGE_MAX`] (a row's borrowed
/// length checked before its summary is built). `next` is the last
/// examined `ord`, `None` once the oldest session was examined.
fn read_list_page(conn: &Connection, query: &ListQuery) -> Result<ListPage, StoreError> {
    /// A summary's encoded members besides its variable text, with its
    /// `parent` id and `depth` (ownership §3.11).
    const SUMMARY_FIXED: usize = 240;
    /// Most bytes one text byte encodes to (`\u0001`).
    const ESCAPED: usize = 6;
    let before = match query.before {
        Some(before) => {
            i64::try_from(before).map_err(|_| StoreError::Constraint("list cursor too large"))?
        }
        None => i64::MAX,
    };
    let oldest: Option<i64> = conn
        .query_row("SELECT min(ord) FROM sessions", [], |row| row.get(0))
        .map_err(sql_error)?;
    let mut statement = conn
        .prepare(
            "SELECT id,state,admission,harness,json_extract(params,'$.model'),label,
                created_ms,updated_ms,ord,parent_session,tree_root,depth
             FROM sessions WHERE ord<?1 ORDER BY ord DESC LIMIT 1000",
        )
        .map_err(sql_error)?;
    let mut rows = statement.query([before]).map_err(sql_error)?;
    let mut sessions = Vec::new();
    let mut bytes = 0_usize;
    let mut examined = None;
    let text = |row: &rusqlite::Row<'_>, index: usize| -> Result<Option<String>, StoreError> {
        row.get(index).map_err(sql_error)
    };
    while let Some(row) = rows.next().map_err(sql_error)? {
        let mut borrowed = 0;
        for index in 0..6 {
            if let rusqlite::types::ValueRef::Text(value) = row.get_ref(index).map_err(sql_error)? {
                borrowed += value.len();
            }
        }
        let size = SUMMARY_FIXED + ESCAPED * borrowed;
        if bytes + size > PAGE_MAX - PAGE_WRAPPER {
            // C1 §3.10 (A49): the first summary always fits a page.
            debug_assert!(bytes > 0, "the first summary always fits a page");
            break;
        }
        let ord: i64 = row.get(8).map_err(sql_error)?;
        examined = Some(ord);
        let state: String = row.get(1).map_err(sql_error)?;
        let harness: String = row.get(3).map_err(sql_error)?;
        let label = text(row, 5)?;
        let updated_ms: i64 = row.get(7).map_err(sql_error)?;
        let parent_session = text(row, 9)?;
        let tree_root = text(row, 10)?;
        let depth: u32 = row.get(11).map_err(sql_error)?;
        // Ownership §3.11: a depth-1 child's owner is its root.
        let parent = parent_session.or_else(|| tree_root.clone().filter(|_| depth > 0));
        let matches = query.state.as_ref().is_none_or(|wanted| *wanted == state)
            && query
                .parent
                .as_ref()
                .is_none_or(|wanted| parent.as_deref() == Some(wanted.as_str()))
            && query
                .root
                .as_ref()
                .is_none_or(|wanted| tree_root.as_deref() == Some(wanted.as_str()))
            && query
                .harness
                .as_ref()
                .is_none_or(|wanted| *wanted == harness)
            && query
                .label
                .as_ref()
                .is_none_or(|wanted| label.as_ref() == Some(wanted))
            && query.since_ms.is_none_or(|since| updated_ms >= since);
        if !matches {
            continue;
        }
        let id: String = row.get(0).map_err(sql_error)?;
        bytes += size;
        sessions.push(SessionSummary {
            session_id: SessionId::try_from(id.as_str())
                .map_err(|_| StoreError::CorruptEvidence)?,
            state,
            admission: row.get(2).map_err(sql_error)?,
            harness,
            model: text(row, 4)?,
            label,
            created_ms: row.get(6).map_err(sql_error)?,
            last_active_ms: updated_ms,
            parent,
            depth,
        });
        if sessions.len() == query.limit as usize {
            break;
        }
    }
    let next = match examined {
        Some(ord) if Some(ord) != oldest => {
            Some(u64::try_from(ord).map_err(|_| StoreError::CorruptEvidence)?)
        }
        _ => None,
    };
    Ok(ListPage { sessions, next })
}

/// Design §4.4, §6.7: the addressed turn, or the session's running turn,
/// else its latest submitted turn, else its latest turn; with the turn's
/// `evidence_dir`, the structured-output file its committed envelope
/// names, and the session's vendor identity and transcript hint.
/// One small row: no file is read.
fn read_evidence_refs(
    conn: &Connection,
    session: &SessionId,
    turn: Option<TurnNumber>,
) -> Result<Option<EvidenceRefs>, StoreError> {
    /// Vendor session ID, transcript hint, turn number, its folder and
    /// its envelope's structured-output file.
    type Row = (
        Option<String>,
        Option<String>,
        Option<u32>,
        Option<String>,
        Option<String>,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT s.vendor_session_id,s.transcript_hint,t.number,t.evidence_dir,
                iif(json_type(t.envelope,'$.structured_output_file.path')='text',
                    json_extract(t.envelope,'$.structured_output_file.path'),NULL)
             FROM sessions s LEFT JOIN turns t ON t.session_id=s.id AND t.number=coalesce(?2,
                (SELECT number FROM turns WHERE session_id=s.id AND state='running'),
                (SELECT max(number) FROM turns WHERE session_id=s.id AND submitted_at IS NOT NULL),
                (SELECT max(number) FROM turns WHERE session_id=s.id))
             WHERE s.id=?1",
            params![session.as_str(), turn.map(TurnNumber::get)],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    let Some((vendor_session_id, transcript_hint, number, evidence_dir, structured_output_file)) =
        row
    else {
        return Ok(None);
    };
    Ok(Some(EvidenceRefs {
        turn: number
            .map(TurnNumber::try_from)
            .transpose()
            .map_err(|_| StoreError::CorruptEvidence)?,
        evidence_dir,
        vendor_session_id,
        transcript_hint,
        structured_output_file,
    }))
}

/// `status`'s one read (design §4.2, §6.7, §11.3): the session's durable
/// members, the selected turn (the param, else the running turn, else the
/// latest) and a primary-key range page of its step rows. The writer
/// serves it alone, so its statements see one state.
fn read_session_status(
    conn: &Connection,
    query: &StatusQuery,
) -> Result<Option<SessionStatus>, StoreError> {
    /// Session columns, `model`, `cwd` and the route identity.
    type Session = (
        String,
        String,
        Option<String>,
        i64,
        i64,
        Option<String>,
        Option<String>,
        SessionRoute,
    );
    /// Number, state, and the envelope's `vendor_version` and
    /// `version_status`.
    type Selected = (u32, String, Option<String>, Option<String>);
    let session = query.session.as_str();
    let row: Option<Session> = conn
        .query_row(
            &format!(
                "SELECT state,admission,label,created_ms,updated_ms,
                    json_extract(params,'$.model'),json_extract(params,'$.cwd'),{ROUTE_COLUMNS}
                 FROM sessions WHERE id=?1"
            ),
            [session],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    route_at(row, 7)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    let Some((state, admission, label, created_ms, updated_ms, model, cwd, frozen)) = row else {
        return Ok(None);
    };
    let unproven_anchors = read_unproven_anchors(conn, session)?;
    let active = read_active_turn(conn, session)?;
    let selected: Option<Selected> = conn
        .query_row(
            "SELECT number,state,
                CASE WHEN envelope IS NULL THEN vendor_version
                     ELSE json_extract(envelope,'$.vendor_version') END,
                CASE WHEN envelope IS NULL THEN version_status
                     ELSE json_extract(envelope,'$.version_status') END
             FROM turns WHERE session_id=?1 AND number=coalesce(?2,
                (SELECT number FROM turns WHERE session_id=?1 AND state='running'),
                (SELECT max(number) FROM turns WHERE session_id=?1))",
            params![session, query.turn.map(TurnNumber::get)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let (selected, version) = match selected {
        Some((number, state, vendor_version, version_status)) => {
            (Some((number, state)), (vendor_version, version_status))
        }
        None => (None, (None, None)),
    };
    let queue = read_status_queue(conn, session)?;
    let turns = read_status_turns(conn, session)?;
    let (steps, more) = match &selected {
        Some((number, _)) => read_step_page(conn, session, *number, query)?,
        None => (Vec::new(), false),
    };
    let ownership = read_session_tree_status(conn, &query.session)?;
    Ok(Some(SessionStatus {
        state,
        admission,
        harness: frozen.harness.clone(),
        label,
        created_ms,
        updated_ms,
        model,
        cwd,
        route: frozen.route.clone(),
        vendor_session_id: frozen.vendor_session_id.clone(),
        frozen,
        vendor_version: version.0,
        version_status: version.1,
        cleanup_uncertain: !unproven_anchors.is_empty(),
        unproven_anchors,
        selected,
        active,
        queue,
        turns,
        steps,
        more,
        ownership,
    }))
}

/// Some `Turn`-owned anchor of the session has no absence proof (runtime
/// §5.2 pre-launch check): [`session_cleanup_uncertain`]'s first clause. A
/// server-owned anchor has no `owner_session`, so it never counts.
fn session_anchors_unproven(conn: &Connection, session: &str) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM anchors WHERE owner_session=?1 AND absence_time IS NULL)",
        [session],
        |row| row.get(0),
    )
    .map_err(sql_error)
}

/// The close and status cleanup predicate (runtime §6 `server_turns`):
/// some anchor the session owns has no absence proof, or a remaining link
/// of one of its turns names an anchor with none. It never reads another
/// session's turns.
fn session_cleanup_uncertain(conn: &Connection, session: &str) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM anchors WHERE owner_session=?1 AND absence_time IS NULL)
             OR EXISTS(SELECT 1 FROM server_turns l JOIN anchors a ON a.anchor_id=l.anchor_id
                       WHERE l.session_id=?1 AND a.absence_time IS NULL)",
        [session],
        |row| row.get(0),
    )
    .map_err(sql_error)
}

/// The newest [`STATUS_ANCHORS`] anchors with no absence proof that the
/// session owns or that a remaining link of its turns names (§11.3
/// `process`, runtime §6 `server_turns`); non-empty exactly when
/// [`session_cleanup_uncertain`] holds.
fn read_unproven_anchors(conn: &Connection, session: &str) -> Result<Vec<String>, StoreError> {
    conn.prepare_cached(
        "SELECT anchor_id FROM anchors WHERE absence_time IS NULL AND (owner_session=?1
             OR anchor_id IN (SELECT anchor_id FROM server_turns WHERE session_id=?1))
             ORDER BY rowid DESC LIMIT ?2",
    )
    .and_then(|mut statement| {
        statement
            .query_map(params![session, STATUS_ANCHORS], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()
    })
    .map_err(sql_error)
}

/// The session's first queued turns, through `turns_live`.
pub(super) const STATUS_QUEUE_TURNS: &str = "SELECT t.number,o.op_key,t.queued_at,t.effective
     FROM turns t
     LEFT JOIN operations o ON o.session_id=t.session_id AND o.turn=t.number AND o.verb='resume'
     WHERE t.session_id=?1 AND t.state IN ('queued','running') AND t.state='queued'
     ORDER BY t.number LIMIT ?2";

/// The session's first [`STATUS_QUEUE`] queued turns (§11.3 `queue`).
fn read_status_queue(conn: &Connection, session: &str) -> Result<Vec<QueuedSummary>, StoreError> {
    conn.prepare_cached(STATUS_QUEUE_TURNS)
        .and_then(|mut statement| {
            statement
                .query_map(params![session, STATUS_QUEUE], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<Result<Vec<(u32, Option<String>, Option<String>, String)>, _>>()
        })
        .map_err(sql_error)?
        .into_iter()
        .map(|(turn, op_key, queued_at, effective)| {
            Ok(QueuedSummary {
                turn,
                op_key,
                queued_at,
                effective: serde_json::from_str(&effective)
                    .map_err(|_| StoreError::CorruptEvidence)?,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()
}

/// The session's newest [`STATUS_TURNS`] turns and their states (§11.3).
fn read_status_turns(conn: &Connection, session: &str) -> Result<Vec<StatusTurn>, StoreError> {
    conn.prepare_cached(
        "SELECT number,state,coalesce(json_extract(envelope,'$.revision'),0) FROM turns
         WHERE session_id=?1 ORDER BY number DESC LIMIT ?2",
    )
    .and_then(|mut statement| {
        statement
            .query_map(params![session, STATUS_TURNS], |row| {
                Ok(StatusTurn {
                    number: row.get(0)?,
                    state: row.get(1)?,
                    revision: row.get(2)?,
                })
            })?
            .collect::<Result<Vec<StatusTurn>, _>>()
    })
    .map_err(sql_error)
}

/// The session's running turn as `status` reports it (§11.3).
fn read_active_turn(conn: &Connection, session: &str) -> Result<Option<ActiveTurn>, StoreError> {
    conn.query_row(
        "SELECT t.number,t.accepted_at IS NOT NULL,t.submitted_at,
            (SELECT max(seq) FROM events WHERE session_id=t.session_id AND turn=t.number),
            (SELECT json_extract(event,'$.at') FROM events
                WHERE session_id=t.session_id AND turn=t.number AND type='cancel.requested'
                ORDER BY seq LIMIT 1)
         FROM turns t WHERE t.session_id=?1 AND t.state='running'",
        [session],
        |row| {
            Ok(ActiveTurn {
                turn: row.get(0)?,
                accepted: row.get(1)?,
                submitted_at: row.get(2)?,
                last_event_seq: row
                    .get::<_, Option<i64>>(3)?
                    .and_then(|seq| u64::try_from(seq).ok())
                    .unwrap_or(0),
                cancel_requested_at: row.get(4)?,
            })
        },
    )
    .optional()
    .map_err(sql_error)
}

/// A primary-key range page of a turn's step rows after `after_step`, and
/// whether more follow (design §3.4).
fn read_step_page(
    conn: &Connection,
    session: &str,
    turn: u32,
    query: &StatusQuery,
) -> Result<(Vec<StepRow>, bool), StoreError> {
    let mut rows = conn
        .prepare_cached(
            "SELECT step,started_ms,ended_ms,tokens FROM steps
             WHERE session_id=?1 AND turn=?2 AND step>?3 ORDER BY step LIMIT ?4",
        )
        .and_then(|mut statement| {
            statement
                .query_map(
                    params![session, turn, query.after_step, query.limit + 1],
                    |row| {
                        Ok(StepRow {
                            step: row.get(0)?,
                            started_ms: row.get(1)?,
                            ended_ms: row.get(2)?,
                            tokens: row
                                .get::<_, Option<i64>>(3)?
                                .and_then(|tokens| u64::try_from(tokens).ok()),
                        })
                    },
                )?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(sql_error)?;
    let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
    let more = rows.len() > limit;
    rows.truncate(limit);
    Ok((rows, more))
}

fn authenticate(
    conn: &Connection,
    session: &SessionId,
    hash: &[u8; 32],
) -> Result<bool, StoreError> {
    let stored: Option<Vec<u8>> = conn
        .query_row(
            "SELECT handle_hash FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    Ok(stored.is_some_and(|stored| {
        stored.len() == 32
            && stored
                .iter()
                .zip(hash.iter())
                .fold(0_u8, |difference, (left, right)| {
                    difference | (left ^ right)
                })
                == 0
    }))
}
