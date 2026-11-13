//! SQLite and the evidence root, resources owned exclusively by Store.

use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde_json::{Value, value::RawValue};
use tokio::sync::{oneshot, watch};

use crate::{
    CommitOutcome, EvidenceRoot, Identity, Node, ProcessOwner, RootId, SessionId, StoreFailureKind,
    TurnNumber,
    blob::{BlobReader, BlobRef, BlobTasks, BlobWriter, Blobs, PromptFileError},
    evidence::sync_dir,
    lanes::{Lane, Lanes},
};

const SCHEMA_VERSION: i64 = 11;

/// The one older schema this build migrates, to [`SCHEMA_VERSION`] (ownership
/// §7.2, decision D1).
const MIGRATABLE_VERSION: i64 = 10;

/// Largest terminal envelope, encoded (C1 §5): at most one rides outside a
/// transaction's payload cap (design §6.4).
pub const ENVELOPE_MAX: usize = 1024 * 1024;

/// Bound on one free-space read or data-size walk (Task 4 design §5.3).
const DISK_STEP: Duration = Duration::from_secs(2);

/// Most events one Store request carries (runtime §8, A30).
const TRANSACTION_EVENTS: usize = 128;

/// Most payload bytes one Store request carries, besides one terminal
/// envelope (runtime §8, A30).
const TRANSACTION_BYTES: usize = 1024 * 1024;

/// Fixed overhead counted for every request: IDs, numbers and the command.
const REQUEST_OVERHEAD: usize = 512;

/// Most queued turns one session holds, enforced inside the receipt
/// transaction (C1 P6, runtime §6); Core also checks it to answer `queue_full`.
pub const SESSION_QUEUE_LIMIT: u32 = 8;

/// Refuses a Store whose schema this build neither creates, migrates nor
/// reads. v10 is migrated to v11 (ownership §7.2); older versions are
/// unreleased dev formats with no migration (runtime §6). Version 0 is a new
/// Store only in a file VIA itself `created`.
fn check_schema_version(version: i64, created: bool) -> Result<(), StoreError> {
    if version > SCHEMA_VERSION {
        return Err(StoreError::Open("newer Store schema".to_owned()));
    }
    if version < SCHEMA_VERSION && version != MIGRATABLE_VERSION && !(version == 0 && created) {
        return Err(StoreError::Open(format!(
            "Store schema v{version} is an unreleased development format with no migration; \
             stop the daemon and recreate the Store by removing store.sqlite3 from the State directory"
        )));
    }
    Ok(())
}

/// Storage failure, with no caller handle or vendor payload.
///
/// Design §7.1: `Write`, `Constraint`, `NotEnqueued` and `Refused` were
/// not committed; `Uncertain` and `WriterLost` may have committed; `Corrupt`
/// is SQLite-level corruption, which always latches.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The State directory or database cannot be opened safely.
    #[error("Store open failed: {0}")]
    Open(String),

    /// A mutation failed before a positive commit receipt.
    #[error("Store write failed: {0}")]
    Write(String),
    /// SQLite reported failure while committing; do not resend the mutation.
    #[error("Store commit outcome uncertain: {0}")]
    Uncertain(String),
    /// A request violates a storage constraint.
    #[error("Store constraint: {0}")]
    Constraint(&'static str),
    /// A stored row cannot be read back as written.
    #[error("stored evidence is missing or corrupt")]
    CorruptEvidence,
    /// The request never reached the SQLite writer: its lane was full, the
    /// request was over the transaction cap, or the Store was shutting
    /// down. Nothing was written.
    #[error("Store request not enqueued: its lane is full or it is too large")]
    NotEnqueued,
    /// The SQLite writer is gone: its queue is disconnected or
    /// it dropped the reply. The request may have committed.
    #[error("Store writer lost")]
    WriterLost,
    /// SQLite reported a corrupt database (`SQLITE_CORRUPT`, `SQLITE_NOTADB`).
    #[error("Store is corrupt: {0}")]
    Corrupt(String),
    /// A Store-defined refusal, such as `resume` of a closing session:
    /// nothing was written, and it is not a Store failure.
    #[error("Store refused: {0}")]
    Refused(&'static str),
    /// A `spawn` or `resume` receipt refused before `BEGIN` while the WAL
    /// is at `wal.max` (Task 4 design §5.4): nothing was written, and it is
    /// not a Store failure.
    #[error("Store WAL is at its limit: new work is refused")]
    WalFull,
}

impl StoreError {
    fn kind(&self) -> StoreFailureKind {
        match self {
            Self::Open(_) => StoreFailureKind::Open,
            Self::Write(_) | Self::Constraint(_) | Self::Refused(_) => StoreFailureKind::Write,
            Self::Uncertain(_) | Self::WriterLost => StoreFailureKind::UncertainCommit,
            Self::CorruptEvidence => StoreFailureKind::CorruptEvidence,
            Self::NotEnqueued | Self::WalFull => StoreFailureKind::Quota,
            Self::Corrupt(_) => StoreFailureKind::Corrupt,
        }
    }

    /// A journal write's outcome: a write that may have committed, or hit
    /// SQLite corruption, is uncertain, so it latches (design §7.1).
    fn journal_outcome<T>(self) -> CommitOutcome<T> {
        match self {
            Self::Uncertain(_) | Self::WriterLost | Self::Corrupt(_) => {
                CommitOutcome::Uncertain(self.kind())
            }
            Self::Open(_)
            | Self::Write(_)
            | Self::Constraint(_)
            | Self::CorruptEvidence
            | Self::NotEnqueued
            | Self::Refused(_)
            | Self::WalFull => CommitOutcome::NotCommitted(self.kind()),
        }
    }
}

/// A turn's prompt as Store keeps it: inline, or, over [`crate::INLINE_MAX`]
/// bytes, a finished blob (design §6.5).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Prompt {
    /// The prompt text, stored in `turns.prompt`.
    Inline(String),
    /// A finished blob holding the prompt, named by `turns.prompt_blob`.
    Blob(BlobRef),
}

impl From<String> for Prompt {
    fn from(text: String) -> Self {
        Self::Inline(text)
    }
}

impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Self::Inline(text.to_owned())
    }
}

impl Prompt {
    /// The bytes a request binds for it.
    fn bytes(&self) -> usize {
        match self {
            Self::Inline(text) => text.len(),
            Self::Blob(blob) => blob.id().len() + 96,
        }
    }
}

/// A terminal's facts, read from the stored envelope with `json_extract`
/// and never parsed into a value (design §6.7): its state and its C1 §3.5
/// `cancel` object.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalFacts {
    /// Terminal state: `completed`, `failed`, `cancelled` or `unknown`.
    pub state: String,
    /// The envelope's `cancel`; `None` when it is `null`.
    pub cancel: Option<TerminalCancel>,
}

/// An envelope's C1 §3.5 `cancel` object.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct TerminalCancel {
    /// `requested` or `forced`.
    pub outcome: String,
    /// `quiescent`, `uncertain` or `pending`.
    pub cleanup: String,
    /// When the stop was requested.
    pub requested_at: String,
    /// When the stop settled.
    pub settled_at: String,
}

/// Atomic session and first-turn creation proposed by Core.
#[derive(Clone)]
pub struct SpawnRecord {
    /// Canonical Core-minted session id.
    pub session_id: SessionId,
    /// SHA-256 of the caller handle; plaintext never enters Store.
    pub handle_hash: [u8; 32],
    /// Exact C1 receipt to replay after a committed spawn.
    pub receipt: Value,
    /// Frozen session parameters, Core's internal JSON object and not a C1
    /// document: `harness`, `model`, `cwd` and `allow_untested`, plus,
    /// when the plan or the spawn has them, the effective inherited
    /// configuration states (`inherit`), the categories whose effective
    /// state is not the requested one (`inherit_unverified`), the
    /// instructions text and the session's vendor options. Store keeps it
    /// opaque; the public receipt fields are [`Self::receipt`]'s.
    pub params: Value,
    /// The caller's session label (C1 §4), at most 120 bytes.
    pub label: Option<String>,
    /// Frozen first-turn prompt.
    pub prompt: Prompt,
    /// Turn 1's frozen effective per-turn values, Core's internal JSON
    /// object: the C1 §3.2 receipt `effective` members (`model`, `effort`,
    /// `bound`, `deadlines`, `max_steps`) plus internal ones the receipt
    /// does not show (the output schema, the vendor options, the requested
    /// bound while it differs from the effective one, and whether the
    /// bound was inherited). Store keeps it opaque.
    pub effective: Value,
    /// Core's initial canonical queued event, with sequence one.
    pub initial_event: Value,
}

/// A committed receipt returned only after SQLite reports success.
pub struct ReceiptRecord {
    /// Original C1 receipt document.
    pub receipt: Value,
}

/// A spawn's C1 `idempotency_key` and exact retry identity, kept for the
/// session's lifetime.
#[derive(Clone)]
pub struct SpawnKey {
    /// Caller key, unique per Store.
    pub key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
}

/// A committed spawn key with the receipt it replays.
pub struct StoredSpawnKey {
    /// Session the key created.
    pub session_id: SessionId,
    /// Retry identity recorded with the key.
    pub identity: Identity,
    /// Original C1 receipt.
    pub receipt: Value,
}

/// A keyed mutation's exact result, replayed for the same `op_key` (C1 §3).
#[derive(Clone)]
pub struct OperationRecord {
    /// Caller key, unique per session.
    pub op_key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
    /// Original C1 result.
    pub result: Value,
}

/// A queued turn Core proposes for an existing session, with its receipt.
#[derive(Clone)]
pub struct ResumeRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// The session's next turn number.
    pub turn: TurnNumber,
    /// Frozen prompt.
    pub prompt: Prompt,
    /// Frozen effective per-turn values, resolved by Core under admission
    /// against [`SessionSnapshot::latest_effective`] (C1 P5): the same
    /// internal object as [`SpawnRecord::effective`].
    pub effective: Value,
    /// Core's canonical `turn.queued` event at the session's next sequence.
    pub event: Value,
    /// The `op_key` result committed with the turn, when the caller gave a key.
    pub operation: Option<OperationRecord>,
}

/// Session facts Core decides a new turn from.
pub struct SessionSnapshot {
    /// The session no longer admits turns.
    pub closed: bool,
    /// The session is durably `closing` (design §4): `resume` is refused.
    pub closing: bool,
    /// Highest turn number.
    pub turns: u32,
    /// Queued turns of the session, without submission intent.
    pub queued: u32,
    /// Frozen effective values of the latest accepted turn, whatever its
    /// state: what an omitted per-turn parameter inherits (C1 P5).
    pub latest_effective: Option<Value>,
    /// The session's frozen `cwd` (Task 4 design §11.1), if it has one.
    pub cwd: Option<String>,
    /// The session's frozen route identity.
    pub route: SessionRoute,
}

/// A session's frozen route identity (C2 §2 `SessionRef`): its harness, its
/// receipt's route, and its recorded adapter version: the running adapter's
/// at the latest `turn.started` commit (C1 §3.3, decision H3), else the
/// receipt's when no turn has started; with the vendor identity it last
/// confirmed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SessionRoute {
    /// `sessions.harness`.
    pub harness: String,
    /// `receipt.route`.
    pub route: Option<String>,
    /// The recorded adapter version.
    pub adapter_version: Option<String>,
    /// The confirmed vendor session ID: the latest committed
    /// `session.opened` or `session.reopened`'s (decision H3).
    pub vendor_session_id: Option<String>,
    /// That event's transcript hint.
    pub transcript: Option<String>,
    /// The frozen session parameters (`sessions.params`) as stored JSON
    /// text, which Core reads its frozen session values from (adapter
    /// design §5.1 #25).
    pub params: Option<String>,
    /// The receipt's `capabilities` as stored JSON text: the route's
    /// declared capabilities frozen at spawn (#15, #26).
    pub capabilities: Option<String>,
    /// The session's label (`sessions.label`), which its turns' notices
    /// carry (ownership §3.5).
    pub label: Option<String>,
    /// The session is in an ownership tree: each terminal or revision of
    /// its turns carries a notice (ownership §5.1, §7.1).
    pub in_tree: bool,
    /// Its tree's absolute deadline, Unix ms (ownership §6.3); `None`
    /// outside a tree or for a tree without one.
    pub tree_deadline_ms: Option<i64>,
}

/// Durable state of a turn's predecessors, from which Core decides dispatch.
pub struct Predecessors {
    /// An earlier turn is still queued or running: no terminal is durable.
    pub unresolved: bool,
    /// Terminal facts of the latest earlier turn that was submitted, once
    /// its terminal committed.
    pub last_submitted: Option<TerminalFacts>,
}

/// Durable facts of a queued turn that its submission needs.
pub struct QueuedTurn {
    /// Frozen prompt.
    pub prompt: Prompt,
    /// The session's frozen `cwd` (Task 4 design §11.1); `None` for a
    /// session frozen without one.
    pub cwd: Option<String>,
    /// Frozen effective per-turn values the turn is driven from.
    pub effective: Value,
    /// Time of `turn.queued`.
    pub queued_at: String,
    /// Sequence of `turn.queued`.
    pub queued_seq: u64,
    /// The session's frozen route identity, which its driver opens from.
    pub route: SessionRoute,
}

/// Core's submission intent and its canonical event, committed before agent I/O.
pub struct SubmissionRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based turn number.
    pub turn: TurnNumber,
    /// Canonical event with the session's next sequence; its `at` becomes `submitted_at`.
    pub event: Value,
}

/// Vendor acceptance evidence and Core's canonical event, committed atomically.
pub struct AcceptanceRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based turn number.
    pub turn: TurnNumber,
    /// Vendor correlation retained as durable C2 acceptance evidence.
    pub correlation: String,
    /// Canonical event with the session's next sequence; its `at` becomes `accepted_at`.
    pub event: Value,
    /// The running adapter's version, which becomes the session's recorded
    /// adapter version in the same transaction (C1 §3.3, decision H3);
    /// `None` leaves the recorded value.
    pub adapter_version: Option<String>,
    /// The handshake of the instance running the turn (C2 §4
    /// `turn.accepted`), recorded with it; `None` when none was read.
    pub instance: Option<InstanceRecord>,
}

/// The version an instance reported at its handshake (C2 §5).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InstanceRecord {
    /// The handshake version.
    pub vendor_version: Option<String>,
    /// Whether the adapter's `checked` set holds it.
    pub tested: bool,
}

/// One canonical event inside a running turn, such as an adapter observation.
pub struct EventRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based running turn.
    pub turn: TurnNumber,
    /// Canonical event with the session's next sequence.
    pub event: Value,
    /// A keyed steer's outcome, recorded on its intent row in this event's
    /// transaction: its `steer.delivered` (C1 §3.4).
    pub steer: Option<SteerOutcome>,
}

/// A session-level event committed whether or not a turn of the session
/// runs (C2 §2 session drain and delayed identity, decision H3 as narrowed):
/// a durable observation between turns, or a confirmed identity's
/// `session.opened`/`session.reopened`, or with no event a repeated
/// confirmation's identity. Refused once the session is closed.
pub struct SessionEventRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// Canonical event with the session's next sequence; `None` only for an
    /// identity confirmed again by the same connection generation.
    pub event: Option<Value>,
    /// A confirmed identity, written into the session's `vendor_session_id`
    /// and `transcript_hint` in the event's transaction (C1 §6.1).
    pub identity: Option<SessionIdentity>,
    /// A keyed steer's outcome, recorded on its intent row in this event's
    /// transaction: its `steer.delivered` (C1 §3.4).
    pub steer: Option<SteerOutcome>,
}

/// One of the turns `status` lists (Task 4 design §11.3).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusTurn {
    /// The turn's number.
    pub number: u32,
    /// `turns.state`.
    pub state: String,
    /// The terminal envelope's `revision` (C1 §7.6); 0 before it exists.
    pub revision: u32,
}

/// A session's confirmed vendor identity, as its columns hold it.
pub struct SessionIdentity {
    /// The confirmed vendor session ID.
    pub vendor_session_id: String,
    /// The vendor's transcript hint, if any.
    pub transcript: Option<String>,
}

/// Core's terminal state and final event, committed atomically.
pub struct TerminalRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based turn number.
    pub turn: TurnNumber,
    /// Canonical C1 envelope.
    pub envelope: Value,
    /// Canonical final event.
    pub event: Value,
    /// Step rows committed in the same transaction (Task 4 design §3.2):
    /// the open step's and any a refused step commit carried. The
    /// transaction cap does not count them (§6.4).
    pub steps: Vec<StepRow>,
    /// The turn's cleanup is known `quiescent`: the same transaction
    /// deletes its link to a server anchor, if any (runtime §6
    /// `server_turns`). False keeps the link, so a remaining link means the
    /// turn runs or may have left work on its server.
    pub link_released: bool,
    /// The turn's completion notice (ownership §3.5, §5.1), committed in
    /// the same transaction to its owner's mailbox: required for a session
    /// in a tree, refused for one outside every tree (§7.1).
    pub notice: Option<Value>,
}

/// An `unknown` turn a late vendor terminal may revise (C1 §7.6): one
/// whose envelope names no vendor stop reason, as its end retained no
/// terminal. Its stored envelope, its frozen effective values and its
/// session's route identity, which the revision is built from.
pub struct RevisableTurn {
    /// The stored C1 envelope.
    pub envelope: Value,
    /// The turn's frozen effective values.
    pub effective: Value,
    /// The session's frozen route identity.
    pub route: SessionRoute,
    /// The caller `cancel` or `close` that stopped the turn, if one did.
    pub cancel_cause: Option<CancelCause>,
}

/// The revision of an `unknown` turn by late evidence (C1 §7.6), one
/// guarded batch: the turn must still be `unknown` with an envelope that
/// names no vendor stop reason and holds the revision before `envelope`'s,
/// in a session that is not closed. Its state becomes `envelope`'s, the
/// envelope is replaced and `event` (`turn.revised`) is appended, together.
/// A guard that does not hold is [`StoreError::Refused`]: nothing written.
pub struct RevisionRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based turn number.
    pub turn: TurnNumber,
    /// The revised C1 envelope, with `revision` one more.
    pub envelope: Value,
    /// `turn.revised` at the session's next sequence.
    pub event: Value,
    /// The revision's notice (ownership §5.4), as [`TerminalRecord::notice`].
    pub notice: Option<Value>,
}

impl RevisionRecord {
    /// Payload bytes besides its envelope, and the envelope's.
    fn sizes(&self) -> (usize, usize) {
        (
            self.session_id.as_str().len()
                + encoded(&self.event)
                + self.notice.as_ref().map_or(0, encoded),
            encoded(&self.envelope),
        )
    }
}

/// One completed model step (Task 4 design §3.1): its number and its start
/// and end as Unix milliseconds from Core's wall clock, and its tokens
/// under the route's `usage.tokens` scope when it had a sample.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StepRow {
    /// One-based step number within the turn.
    pub step: u32,
    /// Start, Unix milliseconds.
    pub started_ms: i64,
    /// End, Unix milliseconds.
    pub ended_ms: i64,
    /// Tokens of the step, if the vendor reported any.
    pub tokens: Option<u64>,
}

/// Step rows of a running turn, committed on the Internal lane (Task 4
/// design §3.2); no event, so no session head.
pub struct StepsRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// The running turn.
    pub turn: TurnNumber,
    /// Completed steps, in order.
    pub rows: Vec<StepRow>,
}

/// Most queued turns `status` lists (Task 4 design §11.3).
pub const STATUS_QUEUE: u32 = 8;

/// Most turn summaries `status` lists, newest first (§11.3).
pub const STATUS_TURNS: u32 = 64;

/// Most step rows one `status` page returns (C1 §3.7 `limit` maximum).
pub const STATUS_STEPS: u32 = 1000;

/// Most unproven anchors of a session `status` reads, newest first; a live
/// control is one of them (§11.3 `process.alive`).
pub const STATUS_ANCHORS: u32 = 8;

/// The running turn as `status` reports it (§11.3 `active_turn`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActiveTurn {
    /// Turn number.
    pub turn: u32,
    /// The vendor accepted it: `accepted_at` is set.
    pub accepted: bool,
    /// When it was submitted.
    pub submitted_at: Option<String>,
    /// Its latest event's sequence.
    pub last_event_seq: u64,
    /// The `at` of its first `cancel.requested`, if any.
    pub cancel_requested_at: Option<String>,
}

/// A queued turn as `status` lists it (§11.3 `queue`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct QueuedSummary {
    /// Turn number.
    pub turn: u32,
    /// The keyed `resume`'s `op_key`, if any.
    pub op_key: Option<String>,
    /// When it was queued.
    pub queued_at: Option<String>,
    /// Its frozen effective values, as stored.
    pub effective: Value,
}

/// `status`'s durable members and one page of the selected turn's step
/// rows, read in one Store request (Task 4 design §4.2, §6.7, §11.3).
#[derive(Clone, Debug)]
pub struct SessionStatus {
    /// `sessions.state`.
    pub state: String,
    /// `open` or `closing`.
    pub admission: String,
    /// The session's harness.
    pub harness: String,
    /// The session's label.
    pub label: Option<String>,
    /// Creation, Unix milliseconds.
    pub created_ms: i64,
    /// Last activity, Unix milliseconds.
    pub updated_ms: i64,
    /// `params.model`.
    pub model: Option<String>,
    /// `params.cwd`.
    pub cwd: Option<String>,
    /// `receipt.route`.
    pub route: Option<String>,
    /// The confirmed vendor session ID.
    pub vendor_session_id: Option<String>,
    /// The session's route identity and frozen parameters, as
    /// [`SessionSnapshot`] reads them (adapter design §5.1 #38, #39).
    pub frozen: SessionRoute,
    /// The selected turn's `vendor_version`: its envelope's once terminal,
    /// else the instance its `turn.started` recorded.
    pub vendor_version: Option<String>,
    /// The selected turn's `version_status`, from the same source.
    pub version_status: Option<String>,
    /// A group of the session's turns lacks a durable absence proof.
    pub cleanup_uncertain: bool,
    /// The newest [`STATUS_ANCHORS`] anchors of the session with no
    /// absence proof.
    pub unproven_anchors: Vec<String>,
    /// The selected turn and its state; `None` when the requested turn
    /// does not exist.
    pub selected: Option<(u32, String)>,
    /// The running turn, if any.
    pub active: Option<ActiveTurn>,
    /// The first [`STATUS_QUEUE`] queued turns.
    pub queue: Vec<QueuedSummary>,
    /// The newest [`STATUS_TURNS`] turns, newest first.
    pub turns: Vec<StatusTurn>,
    /// The selected turn's rows after `after_step`, at most `limit`.
    pub steps: Vec<StepRow>,
    /// More rows follow the page.
    pub more: bool,
    /// Its place in a tree, open children and mailbox (ownership §3.11).
    pub ownership: SessionTreeStatus,
}

/// Who cancelled a turn: a caller `cancel` or a `close` (design §4, §10).
/// Recorded in the cancelling transaction; `close` rows derive a close's
/// `cancelled_turns`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CancelCause {
    /// A caller `cancel`.
    Cancel,
    /// A session `close`.
    Close,
}

impl CancelCause {
    /// The recorded cause for its stored word.
    fn of(word: &str) -> Option<Self> {
        match word {
            "cancel" => Some(Self::Cancel),
            "close" => Some(Self::Close),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Close => "close",
        }
    }
}

/// Facts a terminal commits in its own transaction (design §7.2 row 6, §10).
#[derive(Default)]
pub struct TerminalExtras {
    /// The turn's `cancel_cause`, when a caller cancel or a close ended it.
    pub cancel_cause: Option<CancelCause>,
}

/// A keyed close's `op_key` and exact retry identity (C1 §3).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloseIntent {
    /// Caller key, unique per session.
    pub op_key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
}

/// What a `Closing` commit did (design §4 step 6, ownership §3.4).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClosingOutcome {
    /// The session is durably `closing`.
    Closing,
    /// The session has this many open children: nothing was written
    /// (`children_open`).
    ChildrenOpen(u32),
}

/// The `Closing` commit: the session's `closing` gate and, when keyed, the
/// close's intent row, in one transaction (design §4 step 6).
pub struct ClosingRecord {
    /// Session to close.
    pub session_id: SessionId,
    /// Intent row of a keyed close.
    pub operation: Option<CloseIntent>,
}

/// The `Closed` commit (design §4 dispatcher step 5).
#[derive(Clone)]
pub struct ClosedRecord {
    /// Durably `closing` session.
    pub session_id: SessionId,
    /// Core's `session.closed {reason: "close"}` event at the next sequence.
    pub event: Value,
    /// The keyed close whose result this commit records.
    pub operation: Option<CloseIntent>,
}

/// Whether `Closed` committed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClosedOutcome {
    /// Committed, with the close result derived in the transaction.
    Closed(Value),
    /// Refused, not failed: a turn of the session is queued or running.
    Unfinished,
}

/// Which mutation a keyed operation row belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OperationVerb {
    /// A keyed `resume`.
    Resume,
    /// A keyed `close`.
    Close,
    /// A keyed `steer`.
    Steer,
}

/// A keyed steer's intent row (C1 §3, §3.4): written before its input goes
/// to the driver, with no result until its outcome is recorded.
pub struct SteerIntent {
    /// Steered session.
    pub session_id: SessionId,
    /// Caller key, unique per session.
    pub op_key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
}

/// A keyed steer's outcome, recorded once on its intent row: the reply its
/// repeats replay (C1 §3.4).
pub struct SteerOutcome {
    /// The steer's key.
    pub op_key: String,
    /// The stored reply.
    pub result: Value,
}

/// A keyed operation row: a close's or a steer's may have no result yet
/// (design §4, C1 §3.4).
pub struct KeyedOperation {
    /// The keyed mutation.
    pub verb: OperationVerb,
    /// Retry identity recorded with the key.
    pub identity: Identity,
    /// Committed result; `None` while a close or a steer is in progress.
    pub result: Option<Value>,
}

/// A queued turn failed without agent I/O (design §7.2 row 2, §7.3):
/// `turn.submitted` and `turn.ended` in one transaction.
pub struct SubmitFailedRecord {
    /// Owning session.
    pub session_id: SessionId,
    /// The queued turn.
    pub turn: TurnNumber,
    /// Canonical `turn.submitted` at the session's next sequence; its `at`
    /// becomes `submitted_at`.
    pub submitted: Value,
    /// Canonical `turn.ended` right after it.
    pub ended: Value,
    /// The `failed` terminal envelope.
    pub envelope: Value,
    /// The turn's notice, as [`TerminalRecord::notice`].
    pub notice: Option<Value>,
}

/// Most queued cancellations one latch batch carries (design §7.4).
pub const FAILURE_BATCH_CANCELLATIONS: usize = 8;

/// The latch's failure-resolution batch (design §7.4): one running turn's
/// terminal and its session's queued cancellations, in one transaction.
pub struct FailureResolutionRecord {
    /// The affected running turn's terminal.
    pub terminal: TerminalRecord,
    /// At most [`FAILURE_BATCH_CANCELLATIONS`] `queued → cancelled` records
    /// of the same session, sequenced after the terminal.
    pub cancellations: Vec<TerminalRecord>,
}

/// A turn with durable submission intent and no terminal, as a crashed daemon
/// left it; recovery resolves it before admission.
pub struct UnfinishedTurn {
    /// Owning session.
    pub session_id: SessionId,
    /// One-based turn number.
    pub turn: TurnNumber,
    /// Durable submission time.
    pub submitted_at: String,
    /// Recorded vendor acceptance correlation, if acceptance committed.
    pub correlation: Option<String>,
    /// The turn's frozen effective values, as stored: Core decodes them,
    /// and refuses text that does not decode, naming the turn and the
    /// cause (critical r1 #10, r2 #10).
    pub effective: String,
    /// The recorded `vendor_version` and `version_status` of the instance
    /// that accepted the turn (C1 §3.7); `None` before an acceptance
    /// recorded one.
    pub instance: Option<InstanceRecord>,
    /// The server anchor the turn's link names (runtime §6
    /// `server_turns`); `None` for a per-turn route, or a server-route
    /// turn that sent nothing.
    pub server_anchor: Option<String>,
}

/// One turn's link to the server anchor it may have left work on (runtime
/// §6 `server_turns`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerLink {
    /// The linked turn's session.
    pub session_id: SessionId,
    /// The linked turn.
    pub turn: TurnNumber,
    /// The server anchor.
    pub anchor_id: String,
}

/// Most turns one [`ProcessJournal::server_links`] read names (runtime §6).
pub const SERVER_LINKS_LIMIT: usize = 256;

/// A committed anchor and its owner; no marker, identity or control path.
pub struct AnchorOwner {
    /// Opaque committed anchor identifier.
    pub anchor_id: String,
    /// The owning turn or server.
    pub owner: ProcessOwner,
    /// A `Turn` owner is still `running`: recovery resolves it. Always
    /// false for a `Server` owner, which no turn owns.
    pub turn_running: bool,
    /// The anchor's last committed launch phase (design §9); `None` when the
    /// stored phase is unreadable, which Host reconciliation then reports.
    pub phase: Option<AnchorPhase>,
}

/// The anchors committed when [`Store::anchor_cohort`] read it, as a bound
/// for later anchor reads (design §8): a read bounded by it never returns
/// an anchor committed afterwards. Anchors are rows of a rowid table that
/// VIA never deletes, replaces or vacuums, so SQLite gives every later
/// insert a rowid above the largest one here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnchorCohort(i64);

/// Largest anchor page one read returns; callers page with a cursor.
pub const ANCHOR_PAGE_LIMIT: u32 = 256;

/// One durable event returned in sequence order.
pub struct StoredEvent {
    /// Dense per-session sequence.
    pub seq: u64,
    /// Canonical event document.
    pub event: Value,
}

/// Largest `events` or `list` page, encoded (design §4.3, §6.8).
pub const PAGE_MAX: usize = 1024 * 1024;

/// Room [`PAGE_MAX`] leaves for a page's members besides its array.
const PAGE_WRAPPER: usize = 512;

/// Most sequence numbers one `events` page scans, and most sessions one
/// `list` page examines (design §4.3, §6.8).
const PAGE_SCAN: u64 = 1000;

/// An `events` page request (design §4.3): the window `after < seq ≤
/// after + 1000`, the `turn` and `types` predicates and the match limit.
#[derive(Clone, Debug)]
pub struct EventsQuery {
    /// The session whose events are read.
    pub session: SessionId,
    /// Only this turn's events; `None` reads the whole session.
    pub turn: Option<TurnNumber>,
    /// The page starts after this sequence.
    pub after: u64,
    /// Most events returned, 1 to 1000.
    pub limit: u32,
    /// Only these event types; empty reads every type.
    pub types: Vec<String>,
}

/// One `events` page (design §4.3).
#[derive(Clone, Debug)]
pub struct EventsPage {
    /// The events as one JSON array text, the stored documents in `seq`
    /// order; at most [`PAGE_MAX`] less the page's other members.
    pub events: String,
    /// The last sequence scanned; the next page's `after`.
    pub next_after: u64,
    /// Whether events after `next_after` exist, read in the same request.
    pub more: bool,
}

/// What an `events` read found.
#[derive(Clone, Debug)]
pub enum EventsRead {
    /// The page.
    Page(EventsPage),
    /// The session does not exist.
    SessionNotFound,
    /// The session exists but the addressed turn does not.
    TurnNotFound,
}

/// A `list` page request (design §6.8): sessions whose `ord` is below
/// `before`, newest first, with filters applied to each row in order.
#[derive(Clone, Debug)]
pub struct ListQuery {
    /// Only sessions created before this ordinal; `None` starts at the newest.
    pub before: Option<u64>,
    /// Only sessions in this state.
    pub state: Option<String>,
    /// Only sessions of this harness.
    pub harness: Option<String>,
    /// Only sessions with this label.
    pub label: Option<String>,
    /// Only sessions whose latest durable event is at or after this Unix ms.
    pub since_ms: Option<i64>,
    /// Most sessions returned, 1 to 200.
    pub limit: u32,
    /// Only the direct children of this node (ownership §3.11).
    pub parent: Option<Node>,
    /// Only the sessions of this root's tree, closed ones included.
    pub root: Option<RootId>,
}

/// One session in a `list` page (design §4.5).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionSummary {
    /// The session.
    pub session_id: SessionId,
    /// `active`, `idle` or `closed`.
    pub state: String,
    /// `open` or `closing`.
    pub admission: String,
    /// The frozen harness.
    pub harness: String,
    /// The frozen model, if any.
    pub model: Option<String>,
    /// The caller's label, if any.
    pub label: Option<String>,
    /// Creation time, Unix ms.
    pub created_ms: i64,
    /// Time of the latest durable event, Unix ms.
    pub last_active_ms: i64,
    /// Its owner, a root or session id; `None` outside every tree
    /// (ownership §3.11).
    pub parent: Option<String>,
    /// Its depth; 0 outside every tree.
    pub depth: u32,
}

/// One `list` page (design §6.8).
#[derive(Clone, Debug)]
pub struct ListPage {
    /// Matching sessions, newest first.
    pub sessions: Vec<SessionSummary>,
    /// The `ord` of the last session examined; `None` once the oldest was.
    pub next: Option<u64>,
}

/// Parses a C1 time, strictly `YYYY-MM-DDTHH:MM:SS.mmmZ` as events carry
/// it, to Unix milliseconds (design §6.6); anything else is `Constraint`.
pub fn at_ms(at: &str) -> Result<i64, StoreError> {
    sql::at_ms(at)
}

/// Where a turn's evidence is (design §4.4, §6.7): the selected turn, its
/// folder relative to the State directory (`None` for a turn never
/// submitted) and the session's vendor identity and transcript hint.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvidenceRefs {
    /// The selected turn; `None` when the session has no such turn.
    pub turn: Option<TurnNumber>,
    /// `turns.evidence_dir`, relative to the State directory.
    pub evidence_dir: Option<String>,
    /// The session's confirmed vendor session ID.
    pub vendor_session_id: Option<String>,
    /// The route's path hint for the vendor transcript; never opened.
    pub transcript_hint: Option<String>,
    /// The path of the structured-output file the turn's committed
    /// envelope names (C1 §3.12, §5), when it names one.
    pub structured_output_file: Option<String>,
}

/// Full Host-created anchor intent, before process creation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnchorIntent {
    /// Internal anchor identifier.
    pub anchor_id: String,
    /// Fresh immutable launch generation.
    pub generation: String,
    /// Private marker, never inherited by the vendor.
    pub marker: String,
    /// Exact private control socket path validated by Host.
    pub socket_path: PathBuf,
    /// The owning turn, or the shared server (runtime §5 AR6).
    pub owner: ProcessOwner,
    /// User ID at intent creation.
    pub uid: u32,
    /// Boot identifier at intent creation.
    pub boot_id: String,
    /// PID namespace identifier at intent creation.
    pub pid_namespace: String,
}

/// Native identity verified after Host starts its anchor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnchorIdentity {
    /// Anchor process ID.
    pub pid: u32,
    /// Host-created process group ID.
    pub pgid: u32,
    /// Anchor user ID.
    pub uid: u32,
    /// Boot identifier.
    pub boot_id: String,
    /// PID namespace identifier.
    pub pid_namespace: String,
    /// Kernel process start ticks.
    pub start_ticks: u64,
    /// Private marker from the anchor, never a vendor marker.
    pub marker: String,
}

/// Anchor's irreversible launch phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnchorPhase {
    /// Intent committed, no verified process identity yet.
    Intent,
    /// Full identity committed, ARM not yet authorized.
    Identified,
    /// ARM intent committed; ARM may have been sent once.
    ArmIntent,
}

impl AnchorPhase {
    fn parse(value: &str) -> Result<Self, StoreError> {
        match value {
            "intent" => Ok(Self::Intent),
            "identified" => Ok(Self::Identified),
            "arm_intent" => Ok(Self::ArmIntent),
            _ => Err(StoreError::CorruptEvidence),
        }
    }
}

/// Positive commit receipt for a newly created anchor intent.
pub struct AnchorIntentReceipt {
    /// Version to compare on the next identity mutation.
    pub record_version: u64,
}

/// Evidence of a group's absence: a non-signalling, same-boot group query,
/// or an anchor recorded in an earlier boot (runtime §5.2).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GroupAbsenceRecord {
    /// Persisted anchor identifier.
    pub anchor_id: String,
    /// Persisted immutable generation.
    pub generation: String,
    /// The intent's and identity's boot identifier: the current one for a
    /// group query, an earlier one for a proof by the boot change.
    pub boot_id: String,
    /// The intent's and identity's PID namespace.
    pub pid_namespace: String,
    /// The group proved absent.
    pub pgid: u32,
    /// Observation timestamp for evidence.
    pub observed_at: String,
    /// The full identity Host verified and probed with. An anchor still at
    /// `intent` phase records it with the proof (design §7.2 row 4); for a
    /// later phase it must equal the committed identity.
    pub identity: Option<AnchorIdentity>,
}

/// Durable anchor snapshot used by Host recovery.
pub struct AnchorRecord {
    /// Original intent.
    pub intent: AnchorIntent,
    /// Full identity when verified and committed.
    pub identity: Option<AnchorIdentity>,
    /// Last committed launch phase.
    pub phase: AnchorPhase,
    /// Current compare-and-set version.
    pub record_version: u64,
    /// Vendor child PID as evidence, never signalling authority.
    pub vendor_pid: Option<u32>,
    /// Positive group absence evidence when committed.
    pub absence: Option<GroupAbsenceRecord>,
}

/// The observer a Store calls on SQLite corruption on a read (design
/// §7.1), registered once by its owner. Store names no caller type: the
/// observer is a plain callback.
type ReadObserver = Box<dyn Fn() + Send + Sync>;

/// Where the SQLite worker finds the read-corruption observer; unset until
/// the owner registers one, then fixed.
#[derive(Clone, Default)]
pub(crate) struct ReadCorruption(Arc<OnceLock<ReadObserver>>);

impl ReadCorruption {
    /// Runs the registered observer, if any, on the worker's thread. The
    /// worker calls it before it sends a read reply carrying
    /// [`StoreError::Corrupt`], so the caller receives the reply only after
    /// the observer returned.
    pub(crate) fn report(&self) {
        if let Some(observer) = self.0.get() {
            observer();
        }
    }
}

/// Owns the single SQLite writer and the evidence root.
pub struct Store {
    client: StoreClient,
    writer_join: Option<JoinHandle<()>>,
    /// Sessions not closed when the Store opened (Task 4 design §11.2).
    open_sessions: u64,
    /// Read by the SQLite worker; set once by [`Store::on_read_corruption`].
    read_corruption: ReadCorruption,
    /// Read by the SQLite worker; set once by [`Store::set_deadline_clock`].
    deadline_clock: Arc<std::sync::OnceLock<DeadlineClock>>,
    /// Released after `Drop` joined the workers: the last field.
    _lock: StoreLock,
}

/// One unopened pair of Store capabilities passed intact to Wire bootstrap.
pub struct RuntimeResources {
    evidence: EvidenceRoot,
    journal: ProcessJournal,
}

impl RuntimeResources {
    /// Consumes the bundle at the architectural Wire bootstrap boundary.
    pub fn into_wire_parts(self) -> (EvidenceRoot, ProcessJournal) {
        (self.evidence, self.journal)
    }
}

/// Host-only process journal port over Store's bounded writer: its requests
/// join the Internal lane and never wait for room (design §6.1).
#[derive(Clone)]
pub struct ProcessJournal {
    lanes: Arc<Lanes>,
}

/// Bounded asynchronous access to the sole SQLite connection. A handle's
/// requests join one lane: Internal by default, or the one
/// [`StoreClient::public`], [`StoreClient::lifecycle`] or
/// [`StoreClient::latch`] names (design §6.1).
#[derive(Clone)]
pub struct StoreClient {
    lanes: Arc<Lanes>,
    lane: Lane,
    evidence: EvidenceRoot,
    blobs: Blobs,
    /// The State directory, whose filesystem the disk floor reads (§5.3).
    state: Arc<Path>,
    /// Set by the SQLite thread while the WAL is at `wal.max` (§5.4).
    wal_full: Arc<AtomicBool>,
    /// The writer's commit counter ([`StoreClient::subscribe_commits`]).
    commits: watch::Receiver<u64>,
}

/// One request for the SQLite writer.
pub(crate) enum Command {
    Spawn(
        SpawnRecord,
        Option<SpawnKey>,
        Option<ChildSpawn>,
        oneshot::Sender<Result<TreeReceipt<ReceiptRecord>, StoreError>>,
    ),
    SpawnKey(
        String,
        oneshot::Sender<Result<Option<StoredSpawnKey>, StoreError>>,
    ),
    Resume(
        ResumeRecord,
        Option<TreeGuard>,
        oneshot::Sender<Result<TreeReceipt<()>, StoreError>>,
    ),
    Operation(
        SessionId,
        String,
        oneshot::Sender<Result<Option<OperationRecord>, StoreError>>,
    ),
    Snapshot(
        SessionId,
        oneshot::Sender<Result<Option<SessionSnapshot>, StoreError>>,
    ),
    QueuedTurn(
        SessionId,
        TurnNumber,
        oneshot::Sender<Result<Option<QueuedTurn>, StoreError>>,
    ),
    NextSeq(SessionId, oneshot::Sender<Result<Option<u64>, StoreError>>),
    Predecessors(
        SessionId,
        TurnNumber,
        oneshot::Sender<Result<Predecessors, StoreError>>,
    ),
    Submission(
        SubmissionRecord,
        oneshot::Sender<Result<Submitted, StoreError>>,
    ),
    Acceptance(AcceptanceRecord, oneshot::Sender<Result<(), StoreError>>),
    Event(EventRecord, oneshot::Sender<Result<(), StoreError>>),
    SessionEvent(SessionEventRecord, oneshot::Sender<Result<(), StoreError>>),
    Steps(StepsRecord, oneshot::Sender<Result<(), StoreError>>),
    Status(
        StatusQuery,
        oneshot::Sender<Result<Option<SessionStatus>, StoreError>>,
    ),
    Terminal(
        TerminalRecord,
        TerminalExtras,
        oneshot::Sender<Result<(), StoreError>>,
    ),
    Closing(
        ClosingRecord,
        oneshot::Sender<Result<ClosingOutcome, StoreError>>,
    ),
    Closed(
        ClosedRecord,
        oneshot::Sender<Result<ClosedOutcome, StoreError>>,
    ),
    CloseResult(
        SessionId,
        oneshot::Sender<Result<Option<Value>, StoreError>>,
    ),
    ClosingSessions(
        Option<SessionId>,
        u32,
        oneshot::Sender<Result<Vec<SessionId>, StoreError>>,
    ),
    KeyedOperation(
        SessionId,
        String,
        oneshot::Sender<Result<Option<KeyedOperation>, StoreError>>,
    ),
    SteerIntent(SteerIntent, oneshot::Sender<Result<(), StoreError>>),
    SteerOutcome(
        SessionId,
        SteerOutcome,
        oneshot::Sender<Result<(), StoreError>>,
    ),
    SteerIntentsResolved(Value, oneshot::Sender<Result<u64, StoreError>>),
    SubmitFailed(SubmitFailedRecord, oneshot::Sender<Result<(), StoreError>>),
    TreeExpiry(
        TerminalRecord,
        oneshot::Sender<Result<TreeExpiry, StoreError>>,
    ),
    TreeExpirable(
        RootId,
        oneshot::Sender<Result<Vec<(SessionId, TurnNumber)>, StoreError>>,
    ),
    FailureResolution(
        FailureResolutionRecord,
        oneshot::Sender<Result<(), StoreError>>,
    ),
    ClosingTerminal(
        TerminalRecord,
        Value,
        oneshot::Sender<Result<bool, StoreError>>,
    ),
    SessionClosed(SessionId, Value, oneshot::Sender<Result<bool, StoreError>>),
    ResultText(
        SessionId,
        TurnNumber,
        oneshot::Sender<Result<Option<Box<RawValue>>, StoreError>>,
    ),
    TerminalFacts(
        SessionId,
        TurnNumber,
        oneshot::Sender<Result<Option<TerminalFacts>, StoreError>>,
    ),
    Revisable(
        SessionId,
        TurnNumber,
        oneshot::Sender<Result<Option<RevisableTurn>, StoreError>>,
    ),
    Revision(RevisionRecord, oneshot::Sender<Result<(), StoreError>>),
    Terminated(
        Vec<(SessionId, TurnNumber)>,
        oneshot::Sender<Result<Vec<(SessionId, TurnNumber)>, StoreError>>,
    ),
    Events(
        SessionId,
        u64,
        u32,
        oneshot::Sender<Result<Vec<StoredEvent>, StoreError>>,
    ),
    EventsPage(EventsQuery, oneshot::Sender<Result<EventsRead, StoreError>>),
    ListPage(ListQuery, oneshot::Sender<Result<ListPage, StoreError>>),
    EvidenceRefs(
        SessionId,
        Option<TurnNumber>,
        oneshot::Sender<Result<Option<EvidenceRefs>, StoreError>>,
    ),
    Unfinished(oneshot::Sender<Result<Vec<UnfinishedTurn>, StoreError>>),
    AnchorOwners(
        Option<String>,
        u32,
        Option<AnchorCohort>,
        oneshot::Sender<Result<Vec<AnchorOwner>, StoreError>>,
    ),
    UnprovenAnchors(
        Option<String>,
        u32,
        Option<AnchorCohort>,
        oneshot::Sender<Result<u64, StoreError>>,
    ),
    AnchorCohort(oneshot::Sender<Result<AnchorCohort, StoreError>>),
    QueuedTurns(
        Option<(SessionId, TurnNumber)>,
        u32,
        oneshot::Sender<Result<Vec<(SessionId, TurnNumber)>, StoreError>>,
    ),
    Authenticate(
        SessionId,
        [u8; 32],
        oneshot::Sender<Result<bool, StoreError>>,
    ),
    AnchorIntent(
        AnchorIntent,
        oneshot::Sender<CommitOutcome<AnchorIntentReceipt>>,
    ),
    AnchorIdentified(
        String,
        String,
        u64,
        AnchorIdentity,
        oneshot::Sender<CommitOutcome<u64>>,
    ),
    ArmIntent(String, String, u64, oneshot::Sender<CommitOutcome<u64>>),
    VendorFacts(String, String, u32, oneshot::Sender<CommitOutcome<()>>),
    GroupAbsence(GroupAbsenceRecord, oneshot::Sender<CommitOutcome<()>>),
    AnchorRecords(
        AnchorQuery,
        oneshot::Sender<Result<Vec<AnchorRecord>, StoreFailureKind>>,
    ),
    ServerTurn(
        String,
        SessionId,
        TurnNumber,
        oneshot::Sender<CommitOutcome<()>>,
    ),
    ServerLinks(
        Vec<(SessionId, TurnNumber)>,
        oneshot::Sender<Result<Vec<ServerLink>, StoreFailureKind>>,
    ),
    SessionAnchorsUnproven(SessionId, oneshot::Sender<Result<bool, StoreFailureKind>>),
    VerifyBlobs(oneshot::Sender<Result<(), StoreError>>),
    SweepBlobs(oneshot::Sender<Result<u64, StoreError>>),
    RootOpen(
        RootRecord,
        Option<RootKey>,
        oneshot::Sender<Result<ReceiptRecord, StoreError>>,
    ),
    RootKey(
        String,
        oneshot::Sender<Result<Option<StoredRootKey>, StoreError>>,
    ),
    Root(RootId, oneshot::Sender<Result<Option<RootRow>, StoreError>>),
    RootStatus(
        RootId,
        oneshot::Sender<Result<Option<RootStatus>, StoreError>>,
    ),
    AuthenticateNode(
        Node,
        [u8; 32],
        oneshot::Sender<Result<Option<bool>, StoreError>>,
    ),
    SessionTree(
        SessionId,
        oneshot::Sender<Result<Option<SessionTree>, StoreError>>,
    ),
    MailPage(
        MailQuery,
        oneshot::Sender<Result<Option<MailPage>, StoreError>>,
    ),
    MailAck(Node, u64, oneshot::Sender<Result<MailCursor, StoreError>>),
    TreeOp(TreeOpIntent, oneshot::Sender<Result<TreeOpRow, StoreError>>),
    TreeOpEscalation(
        TreeOpId,
        CloseMode,
        i64,
        oneshot::Sender<Result<TreeOpRow, StoreError>>,
    ),
    TreeOpDone(
        TreeOpId,
        Value,
        i64,
        oneshot::Sender<Result<(), StoreError>>,
    ),
    RootClosed(RootClosure, oneshot::Sender<Result<(), StoreError>>),
    TreeOpRead(
        TreeOpLookup,
        oneshot::Sender<Result<Option<TreeOpRow>, StoreError>>,
    ),
    OpenTreeOps(
        Option<RootId>,
        u32,
        oneshot::Sender<Result<Vec<TreeOpRow>, StoreError>>,
    ),
    CleanupEvidence(
        Node,
        EvidenceScope,
        oneshot::Sender<Result<CleanupEvidence, StoreError>>,
    ),
    TreeSettle(
        Node,
        oneshot::Sender<Result<Option<TreeSettle>, StoreError>>,
    ),
    TargetTurns(
        Vec<(SessionId, TurnNumber)>,
        oneshot::Sender<Result<Vec<TargetTurn>, StoreError>>,
    ),
}

/// A `session_status` request: the session, the turn param, and the step
/// page's cursor and size.
pub(crate) struct StatusQuery {
    session: SessionId,
    turn: Option<TurnNumber>,
    after_step: u32,
    limit: u32,
}

/// A request's size for its lane and the transaction cap (design §6.4).
struct Size {
    /// Encoded variable payload plus [`REQUEST_OVERHEAD`].
    bytes: usize,
    /// The one terminal envelope the cap does not count.
    envelope: usize,
    /// Events the request commits.
    events: usize,
}

impl Size {
    /// Within the cap: at most 128 events and 1 MiB of payload besides one
    /// envelope of at most `ENVELOPE_MAX`.
    fn within_cap(&self) -> bool {
        self.events <= TRANSACTION_EVENTS
            && self.envelope <= ENVELOPE_MAX
            && self.bytes - self.envelope - REQUEST_OVERHEAD <= TRANSACTION_BYTES
    }
}

/// Counts bytes written through it.
struct Counting(usize);

impl std::io::Write for Counting {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The encoded length of `value`, as the writer binds it.
fn encoded(value: &Value) -> usize {
    let mut counting = Counting(0);
    // Encoding a `Value` into a counter cannot fail.
    let _ = serde_json::to_writer(&mut counting, value);
    counting.0
}

impl TerminalRecord {
    /// Payload bytes besides its envelope, and the envelope's.
    fn sizes(&self) -> (usize, usize) {
        (
            self.session_id.as_str().len()
                + encoded(&self.event)
                + self.notice.as_ref().map_or(0, encoded),
            encoded(&self.envelope),
        )
    }
}

impl SteerOutcome {
    /// Payload bytes, as the writer binds them.
    fn size(&self) -> usize {
        self.op_key.len() + encoded(&self.result)
    }
}

impl AnchorIdentity {
    fn bytes(&self) -> usize {
        self.boot_id.len() + self.pid_namespace.len() + self.marker.len()
    }
}

impl Command {
    /// What the request binds (design §6.4): an exhaustive match, so a new
    /// command must say its size.
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive match over every command"
    )]
    fn size(&self) -> Size {
        let (payload, envelope, events) = match self {
            Self::Spawn(record, key, child, _) => (
                record.session_id.as_str().len()
                    + encoded(&record.receipt)
                    + encoded(&record.params)
                    + record.prompt.bytes()
                    + encoded(&record.effective)
                    + encoded(&record.initial_event)
                    + key.as_ref().map_or(0, |key| key.key.len())
                    + child.as_ref().map_or(0, ChildSpawn::bytes),
                0,
                1,
            ),
            Self::SpawnKey(key, _) | Self::RootKey(key, _) => (key.len(), 0, 0),
            Self::Resume(record, guard, _) => (
                record.session_id.as_str().len()
                    + guard.as_ref().map_or(0, TreeGuard::bytes)
                    + record.prompt.bytes()
                    + encoded(&record.effective)
                    + encoded(&record.event)
                    + record.operation.as_ref().map_or(0, |operation| {
                        operation.op_key.len() + encoded(&operation.result)
                    }),
                0,
                1,
            ),
            Self::Operation(session, key, _) | Self::KeyedOperation(session, key, _) => {
                (session.as_str().len() + key.len(), 0, 0)
            }
            Self::Snapshot(session, _)
            | Self::QueuedTurn(session, _, _)
            | Self::NextSeq(session, _)
            | Self::Predecessors(session, _, _)
            | Self::CloseResult(session, _)
            | Self::ResultText(session, _, _)
            | Self::TerminalFacts(session, _, _)
            | Self::Revisable(session, _, _)
            | Self::Events(session, _, _, _)
            | Self::EvidenceRefs(session, _, _)
            | Self::Authenticate(session, _, _)
            | Self::SessionAnchorsUnproven(session, _)
            | Self::SessionTree(session, _) => (session.as_str().len(), 0, 0),
            Self::Status(query, _) => (query.session.as_str().len(), 0, 0),
            Self::EventsPage(query, _) => (
                query.session.as_str().len() + query.types.iter().map(String::len).sum::<usize>(),
                0,
                0,
            ),
            Self::ListPage(query, _) => (
                [&query.state, &query.harness, &query.label]
                    .iter()
                    .map(|member| member.as_ref().map_or(0, String::len))
                    .sum::<usize>()
                    + query.parent.as_ref().map_or(0, |node| node.as_str().len())
                    + query.root.as_ref().map_or(0, |root| root.as_str().len()),
                0,
                0,
            ),
            Self::Steps(record, _) => (
                record.session_id.as_str().len() + 32 * record.rows.len(),
                0,
                0,
            ),
            Self::Submission(record, _) => (
                record.session_id.as_str().len() + encoded(&record.event),
                0,
                1,
            ),
            Self::Acceptance(record, _) => (
                record.session_id.as_str().len()
                    + record.correlation.len()
                    + encoded(&record.event)
                    + record.adapter_version.as_ref().map_or(0, String::len)
                    + record.instance.as_ref().map_or(0, |instance| {
                        instance.vendor_version.as_ref().map_or(0, String::len)
                    }),
                0,
                1,
            ),
            Self::Event(record, _) => (
                record.session_id.as_str().len()
                    + encoded(&record.event)
                    + record.steer.as_ref().map_or(0, SteerOutcome::size),
                0,
                1,
            ),
            Self::SessionEvent(record, _) => (
                record.session_id.as_str().len()
                    + record.event.as_ref().map_or(0, encoded)
                    + record.identity.as_ref().map_or(0, |identity| {
                        identity.vendor_session_id.len()
                            + identity.transcript.as_ref().map_or(0, String::len)
                    })
                    + record.steer.as_ref().map_or(0, SteerOutcome::size),
                0,
                1,
            ),
            Self::SteerIntent(intent, _) => {
                (intent.session_id.as_str().len() + intent.op_key.len(), 0, 0)
            }
            Self::SteerOutcome(session, outcome, _) => {
                (session.as_str().len() + outcome.size(), 0, 0)
            }
            Self::SteerIntentsResolved(result, _) | Self::TreeOpDone(_, result, _, _) => {
                (encoded(result), 0, 0)
            }
            Self::Terminal(record, _, _) | Self::TreeExpiry(record, _) => {
                let (payload, envelope) = record.sizes();
                (payload, envelope, 1)
            }
            Self::Revision(record, _) => {
                let (payload, envelope) = record.sizes();
                (payload, envelope, 1)
            }
            Self::Closing(record, _) => (
                record.session_id.as_str().len()
                    + record
                        .operation
                        .as_ref()
                        .map_or(0, |operation| operation.op_key.len()),
                0,
                0,
            ),
            Self::Closed(record, _) => (
                record.session_id.as_str().len()
                    + encoded(&record.event)
                    + record
                        .operation
                        .as_ref()
                        .map_or(0, |operation| operation.op_key.len()),
                0,
                1,
            ),
            Self::ClosingSessions(after, _, _) => {
                (after.as_ref().map_or(0, |after| after.as_str().len()), 0, 0)
            }
            Self::SubmitFailed(record, _) => (
                record.session_id.as_str().len()
                    + encoded(&record.submitted)
                    + encoded(&record.ended)
                    + record.notice.as_ref().map_or(0, encoded),
                encoded(&record.envelope),
                2,
            ),
            Self::FailureResolution(record, _) => {
                let (payload, envelope) = record.terminal.sizes();
                let cancellations: usize = record
                    .cancellations
                    .iter()
                    .map(|cancellation| {
                        let (payload, envelope) = cancellation.sizes();
                        payload + envelope
                    })
                    .sum();
                (
                    payload + cancellations,
                    envelope,
                    1 + record.cancellations.len(),
                )
            }
            Self::ClosingTerminal(record, closed, _) => {
                let (payload, envelope) = record.sizes();
                (payload + encoded(closed), envelope, 2)
            }
            Self::SessionClosed(session, closed, _) => {
                (session.as_str().len() + encoded(closed), 0, 1)
            }
            Self::Terminated(turns, _) => (
                turns
                    .iter()
                    .map(|(session, _)| session.as_str().len() + 4)
                    .sum(),
                0,
                0,
            ),
            Self::AnchorOwners(after, _, _, _) | Self::UnprovenAnchors(after, _, _, _) => {
                (after.as_ref().map_or(0, String::len), 0, 0)
            }
            Self::QueuedTurns(after, _, _) => (
                after
                    .as_ref()
                    .map_or(0, |(session, _)| session.as_str().len() + 4),
                0,
                0,
            ),
            Self::Unfinished(_)
            | Self::AnchorCohort(_)
            | Self::VerifyBlobs(_)
            | Self::SweepBlobs(_)
            | Self::TreeOpEscalation(..)
            | Self::OpenTreeOps(..) => (0, 0, 0),
            Self::AnchorIntent(intent, _) => (
                intent.anchor_id.len()
                    + intent.generation.len()
                    + intent.marker.len()
                    + intent.socket_path.as_os_str().len()
                    + match &intent.owner {
                        ProcessOwner::Turn { session_id, .. } => session_id.as_str().len(),
                        ProcessOwner::Server { server_id } => server_id.as_str().len(),
                    }
                    + intent.boot_id.len()
                    + intent.pid_namespace.len(),
                0,
                0,
            ),
            Self::AnchorIdentified(id, generation, _, identity, _) => {
                (id.len() + generation.len() + identity.bytes(), 0, 0)
            }
            Self::ArmIntent(id, generation, _, _) | Self::VendorFacts(id, generation, _, _) => {
                (id.len() + generation.len(), 0, 0)
            }
            Self::GroupAbsence(proof, _) => (
                proof.anchor_id.len()
                    + proof.generation.len()
                    + proof.boot_id.len()
                    + proof.pid_namespace.len()
                    + proof.observed_at.len()
                    + proof.identity.as_ref().map_or(0, AnchorIdentity::bytes),
                0,
                0,
            ),
            Self::AnchorRecords(query, _) => (
                query.after.as_ref().map_or(0, String::len)
                    + query.owner.as_ref().map_or(0, |owner| owner.as_str().len()),
                0,
                0,
            ),
            Self::ServerTurn(anchor_id, session, _, _) => {
                (anchor_id.len() + session.as_str().len() + 4, 0, 0)
            }
            Self::ServerLinks(turns, _) => (
                turns
                    .iter()
                    .map(|(session, _)| session.as_str().len() + 4)
                    .sum(),
                0,
                0,
            ),
            Self::RootOpen(record, key, _) => (
                record.bytes() + key.as_ref().map_or(0, |key| key.key.len()),
                0,
                0,
            ),
            Self::Root(root, _) | Self::RootStatus(root, _) | Self::TreeExpirable(root, _) => {
                (root.as_str().len(), 0, 0)
            }
            Self::AuthenticateNode(node, _, _)
            | Self::MailAck(node, _, _)
            | Self::CleanupEvidence(node, _, _)
            | Self::TreeSettle(node, _) => (node.as_str().len(), 0, 0),
            Self::TargetTurns(turns, _) => (
                turns
                    .iter()
                    .map(|(session, _)| session.as_str().len() + 4)
                    .sum(),
                0,
                0,
            ),
            Self::MailPage(query, _) => (query.owner.as_str().len(), 0, 0),
            Self::TreeOp(intent, _) => (intent.bytes(), 0, 0),
            Self::RootClosed(closure, _) => (closure.bytes(), 0, 0),
            Self::TreeOpRead(lookup, _) => (lookup.bytes(), 0, 0),
        };
        Size {
            bytes: payload + envelope + REQUEST_OVERHEAD,
            envelope,
            events,
        }
    }
}

/// One page of anchor records: after `after`, at most `limit`, optionally
/// only unproven ones, only one owner session's and only one cohort's.
pub(crate) struct AnchorQuery {
    after: Option<String>,
    limit: u32,
    unproven: bool,
    owner: Option<SessionId>,
    cohort: Option<AnchorCohort>,
}

/// `<state>/store.lock`, held for the life of the [`Store`] opened under
/// it: VIA's writer exclusion for the State directory (runtime §6.1). One
/// daemon holds it; a writer that ignores it is unsupported. It is bound to
/// that directory's identity (device and inode), so it opens no other.
pub struct StoreLock {
    _file: File,
    state: (u64, u64),
}

/// The filesystem identity of `state`: its device and inode.
fn directory_identity(state: &Path) -> Result<(u64, u64), StoreError> {
    let metadata = fs::metadata(state)
        .map_err(|error| StoreError::Open(format!("{}: {error}", state.display())))?;
    Ok((metadata.dev(), metadata.ino()))
}

impl StoreLock {
    /// Takes `<state>/store.lock` without waiting; [`StoreError::Open`]
    /// when another holder has it (the State directory is in use by another
    /// VIA daemon) or the lock file is unsafe.
    pub fn acquire(state: &Path) -> Result<Self, StoreError> {
        let path = state.join("store.lock");
        if let Ok(metadata) = fs::symlink_metadata(&path)
            && (!metadata.file_type().is_file()
                || metadata.uid() != current_uid()?
                || metadata.mode() & 0o777 != 0o600)
        {
            return Err(StoreError::Open(format!(
                "unsafe VIA lock file: {}",
                path.display()
            )));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
            .open(&path)
            .map_err(|error| StoreError::Open(format!("store.lock: {error}")))?;
        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                state: directory_identity(state)?,
            }),
            Err(fs::TryLockError::WouldBlock) => Err(StoreError::Open(
                "store.lock is held: the State directory is in use by another VIA daemon"
                    .to_owned(),
            )),
            Err(fs::TryLockError::Error(error)) => {
                Err(StoreError::Open(format!("store.lock: {error}")))
            }
        }
    }
}

/// The read-only connection that checks an existing Store before any
/// mutation (runtime §6, F11). It runs only under `lock`, so no VIA writer
/// can change the file meanwhile. With no `-wal` file every committed page
/// is in the main file, so it is read as immutable: a refused Store gets no
/// `-wal` or `-shm` sidecar. A `-wal` left by a crash is read through an
/// ordinary read-only connection, since `immutable` ignores the WAL
/// (sqlite.org/uri.html) and no read-only open reads a WAL without its
/// wal-index (sqlite.org/wal.html, "Read-Only Databases"). Limit: when the
/// `-shm` is missing, SQLite creates it in the State directory, even for a
/// Store it then refuses.
fn probe(db: &Path, _lock: &StoreLock) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    if Path::new(&wal).exists() {
        return Connection::open_with_flags(db, flags);
    }
    let mut uri = String::from("file:");
    for character in db.to_string_lossy().chars() {
        match character {
            '%' => uri.push_str("%25"),
            '?' => uri.push_str("%3f"),
            '#' => uri.push_str("%23"),
            other => uri.push(other),
        }
    }
    uri.push_str("?immutable=1");
    Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)
}

impl Store {
    /// Opens `<state>/store.sqlite3` under a [`StoreLock`] it takes first,
    /// refusing an unsafe, older or newer Store before mutation. Only a file
    /// this call creates is initialized.
    pub fn open(state: &Path) -> Result<Self, StoreError> {
        validate_state(state)?;
        Self::open_locked(state, StoreLock::acquire(state)?)
    }

    /// [`Store::open`] under `lock`, which the Store holds until it drops.
    /// A lock taken for another State directory is refused before the Store
    /// is read: it excludes no writer here.
    pub fn open_locked(state: &Path, lock: StoreLock) -> Result<Self, StoreError> {
        Self::open_with_limits(state, lock, WalLimits::default())
    }

    /// [`Store::open_locked`] with the WAL thresholds of daemon config
    /// (Task 4 design §5.4, §5.5).
    #[expect(
        clippy::too_many_lines,
        reason = "one linear open: schema checks, then the writer thread and the state it shares"
    )]
    pub fn open_with_limits(
        state: &Path,
        lock: StoreLock,
        wal: WalLimits,
    ) -> Result<Self, StoreError> {
        validate_state(state)?;
        if directory_identity(state)? != lock.state {
            return Err(StoreError::Open(format!(
                "store.lock was taken for another State directory than {}",
                state.display()
            )));
        }
        let db = state.join("store.sqlite3");
        let created = !db.exists();
        if !created {
            validate_regular(&db)?;
            let readonly =
                probe(&db, &lock).map_err(|error| StoreError::Open(error.to_string()))?;
            let version: i64 = readonly
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .map_err(|error| StoreError::Open(error.to_string()))?;
            check_schema_version(version, false)?;
            readonly
                .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
                .map_err(|error| StoreError::Open(error.to_string()))
                .and_then(|check| {
                    if check == "ok" {
                        Ok(())
                    } else {
                        Err(StoreError::Open("corrupt Store".to_owned()))
                    }
                })?;
        }
        // Design §7.2: the evidence root, validated as the State directory
        // is; a new one is made durable with one sync of the State directory.
        let evidence_dir = state.join("evidence");
        if fs::symlink_metadata(&evidence_dir).is_ok() {
            validate_state(&evidence_dir)?;
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&evidence_dir)
                .map_err(|error| StoreError::Open(error.to_string()))?;
            sync_dir(state).map_err(|error| StoreError::Open(error.to_string()))?;
        }
        // Design §6.5: `blobs/`, validated or created the same way.
        let blobs = Blobs::open(state)?;
        if created {
            // Exclusive (and never through a symlink): a file that appeared
            // since the check is not one VIA created.
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&db)
                .map_err(|error| StoreError::Open(error.to_string()))?;
        }
        let mut conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|error| StoreError::Open(error.to_string()))?;
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600))
            .map_err(|error| StoreError::Open(error.to_string()))?;
        configure(&mut conn, created, &wal)?;
        // Design §11.2: `Sessions.open` is seeded from the sessions not closed.
        let open_sessions = conn
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE state != 'closed'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(|error| StoreError::Open(error.to_string()))?;
        let wal_full = Arc::new(AtomicBool::new(false));
        let mut wal = disk::Wal::new(wal, &db, Arc::clone(&wal_full));
        wal.opened(&conn);
        let lanes = Arc::new(Lanes::default());
        let read_corruption = ReadCorruption::default();
        let observer = read_corruption.clone();
        let (writer_lanes, writer_blobs) = (Arc::clone(&lanes), blobs.clone());
        let deadline_clock = Arc::new(std::sync::OnceLock::new());
        let writer_clock = Arc::clone(&deadline_clock);
        // The writer thread owns the only sender: its end, unwinding
        // included, closes the channel and wakes every subscriber. The
        // sender drops after `writer_loop`'s death guard, so a woken
        // subscriber re-reads into a writer already marked dead.
        let (commit_signal, commits) = watch::channel(0_u64);
        let writer_join = thread::Builder::new()
            .name("via-store-sqlite".to_owned())
            .spawn(move || {
                writer_loop(
                    conn,
                    &writer_lanes,
                    &observer,
                    &writer_blobs,
                    wal,
                    &commit_signal,
                    &writer_clock,
                );
            })
            .map_err(|error| StoreError::Open(error.to_string()))?;
        Ok(Self {
            client: StoreClient {
                lanes,
                lane: Lane::Internal,
                evidence: EvidenceRoot::new(state, blobs.tasks.clone()),
                blobs,
                state: Arc::from(state),
                wal_full,
                commits,
            },
            writer_join: Some(writer_join),
            open_sessions: u64::try_from(open_sessions).unwrap_or(0),
            read_corruption,
            deadline_clock,
            _lock: lock,
        })
    }

    /// Registers the observer of SQLite corruption on any read (design
    /// §7.1): the SQLite worker calls it on its own thread before it sends a
    /// read reply carrying [`StoreError::Corrupt`], whichever client made the
    /// read. It must not block on this Store. Returns false, keeping the
    /// first, when one is already registered.
    pub fn on_read_corruption(&self, observer: impl Fn() + Send + Sync + 'static) -> bool {
        self.read_corruption.0.set(Box::new(observer)).is_ok()
    }

    /// Sets the tree deadline clock (ownership §6.3) the SQLite worker
    /// reads inside each deadline-bearing transaction. Returns false,
    /// keeping the first, when one is already set.
    pub fn set_deadline_clock(&self, clock: DeadlineClock) -> bool {
        self.deadline_clock.set(clock).is_ok()
    }

    /// Sessions whose state was not `closed` when the Store opened (Task 4
    /// design §11.2): the seed of Core's `Sessions.open` tally.
    pub fn open_sessions(&self) -> u64 {
        self.open_sessions
    }

    /// Returns a bounded, cloneable client for Core lifecycle operations.
    pub fn client(&self) -> StoreClient {
        self.client.clone()
    }

    /// Returns the unopened lower-layer bundle for Adapter and Route pass-through.
    pub fn runtime_resources(&self) -> RuntimeResources {
        RuntimeResources {
            evidence: self.client.evidence.clone(),
            journal: ProcessJournal {
                lanes: Arc::clone(&self.client.lanes),
            },
        }
    }

    /// Test builds: how many read requests the writer served (Task 4
    /// design §13.1 `Store::read_count()`).
    #[cfg(feature = "test-failpoints")]
    pub fn read_count(&self) -> u64 {
        self.client.lanes.reads()
    }

    /// Test builds: how many blob files this Store's handles created.
    #[cfg(feature = "test-failpoints")]
    pub fn blob_writes(&self) -> u64 {
        self.client.blobs.writes()
    }

    /// Test builds: blob steps the Store still owns, after reaping ended ones.
    #[cfg(feature = "test-failpoints")]
    pub fn blob_tasks(&self) -> usize {
        self.client.blobs.tasks.outstanding()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        // The admission fence (design §6.3): every request accepted before
        // it is served in lane order, then the writer ends.
        self.client.lanes.fence();
        if let Some(join) = self.writer_join.take() {
            let _ = join.join();
        }
        // Owned blob steps (coding-style §5): a bounded wait; the rest end
        // on their own, and final shutdown counts them through
        // `StoreClient::blob_tasks` as pending work.
        let _ = self.client.blobs.tasks.drain(crate::blob::BLOB_DRAIN);
    }
}

impl StoreClient {
    /// Test builds: how many blob files this client's Store created.
    #[cfg(feature = "test-failpoints")]
    pub fn blob_writes(&self) -> u64 {
        self.blobs.writes()
    }

    /// Test builds: how many read requests this client's Store writer
    /// served ([`Store::read_count`]).
    #[cfg(feature = "test-failpoints")]
    pub fn read_count(&self) -> u64 {
        self.lanes.reads()
    }

    fn on(&self, lane: Lane) -> Self {
        Self {
            lane,
            ..self.clone()
        }
    }

    /// This handle on the Public lane, for reads a C1 handler issues: a
    /// full lane refuses them `NotEnqueued`, which never latches.
    #[must_use]
    pub fn public(&self) -> Self {
        self.on(Lane::Public)
    }

    /// This handle on the Lifecycle lane, for final shutdown's pipeline.
    #[must_use]
    pub fn lifecycle(&self) -> Self {
        self.on(Lane::Lifecycle)
    }

    /// This handle on the Latch lane, for the failure-resolution unit.
    #[must_use]
    pub fn latch(&self) -> Self {
        self.on(Lane::Latch)
    }

    /// Test builds: the writer's lanes, for their accessors.
    #[cfg(feature = "test-failpoints")]
    pub fn lanes(&self) -> &Lanes {
        &self.lanes
    }

    /// The Store's owned blob steps, for final shutdown to count those
    /// still running after the Store is dropped.
    pub fn blob_tasks(&self) -> BlobTasks {
        self.blobs.tasks.clone()
    }

    /// Creates a new blob file for a request's large value (design §6.5),
    /// before `admission` is taken.
    pub async fn blob_writer(&self) -> Result<BlobWriter, StoreError> {
        self.blobs.writer().await
    }

    /// Runs one short blocking filesystem step for a request, such as a
    /// `cwd` check (Task 4 design §11.1), as a blob step: owned by the
    /// Store's blob task set until it ends and answered within 2 s.
    pub async fn blocking_step<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, StoreError> {
        self.blobs.tasks.run(work).await
    }

    /// Subscribes to the writer's commit signal (Task 4 design §4.1): it
    /// changes after each mutation the writer served, committed or not, and
    /// closes once the writer has ended, so `changed()` then returns `Err`.
    /// A change carries no fact: a waiter re-reads what it waits for.
    /// Subscribe before that read, so a commit after the read is never
    /// missed. Changes coalesce: a waiter that has not yet looked sees one
    /// change for any number of commits.
    pub fn subscribe_commits(&self) -> watch::Receiver<u64> {
        let mut commits = self.commits.clone();
        commits.mark_unchanged();
        commits
    }

    /// Whether the WAL is at `wal.max` (Task 4 design §5.4): new work is
    /// refused, and a queued turn fails `store` at its dispatch.
    pub fn wal_full(&self) -> bool {
        self.wal_full.load(Ordering::Acquire)
    }

    /// The free space of the State directory's filesystem (§5.3), read by
    /// one owned step on the blocking pool within 2 s. `held`, such as the
    /// caller's permit, is dropped when the read ends.
    pub async fn free_bytes(&self, held: impl Send + 'static) -> Result<u64, StoreError> {
        let state = Arc::clone(&self.state);
        self.disk_step(move || {
            let _held = held;
            disk::free_bytes(&state)
        })
        .await
    }

    /// The apparent length of VIA's data under the State directory (§5.3),
    /// one walk by an owned step on the blocking pool within 2 s. `held`,
    /// such as the caller's permit, is dropped when the walk ends.
    pub async fn data_bytes(&self, held: impl Send + 'static) -> Result<u64, StoreError> {
        let state = Arc::clone(&self.state);
        self.disk_step(move || {
            let _held = held;
            disk::data_bytes(&state)
        })
        .await
    }

    /// Runs `work` as an owned blob step (coding-style §5) answered within
    /// [`DISK_STEP`]; one that overran stays owned until it ends.
    async fn disk_step<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> std::io::Result<T> + Send + 'static,
    ) -> Result<T, StoreError> {
        let deadline = tokio::time::Instant::now() + DISK_STEP;
        match self.blobs.tasks.run_until(deadline, work).await? {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => Err(StoreError::Write(format!("disk step: {error}"))),
            None => Err(StoreError::Write("disk step exceeded 2 s".to_owned())),
        }
    }

    /// Copies a caller's prompt file into a new finished blob in one pass
    /// ending by `deadline` (Task 4 design §10.4), with no lock held.
    pub async fn copy_prompt_file(
        &self,
        path: std::path::PathBuf,
        deadline: tokio::time::Instant,
    ) -> Result<BlobRef, PromptFileError> {
        self.blobs
            .copy_file(path, deadline, crate::blob::PROMPT_MAX)
            .await
    }

    /// [`Self::copy_prompt_file`] for another caller's text file of at
    /// most `max` bytes, such as a spawn's `instructions {path}` (C1 §4).
    pub async fn copy_text_file(
        &self,
        path: std::path::PathBuf,
        deadline: tokio::time::Instant,
        max: u64,
    ) -> Result<BlobRef, PromptFileError> {
        self.blobs
            .copy_file(path, deadline, max.min(crate::blob::PROMPT_MAX))
            .await
    }

    /// Unlinks a finished blob after a commit known not to have happened;
    /// a lost discard is swept at the next start.
    pub async fn discard_blob(&self, blob: BlobRef) {
        self.blobs.discard(&blob).await;
    }

    /// Opens a finished blob for chunked reading.
    pub async fn blob_reader(&self, blob: &BlobRef) -> Result<BlobReader, StoreError> {
        self.blobs.reader(blob).await
    }

    /// Loads a prompt blob into one exact `String` with SHA-256 and UTF-8
    /// checks; a blob that differs from its record is `CorruptEvidence`.
    pub async fn load_prompt(&self, blob: &BlobRef) -> Result<String, StoreError> {
        self.blobs.load_text(blob).await
    }

    /// Checks every blob a row names, on the SQLite thread, before
    /// admission: a regular file of the recorded length and SHA-256, else
    /// `Corrupt` (design §6.5).
    pub async fn verify_blobs(&self) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::VerifyBlobs(reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Unlinks every blob no row names, on the SQLite thread, before
    /// admission; returns how many.
    pub async fn sweep_blobs(&self) -> Result<u64, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SweepBlobs(reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Atomically persists the receipt, handle hash, session and queued first turn.
    pub async fn commit_spawn(&self, record: SpawnRecord) -> Result<ReceiptRecord, StoreError> {
        self.commit_keyed_spawn(record, None).await
    }

    /// `commit_spawn` that also records the spawn's idempotency key, atomically.
    pub async fn commit_keyed_spawn(
        &self,
        record: SpawnRecord,
        key: Option<SpawnKey>,
    ) -> Result<ReceiptRecord, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Spawn(record, key, None, reply))?;
        untreed(receive.await.map_err(|_| StoreError::WriterLost)??)
    }

    /// Reads a committed spawn key.
    pub async fn spawn_key(&self, key: &str) -> Result<Option<StoredSpawnKey>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SpawnKey(key.to_owned(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Atomically commits a queued turn, its `turn.queued` event and any
    /// `op_key` result. Refuses a closed session or a turn that is not the next.
    pub async fn commit_resume(&self, record: ResumeRecord) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Resume(record, None, reply))?;
        untreed(receive.await.map_err(|_| StoreError::WriterLost)??)
    }

    /// Reads a session's committed `op_key` result.
    pub async fn operation(
        &self,
        session_id: &SessionId,
        op_key: &str,
    ) -> Result<Option<OperationRecord>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Operation(
            session_id.clone(),
            op_key.to_owned(),
            reply,
        ))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads the facts Core decides a new turn from; `None` for no such session.
    pub async fn session_snapshot(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<SessionSnapshot>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Snapshot(session_id.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a turn's prompt and `turn.queued` facts while it is still queued.
    pub async fn queued_turn(
        &self,
        session_id: &SessionId,
        turn: TurnNumber,
    ) -> Result<Option<QueuedTurn>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::QueuedTurn(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads the durable state of the turns before `turn`.
    pub async fn predecessors(
        &self,
        session_id: &SessionId,
        turn: TurnNumber,
    ) -> Result<Predecessors, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Predecessors(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads the session's durable next event sequence.
    pub async fn next_seq(&self, session_id: &SessionId) -> Result<Option<u64>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::NextSeq(session_id.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits submission intent before any agent I/O is authorized, unless
    /// the one submission gate (ownership §3.8, §6.3) refuses the turn,
    /// read inside the transaction on the deadline clock: its session is
    /// `closing`, or in the subtree of an open tree operation's node, or its
    /// tree's `deadline_at` has passed. A gated turn stays `queued`, with
    /// nothing written.
    pub async fn commit_submission(
        &self,
        record: SubmissionRecord,
    ) -> Result<Submitted, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Submission(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits acceptance with one vendor correlation.
    pub async fn commit_acceptance(&self, record: AcceptanceRecord) -> Result<(), StoreError> {
        if record.correlation.is_empty() || record.correlation.len() > 128 {
            return Err(StoreError::Constraint(
                "acceptance correlation must contain 1 to 128 bytes",
            ));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::Acceptance(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits one event at the next sequence of a turn that is still running.
    pub async fn commit_event(&self, record: EventRecord) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Event(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a durable session observation at the session's next sequence,
    /// whether or not a turn runs: between turns, the session drain's (C2
    /// §2). The event keeps its own `turn` and `late`. A closed session
    /// refuses it.
    pub async fn commit_session_event(&self, record: SessionEventRecord) -> Result<(), StoreError> {
        if record.identity.is_some() || record.event.is_none() {
            return Err(StoreError::Constraint(
                "a session event has its event and no identity",
            ));
        }
        self.send_session_event(record).await
    }

    /// Commits a confirmed identity's `session.opened`/`session.reopened` at
    /// the session's next sequence, and writes the identity into the
    /// session's columns in the same transaction (C1 §6.1); with no event,
    /// a repeated confirmation of the same connection generation, only the
    /// columns. A closed session refuses it.
    pub async fn commit_identity(&self, record: SessionEventRecord) -> Result<(), StoreError> {
        if record.identity.is_none() {
            return Err(StoreError::Constraint(
                "an identity commit needs the identity",
            ));
        }
        self.send_session_event(record).await
    }

    async fn send_session_event(&self, record: SessionEventRecord) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SessionEvent(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits completed step rows of a turn that is still running (Task 4
    /// design §3.2). Test builds: `store.commit.step` acts before the rows
    /// are sent, so a pause leaves the writer free and `fail_io` is a
    /// known failure that wrote nothing.
    pub async fn commit_steps(&self, record: StepsRecord) -> Result<(), StoreError> {
        #[cfg(feature = "test-failpoints")]
        crate::failpoint::hit_async("store.commit.step")
            .await
            .map_err(|error| StoreError::Write(error.to_string()))?;
        let (reply, receive) = oneshot::channel();
        self.send(Command::Steps(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// `status`'s one read (Task 4 design §4.2, §6.7): selects the turn
    /// (`turn`, else the running turn, else the latest) and returns the
    /// session's durable members and at most `limit` of that turn's step
    /// rows after `after_step`. `None` when the session does not exist.
    pub async fn session_status(
        &self,
        session_id: &SessionId,
        turn: Option<TurnNumber>,
        after_step: u32,
        limit: u32,
    ) -> Result<Option<SessionStatus>, StoreError> {
        let (reply, receive) = oneshot::channel();
        let query = StatusQuery {
            session: session_id.clone(),
            turn,
            after_step,
            limit: limit.min(STATUS_STEPS),
        };
        self.send(Command::Status(query, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Atomically commits a terminal envelope and final event.
    pub async fn commit_terminal(&self, record: TerminalRecord) -> Result<(), StoreError> {
        self.commit_terminal_with(record, TerminalExtras::default())
            .await
    }

    /// [`Self::commit_terminal`] that also records the turn's `cancel_cause`
    /// in the same transaction (design §10).
    pub async fn commit_terminal_with(
        &self,
        record: TerminalRecord,
        extras: TerminalExtras,
    ) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Terminal(record, extras, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits `Closing`: the session's `closing` gate and a keyed close's
    /// intent row, in one transaction. A closed session is refused
    /// ([`StoreError::Refused`]); one with open children writes nothing
    /// ([`ClosingOutcome::ChildrenOpen`], ownership §3.4), read in the same
    /// transaction, so a concurrent spawn under it either committed first
    /// or finds it closing; a session already closing only gains the
    /// intent row.
    pub async fn commit_closing(
        &self,
        record: ClosingRecord,
    ) -> Result<ClosingOutcome, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Closing(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits `Closed` for a durably `closing` session: `session.closed`,
    /// the closed state and the close result, derived in the transaction
    /// from the `cancelled` turns with `cancel_cause = 'close'` and the session's
    /// unproven groups, plus a keyed close's result. Refused, not failed,
    /// while a turn of the session is queued or running.
    pub async fn commit_closed(&self, record: ClosedRecord) -> Result<ClosedOutcome, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Closed(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a closed session's close result: the stored one, or for a
    /// session closed another way the result derived the same way. `None`
    /// while the session is not closed.
    pub async fn session_close_result(
        &self,
        session_id: &SessionId,
    ) -> Result<Option<Value>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::CloseResult(session_id.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one page of up to `limit` (1 to 256) durably `closing`, not yet
    /// closed sessions in id order after `after`, for restart (design §4).
    pub async fn closing_sessions_page(
        &self,
        after: Option<SessionId>,
        limit: u32,
    ) -> Result<Vec<SessionId>, StoreError> {
        if limit == 0 || limit > ANCHOR_PAGE_LIMIT {
            return Err(StoreError::Constraint(
                "closing page limit must be 1 to 256",
            ));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::ClosingSessions(after, limit, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a keyed operation row of any verb, including a close or a steer
    /// still in progress. [`Self::operation`] reports such a row's result as
    /// `null`.
    pub async fn keyed_operation(
        &self,
        session_id: &SessionId,
        op_key: &str,
    ) -> Result<Option<KeyedOperation>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::KeyedOperation(
            session_id.clone(),
            op_key.to_owned(),
            reply,
        ))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a keyed steer's intent row, with no result (C1 §3.4). A key
    /// the session already holds is refused ([`StoreError::Constraint`]).
    pub async fn commit_steer_intent(&self, intent: SteerIntent) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SteerIntent(intent, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Records a keyed steer's outcome alone on its open intent row (C1
    /// §3.4). A key with no steer intent row, or one already resolved, is
    /// refused ([`StoreError::Constraint`]) and nothing is written.
    pub async fn commit_steer_outcome(
        &self,
        session_id: &SessionId,
        outcome: SteerOutcome,
    ) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SteerOutcome(session_id.clone(), outcome, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Restart (C1 §3.4): records `result` as the outcome of every keyed
    /// steer intent row without one, in one transaction, and returns how
    /// many it resolved.
    pub async fn resolve_steer_intents(&self, result: Value) -> Result<u64, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SteerIntentsResolved(result, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Fails a queued turn without agent I/O: `turn.submitted` and a `failed`
    /// `turn.ended` in one transaction (design §7.2 row 2, §7.3).
    pub async fn commit_submit_failed(&self, record: SubmitFailedRecord) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SubmitFailed(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits the latch's failure-resolution batch in one transaction
    /// (design §7.4).
    pub async fn commit_failure_resolution(
        &self,
        record: FailureResolutionRecord,
    ) -> Result<(), StoreError> {
        if record.cancellations.len() > FAILURE_BATCH_CANCELLATIONS {
            return Err(StoreError::Constraint(
                "a failure batch carries at most 8 cancellations",
            ));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::FailureResolution(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Atomically commits a terminal envelope and final event, then the
    /// session-level `closed` event after it, and marks the session closed.
    /// While another turn of the session is queued or running the terminal
    /// commits alone: `Ok(false)` reports that the close was not written.
    pub async fn commit_closing_terminal(
        &self,
        record: TerminalRecord,
        closed: Value,
    ) -> Result<bool, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::ClosingTerminal(record, closed, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a session's `session.closed` event alone and marks it closed;
    /// `Ok(false)`, writing nothing, while the session is closed or holds
    /// queued or running work.
    pub async fn commit_session_closed(
        &self,
        session_id: &SessionId,
        closed: Value,
    ) -> Result<bool, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SessionClosed(session_id.clone(), closed, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a durable terminal envelope as its stored text, if one has
    /// committed (Task 4 design §6.7 `result_text`): checked as JSON, never
    /// built into a value, and written to a caller as stored.
    pub async fn result_text(
        &self,
        session_id: &SessionId,
        turn: TurnNumber,
    ) -> Result<Option<Box<RawValue>>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::ResultText(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a committed terminal's state and `cancel` with `json_extract`,
    /// without parsing the envelope (design §6.7); `None` before it commits.
    pub async fn terminal_facts(
        &self,
        session_id: &SessionId,
        turn: TurnNumber,
    ) -> Result<Option<TerminalFacts>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TerminalFacts(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads `turn` when a late vendor terminal may revise it (C1 §7.6):
    /// `unknown`, its envelope naming no vendor stop reason; `None`
    /// otherwise.
    pub async fn revisable(
        &self,
        session_id: &SessionId,
        turn: TurnNumber,
    ) -> Result<Option<RevisableTurn>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Revisable(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits the guarded revision batch of an `unknown` turn
    /// ([`RevisionRecord`]); a guard that does not hold is
    /// [`StoreError::Refused`].
    pub async fn commit_revision(&self, record: RevisionRecord) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Revision(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Returns those of at most 1000 `turns` whose terminal envelope has
    /// committed, in one Store operation.
    pub async fn terminated(
        &self,
        turns: Vec<(SessionId, TurnNumber)>,
    ) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
        if turns.len() > 1000 {
            return Err(StoreError::Constraint("at most 1000 turns per query"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::Terminated(turns, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads at most one bounded page of durable events.
    pub async fn events(
        &self,
        session_id: &SessionId,
        from_seq: u64,
        limit: u32,
    ) -> Result<Vec<StoredEvent>, StoreError> {
        if limit == 0 || limit > 1000 {
            return Err(StoreError::Constraint("event page limit must be 1 to 1000"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::Events(session_id.clone(), from_seq, limit, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one `events` page (design §4.3) in one read.
    pub async fn events_page(&self, query: EventsQuery) -> Result<EventsRead, StoreError> {
        if query.limit == 0 || query.limit > 1000 {
            return Err(StoreError::Constraint("event page limit must be 1 to 1000"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::EventsPage(query, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one `list` page (design §6.8) in one read.
    pub async fn list_page(&self, query: ListQuery) -> Result<ListPage, StoreError> {
        if query.limit == 0 || query.limit > 200 {
            return Err(StoreError::Constraint("list page limit must be 1 to 200"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::ListPage(query, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Returns at most 1000 turns that have submission intent but no terminal.
    pub async fn unfinished_turns(&self) -> Result<Vec<UnfinishedTurn>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Unfinished(reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Returns up to `limit` (at most `ANCHOR_PAGE_LIMIT`) committed anchors
    /// after the `after` anchor id with their owning turns, for recovery's
    /// coverage check; page with the last id until a short page.
    pub async fn anchor_owners_page(
        &self,
        after: Option<String>,
        limit: u32,
    ) -> Result<Vec<AnchorOwner>, StoreError> {
        self.anchor_owners(after, limit, None).await
    }

    /// [`Self::anchor_owners_page`] of the anchors in `cohort` only.
    pub async fn cohort_owners_page(
        &self,
        after: Option<String>,
        limit: u32,
        cohort: AnchorCohort,
    ) -> Result<Vec<AnchorOwner>, StoreError> {
        self.anchor_owners(after, limit, Some(cohort)).await
    }

    async fn anchor_owners(
        &self,
        after: Option<String>,
        limit: u32,
        cohort: Option<AnchorCohort>,
    ) -> Result<Vec<AnchorOwner>, StoreError> {
        if limit == 0 || limit > ANCHOR_PAGE_LIMIT {
            return Err(StoreError::Constraint("anchor page limit must be 1 to 256"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::AnchorOwners(after, limit, cohort, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads the cohort of every anchor committed so far (read-only).
    pub async fn anchor_cohort(&self) -> Result<AnchorCohort, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::AnchorCohort(reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Counts committed anchors after the `after` anchor id with no recorded
    /// absence proof, saturating at `limit`: the groups a recovery deadline
    /// left unread (design §11). One indexed query that reads at most
    /// `limit` entries; Core passes the slot pool, and since those holdings
    /// are never released during admission, a count saturated there holds
    /// the same permits as an exact one.
    pub async fn unproven_anchors_up_to(
        &self,
        after: Option<String>,
        limit: u32,
    ) -> Result<u64, StoreError> {
        self.unproven_anchors(after, limit, None).await
    }

    /// [`Self::unproven_anchors_up_to`] of the anchors in `cohort` only.
    pub async fn unproven_cohort_anchors_up_to(
        &self,
        after: Option<String>,
        limit: u32,
        cohort: AnchorCohort,
    ) -> Result<u64, StoreError> {
        self.unproven_anchors(after, limit, Some(cohort)).await
    }

    async fn unproven_anchors(
        &self,
        after: Option<String>,
        limit: u32,
        cohort: Option<AnchorCohort>,
    ) -> Result<u64, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::UnprovenAnchors(after, limit, cohort, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one page of up to `limit` (1 to 256) durable `queued` turns in
    /// `(session, turn)` order after `after`, for the restart handoff.
    pub async fn queued_turns_page(
        &self,
        after: Option<(SessionId, TurnNumber)>,
        limit: u32,
    ) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
        if limit == 0 || limit > ANCHOR_PAGE_LIMIT {
            return Err(StoreError::Constraint("queued page limit must be 1 to 256"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::QueuedTurns(after, limit, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads where a turn's evidence is (design §4.4, §6.7): `turn`, or
    /// with none the session's running turn, else its latest submitted
    /// turn, else its latest turn. `None` when the session does not exist.
    /// Reads no file.
    pub async fn evidence_refs(
        &self,
        session_id: &SessionId,
        turn: Option<TurnNumber>,
    ) -> Result<Option<EvidenceRefs>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::EvidenceRefs(session_id.clone(), turn, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Creates the turn's `final_text.txt` in its evidence folder (design
    /// §6.4) for the drive to append the final text to.
    pub async fn final_text_file(
        &self,
        session: &SessionId,
        turn: TurnNumber,
    ) -> Result<crate::FinalTextFile, StoreError> {
        crate::FinalTextFile::create(&self.evidence, self.blobs.tasks.clone(), session, turn).await
    }

    /// Writes the turn's structured output whole in its evidence folder
    /// and syncs it and the folder (C1 §5), before the commit that names
    /// it: `structured_output.json`, or for its `revision` a file of that
    /// revision's own name. A failure leaves no file to name.
    pub async fn write_structured_output(
        &self,
        (session, turn): (&SessionId, TurnNumber),
        revision: Option<u32>,
        encoded: Vec<u8>,
    ) -> Result<crate::StructuredOutputRef, StoreError> {
        let (evidence, tasks) = (&self.evidence, &self.blobs.tasks);
        crate::structured_output::write((evidence, tasks), (session, turn), revision, encoded).await
    }

    /// A stored relative evidence folder made absolute; no I/O. Core gets
    /// the path only, not the evidence capability.
    pub fn evidence_path(&self, relative: &str) -> PathBuf {
        self.evidence.absolute(relative)
    }

    /// Compares a Core-computed SHA-256 hash without receiving the plaintext handle.
    pub async fn authenticate(
        &self,
        session_id: &SessionId,
        hash: &[u8; 32],
    ) -> Result<bool, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Authenticate(session_id.clone(), *hash, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    fn send(&self, command: Command) -> Result<(), StoreError> {
        send_command(&self.lanes, self.lane, command)
    }
}

/// A receipt batch without a tree part is never refused for a tree reason:
/// its rule (ownership §7.1) is a constraint failure instead.
fn untreed<T>(receipt: TreeReceipt<T>) -> Result<T, StoreError> {
    match receipt {
        TreeReceipt::Committed(value) => Ok(value),
        TreeReceipt::Refused(_) => Err(StoreError::Constraint(
            "a receipt outside any tree met a tree rule",
        )),
    }
}

/// Pushes one request onto `lane` without blocking (design §6.1, §6.4): a
/// request over the transaction cap is refused before it is queued, and a
/// lifecycle batch is never split. The test-only
/// `store.request.not_enqueued` point reports a full lane.
fn send_command(lanes: &Lanes, lane: Lane, command: Command) -> Result<(), StoreError> {
    #[cfg(feature = "test-failpoints")]
    if crate::failpoint::hit("store.request.not_enqueued").is_err() {
        return Err(StoreError::NotEnqueued);
    }
    let size = command.size();
    if !size.within_cap() {
        return Err(StoreError::NotEnqueued);
    }
    lanes.push(lane, command, size.bytes)
}

impl ProcessJournal {
    /// Commits an immutable anchor intent before Host creates its process.
    pub async fn commit_anchor_intent(
        &self,
        intent: AnchorIntent,
    ) -> CommitOutcome<AnchorIntentReceipt> {
        let (reply, receive) = oneshot::channel();
        self.commit(Command::AnchorIntent(intent, reply), receive)
            .await
    }

    /// Commits full anchor identity with generation and version checks.
    pub async fn commit_anchor_identified(
        &self,
        anchor_id: &str,
        generation: &str,
        expected_version: u64,
        identity: AnchorIdentity,
    ) -> CommitOutcome<u64> {
        let (reply, receive) = oneshot::channel();
        let command = Command::AnchorIdentified(
            anchor_id.to_owned(),
            generation.to_owned(),
            expected_version,
            identity,
            reply,
        );
        self.commit(command, receive).await
    }

    /// Atomically records the irreversible ARM authorization before Host sends ARM once.
    pub async fn commit_arm_intent(
        &self,
        anchor_id: &str,
        generation: &str,
        expected_version: u64,
    ) -> CommitOutcome<u64> {
        let (reply, receive) = oneshot::channel();
        let command = Command::ArmIntent(
            anchor_id.to_owned(),
            generation.to_owned(),
            expected_version,
            reply,
        );
        self.commit(command, receive).await
    }

    /// Records vendor child facts as evidence, never as signalling authority.
    pub async fn commit_vendor_facts(
        &self,
        anchor_id: &str,
        generation: &str,
        pid: u32,
    ) -> CommitOutcome<()> {
        let (reply, receive) = oneshot::channel();
        let command = Command::VendorFacts(anchor_id.to_owned(), generation.to_owned(), pid, reply);
        self.commit(command, receive).await
    }

    /// Stores a positively verified, non-signalling group absence proof. An
    /// anchor still at `intent` phase needs the proof's full identity, which
    /// commits with it (design §7.2 row 4).
    pub async fn commit_group_absence(&self, proof: GroupAbsenceRecord) -> CommitOutcome<()> {
        let (reply, receive) = oneshot::channel();
        self.commit(Command::GroupAbsence(proof, reply), receive)
            .await
    }

    /// Returns up to `limit` (at most `ANCHOR_PAGE_LIMIT`) anchor records
    /// after the `after` anchor id, in id order, each read consistently.
    pub async fn list_anchor_records_page(
        &self,
        after: Option<String>,
        limit: u32,
    ) -> Result<Vec<AnchorRecord>, StoreFailureKind> {
        self.records_page(after, limit, false, None, None).await
    }

    /// [`Self::list_anchor_records_page`] of the anchors in `cohort` only.
    pub async fn list_cohort_records_page(
        &self,
        after: Option<String>,
        limit: u32,
        cohort: AnchorCohort,
    ) -> Result<Vec<AnchorRecord>, StoreFailureKind> {
        self.records_page(after, limit, false, None, Some(cohort))
            .await
    }

    /// [`Self::list_anchor_records_page`] of the anchors with no absence
    /// proof, optionally only those owned by `owner` (design §8, §10).
    pub async fn unproven_anchor_records_page(
        &self,
        after: Option<String>,
        limit: u32,
        owner: Option<SessionId>,
    ) -> Result<Vec<AnchorRecord>, StoreFailureKind> {
        self.records_page(after, limit, true, owner, None).await
    }

    /// Whether some `Turn`-owned anchor of `session` has no absence proof:
    /// the first clause of the close and status cleanup predicate, read for
    /// runtime §5.2's session-scoped pre-launch absence check. Shared-server
    /// anchors and other sessions' anchors do not count.
    pub async fn session_anchors_unproven(
        &self,
        session: SessionId,
    ) -> Result<bool, StoreFailureKind> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SessionAnchorsUnproven(session, reply))
            .map_err(|error| error.kind())?;
        receive
            .await
            .unwrap_or(Err(StoreFailureKind::UncertainCommit))
    }

    /// Commits a server-route turn's link to its server anchor (runtime
    /// §6 `server_turns`), before the turn's first vendor byte. Inserted
    /// only when `anchor_id` is a server-owned anchor and the turn is
    /// `running`; anything else, a second link of the turn included, is
    /// `NotCommitted`.
    pub async fn commit_server_turn(
        &self,
        anchor_id: &str,
        session: &SessionId,
        turn: TurnNumber,
    ) -> CommitOutcome<()> {
        let (reply, receive) = oneshot::channel();
        let command = Command::ServerTurn(anchor_id.to_owned(), session.clone(), turn, reply);
        self.commit(command, receive).await
    }

    /// The links of at most [`SERVER_LINKS_LIMIT`] `turns` (runtime §6):
    /// one bounded read, for final shutdown's fold of a server anchor's
    /// cleanup into the turns it served.
    pub async fn server_links(
        &self,
        turns: Vec<(SessionId, TurnNumber)>,
    ) -> Result<Vec<ServerLink>, StoreFailureKind> {
        if turns.len() > SERVER_LINKS_LIMIT {
            return Err(StoreFailureKind::Write);
        }
        if turns.is_empty() {
            return Ok(Vec::new());
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::ServerLinks(turns, reply))
            .map_err(|error| error.kind())?;
        receive
            .await
            .unwrap_or(Err(StoreFailureKind::UncertainCommit))
    }

    async fn records_page(
        &self,
        after: Option<String>,
        limit: u32,
        unproven: bool,
        owner: Option<SessionId>,
        cohort: Option<AnchorCohort>,
    ) -> Result<Vec<AnchorRecord>, StoreFailureKind> {
        if limit == 0 || limit > ANCHOR_PAGE_LIMIT {
            return Err(StoreFailureKind::Write);
        }
        let (reply, receive) = oneshot::channel();
        let query = AnchorQuery {
            after,
            limit,
            unproven,
            owner,
            cohort,
        };
        self.send(Command::AnchorRecords(query, reply))
            .map_err(|error| error.kind())?;
        receive
            .await
            .unwrap_or(Err(StoreFailureKind::UncertainCommit))
    }

    fn send(&self, command: Command) -> Result<(), StoreError> {
        send_command(&self.lanes, Lane::Internal, command)
    }

    /// Enqueues a journal mutation and awaits its outcome. A request never
    /// enqueued did not commit; a lost writer or reply is uncertain.
    async fn commit<T>(
        &self,
        command: Command,
        receive: oneshot::Receiver<CommitOutcome<T>>,
    ) -> CommitOutcome<T> {
        match self.send(command) {
            Ok(()) => receive
                .await
                .unwrap_or_else(|_| StoreError::WriterLost.journal_outcome()),
            Err(error) => error.journal_outcome(),
        }
    }
}

mod anchor;
mod disk;
mod sql;
mod steer;
mod tree;
mod tree_sql;

pub use disk::{PAGE_BYTES, WalLimits};
pub use tree::{
    Bounds, ChildCounts, ChildSpawn, CleanupEvidence, CloseMode, EVIDENCE_SCAN, EVIDENCE_SESSIONS,
    EvidenceScope, MAIL_PAGE_LIMIT, MailCursor, MailNotice, MailPage, MailQuery, NOTICE_MAX,
    RootClosure, RootKey, RootRecord, RootRow, RootState, RootStatus, SessionEdge, SessionTree,
    SessionTreeStatus, StoredRootKey, SubmissionGate, Submitted, TREE_SESSIONS, TargetTurn,
    TreeGuard, TreeLimits, TreeOpId, TreeOpIntent, TreeOpKey, TreeOpKind, TreeOpLookup, TreeOpRow,
    TreeReceipt, TreeRefusal, TreeSettle, TreeTargets,
};
pub use tree::{DeadlineClock, TreeExpiry};

use anchor::{
    commit_anchor_identified, commit_anchor_intent, commit_arm_intent, commit_group_absence,
    commit_server_turn, commit_vendor_facts, count_unproven_anchors, read_anchor_cohort,
    read_anchor_owners, read_anchor_records, read_server_links,
};
use sql::{configure, current_uid, validate_regular, validate_state, writer_loop};

/// Validates a Store-managed directory as the State directory is validated.
pub(crate) fn validate_dir(path: &Path) -> Result<(), StoreError> {
    validate_state(path)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        Blobs, CommitOutcome, EvidenceRoot, Lane, Lanes, ProcessJournal, SessionId, StoreClient,
        StoreError, StoreFailureKind,
        sql::{commit, commit_error, sql_error},
    };

    fn session() -> SessionId {
        SessionId::try_from("s_7f3k9q2mzr4c").expect("session")
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
    }

    /// Sol r2 #10, r3 #3 (design §6.4): an acceptance binds the instance's
    /// handshake version and the adapter version it records, so the
    /// command's size counts both.
    #[test]
    fn an_acceptance_counts_its_instance_version() {
        let size = |vendor_version: Option<String>, adapter_version: Option<String>| {
            let (reply, _receive) = tokio::sync::oneshot::channel();
            super::Command::Acceptance(
                super::AcceptanceRecord {
                    session_id: session(),
                    turn: super::TurnNumber::try_from(1).expect("turn"),
                    correlation: "t:vt-1".to_owned(),
                    event: serde_json::json!({}),
                    adapter_version,
                    instance: Some(super::InstanceRecord {
                        vendor_version,
                        tested: true,
                    }),
                },
                reply,
            )
            .size()
            .bytes
        };
        assert_eq!(size(Some("v".repeat(1000)), None), size(None, None) + 1000);
        assert_eq!(size(None, Some("a".repeat(1000))), size(None, None) + 1000);
    }

    /// Design §6.1, §6.3, §7.1 [r3.9, r4.5]: a full lane or the fence
    /// never enqueued the request; a dropped reply or a dead writer lost
    /// the writer. Task 4 replaced the one channel with lanes.
    #[test]
    fn writer_queue_failures_split_into_not_enqueued_and_writer_lost() {
        let root = tempfile::tempdir().expect("state");
        let lanes = Arc::new(Lanes::default());
        let client = StoreClient {
            lanes: Arc::clone(&lanes),
            lane: Lane::Internal,
            evidence: EvidenceRoot::new(root.path(), crate::BlobTasks::default()),
            blobs: Blobs::open(root.path()).expect("blobs"),
            state: Arc::from(root.path()),
            wal_full: Arc::default(),
            commits: tokio::sync::watch::channel(0).1,
        };
        let latch = client.latch();
        let journal = ProcessJournal {
            lanes: Arc::clone(&lanes),
        };
        runtime().block_on(async {
            // One request fills the Latch lane; the queued one's reply is kept.
            let queued = tokio::spawn({
                let latch = latch.clone();
                async move { latch.next_seq(&session()).await }
            });
            tokio::task::yield_now().await;
            assert!(matches!(
                latch.next_seq(&session()).await,
                Err(StoreError::NotEnqueued)
            ));
            // The worker takes the request and drops its reply unserved.
            drop(lanes.pop().expect("queued request"));
            assert!(matches!(
                queued.await.expect("join"),
                Err(StoreError::WriterLost)
            ));
            let journal_reply = tokio::spawn({
                let journal = journal.clone();
                async move { journal.commit_vendor_facts("a", "g", 2).await }
            });
            tokio::task::yield_now().await;
            drop(lanes.pop().expect("journal request"));
            assert!(matches!(
                journal_reply.await.expect("join"),
                CommitOutcome::Uncertain(StoreFailureKind::UncertainCommit)
            ));
            lanes.die(None);
            assert!(matches!(
                client.next_seq(&session()).await,
                Err(StoreError::WriterLost)
            ));
            assert!(matches!(
                journal.commit_vendor_facts("a", "g", 2).await,
                CommitOutcome::Uncertain(StoreFailureKind::UncertainCommit)
            ));
            // After the fence a journal write was never enqueued.
            let fenced = ProcessJournal {
                lanes: Arc::new(Lanes::default()),
            };
            fenced.lanes.fence();
            assert!(matches!(
                fenced.commit_vendor_facts("a", "g", 2).await,
                CommitOutcome::NotCommitted(StoreFailureKind::Quota)
            ));
        });
    }

    /// Design §7.1 [O1.D8]: `SQLITE_CORRUPT` and `SQLITE_NOTADB` are
    /// `Corrupt`; any other SQLite failure before `COMMIT` is `Write`, and a
    /// journal write that met corruption is uncertain, so it latches.
    #[test]
    fn sqlite_corruption_is_classified_corrupt() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        for code in [rusqlite::ffi::SQLITE_CORRUPT, rusqlite::ffi::SQLITE_NOTADB] {
            let error = sql_error(failure(code));
            assert!(matches!(error, StoreError::Corrupt(_)), "{error:?}");
            assert!(matches!(
                error.journal_outcome::<()>(),
                CommitOutcome::Uncertain(StoreFailureKind::Corrupt)
            ));
        }
        let full = sql_error(failure(rusqlite::ffi::SQLITE_FULL));
        assert!(matches!(full, StoreError::Write(_)), "{full:?}");
        assert!(matches!(
            full.journal_outcome::<()>(),
            CommitOutcome::NotCommitted(StoreFailureKind::Write)
        ));
    }

    /// Design §7.1 [O1.D8], S1 round-1 decision 1: a `COMMIT` step that
    /// reports `SQLITE_CORRUPT` or `SQLITE_NOTADB` is `Corrupt`; any other
    /// commit failure stays `Uncertain`, except `SQLITE_FULL`, which rolls
    /// back and is a known `Write` unless the rollback fails (Task 4 design
    /// §5.3). Every commit site goes through `commit`, which a real failing
    /// `COMMIT` (a deferred foreign key) exercises here.
    #[test]
    fn commit_failures_are_uncertain_unless_sqlite_reports_corruption() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        for code in [rusqlite::ffi::SQLITE_CORRUPT, rusqlite::ffi::SQLITE_NOTADB] {
            let error = commit_error(failure(code));
            assert!(matches!(error, StoreError::Corrupt(_)), "{error:?}");
            assert!(matches!(
                error.journal_outcome::<()>(),
                CommitOutcome::Uncertain(StoreFailureKind::Corrupt)
            ));
        }
        for code in [rusqlite::ffi::SQLITE_IOERR, rusqlite::ffi::SQLITE_BUSY] {
            let error = commit_error(failure(code));
            assert!(matches!(error, StoreError::Uncertain(_)), "{error:?}");
        }
        let full = commit_error(failure(rusqlite::ffi::SQLITE_FULL));
        assert!(matches!(full, StoreError::Write(_)), "{full:?}");
        let mut conn = rusqlite::Connection::open_in_memory().expect("memory database");
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(parent INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
        )
        .expect("schema");
        let tx = conn.transaction().expect("transaction");
        tx.execute("INSERT INTO child VALUES (1)", [])
            .expect("deferred until COMMIT");
        let error = commit(tx).expect_err("the deferred foreign key fails COMMIT");
        assert!(matches!(error, StoreError::Uncertain(_)), "{error:?}");
    }
}
