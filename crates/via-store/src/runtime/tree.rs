//! Ownership trees in the Store (ownership §7, schema v11): roots and their
//! keys, child edges, the mailbox of completion notices with its ack
//! cursor, tree operations and the outstanding-cleanup evidence read. The
//! batches enforce §7.1's cross-row rules; the SQL is in `tree_sql`.

use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use serde_json::value::RawValue;

use super::{
    Command, Identity, ReceiptRecord, ResumeRecord, SessionId, SpawnKey, SpawnRecord, StoreClient,
    StoreError, TerminalRecord, TurnNumber, Value, encoded, oneshot,
};
use crate::{Node, RootId};

/// Most open sessions one tree holds (ownership §6.2).
pub const TREE_SESSIONS: u32 = 256;

/// Largest notice, encoded (ownership §3.5).
pub const NOTICE_MAX: usize = 4096;

/// Most evidence rows one [`StoreClient::cleanup_evidence`] read examines,
/// daemon-wide (ownership §3.11).
pub const EVIDENCE_SCAN: usize = 4096;

/// Most session ids one [`CleanupEvidence`] lists (ownership §3.9, §3.10).
pub const EVIDENCE_SESSIONS: usize = 64;

/// Most notices one mailbox page returns (ownership §3.5 `limit`).
pub const MAIL_PAGE_LIMIT: u32 = 1000;

/// A node's open direct children (ownership §3.11 `children`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChildCounts {
    /// Open children: `active` or `idle`.
    pub open: u32,
    /// Of those, the `active` ones.
    pub active: u32,
}

/// A root's `status` facts (ownership §3.11), read together: every count
/// reads open sessions only.
#[derive(Clone, Debug)]
pub struct RootStatus {
    /// The root's row.
    pub row: RootRow,
    /// Its open direct children.
    pub children: ChildCounts,
    /// The tree's open sessions.
    pub open_sessions: u32,
    /// Queued turns of the tree's open sessions.
    pub queued_turns: u32,
    /// Running turns of the tree's open sessions.
    pub running_turns: u32,
    /// The tree's open operation, if any.
    pub operation: Option<TreeOpRow>,
}

/// A session's ownership facts for `status` (ownership §3.11).
#[derive(Clone, Debug)]
pub struct SessionTreeStatus {
    /// Its place in a tree, if any.
    pub tree: SessionTree,
    /// Its open direct children.
    pub children: ChildCounts,
    /// Its mailbox's cursor.
    pub mail: MailCursor,
}

/// A tree's limits, fixed at `root/open` (ownership §3.2, §6.2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TreeLimits {
    /// Most open direct children of one parent, 1 to 32.
    pub max_children: u32,
    /// Deepest child, 1 to 4.
    pub max_depth: u32,
}

/// The `root/open` receipt batch (ownership §3.2): the root row, its handle
/// hash and, when keyed, its key, in one transaction.
pub struct RootRecord {
    /// Core-minted root id.
    pub root_id: RootId,
    /// SHA-256 of the caller handle; plaintext never enters Store.
    pub handle_hash: [u8; 32],
    /// The exact `root/open` result, replayed for a matching key.
    pub receipt: Value,
    /// The caller's label, at most 120 bytes.
    pub label: Option<String>,
    /// The tree's limits.
    pub limits: TreeLimits,
    /// The tree's absolute deadline, Unix ms; `None` for no deadline.
    pub deadline_ms: Option<i64>,
    /// The permission ceiling, C1's `bound` shape; `None` for no ceiling.
    pub ceiling: Option<Value>,
    /// Receipt time, Unix ms.
    pub created_ms: i64,
}

/// A `root/open` idempotency key and its exact retry identity, kept for the
/// root's lifetime in a namespace of its own (ownership §3.2).
pub struct RootKey {
    /// Caller key, unique per Store among root keys.
    pub key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
}

/// A committed root key with the receipt it replays.
pub struct StoredRootKey {
    /// Root the key created.
    pub root_id: RootId,
    /// Retry identity recorded with the key.
    pub identity: Identity,
    /// Original `root/open` result.
    pub receipt: Value,
}

/// A root's state (ownership §1). `closed` never changes back (§3.10).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RootState {
    /// Admits children.
    Open,
    /// A root close is accepted and not yet complete.
    Closing,
    /// Closed, with its stored close result.
    Closed,
}

/// A mailbox's cursor (ownership §5.2): the last notice's `seq` and the
/// acknowledgement cursor; `acked_through ≤ head`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MailCursor {
    /// The last notice's `seq`; 0 before the first.
    pub head: u64,
    /// Notices up to this `seq` are acknowledged.
    pub acked_through: u64,
}

/// A stored root (ownership §7.1 `roots`).
#[derive(Clone, Debug)]
pub struct RootRow {
    /// The root.
    pub root_id: RootId,
    /// Its state.
    pub state: RootState,
    /// The `root/open` result.
    pub receipt: Value,
    /// The caller's label.
    pub label: Option<String>,
    /// The tree's limits.
    pub limits: TreeLimits,
    /// The absolute deadline, Unix ms.
    pub deadline_ms: Option<i64>,
    /// The permission ceiling.
    pub ceiling: Option<Value>,
    /// The root's mailbox cursor.
    pub mail: MailCursor,
    /// The stored close result, once closed.
    pub close_result: Option<Value>,
    /// Creation, Unix ms.
    pub created_ms: i64,
    /// Last state change, Unix ms.
    pub updated_ms: i64,
}

/// A session's place in an ownership tree (ownership §1).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionEdge {
    /// The tree's root.
    pub root: RootId,
    /// The owner: the root for a depth-1 child, else a session.
    pub parent: Node,
    /// 1 to 4.
    pub depth: u32,
}

/// Whether a session is in a tree.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionTree {
    /// Spawned without a parent: outside every tree, as before v11.
    Outside,
    /// A child, with its fixed edge.
    Member(SessionEdge),
}

/// The tree part of a child's spawn receipt batch (ownership §3.3, §8.1).
/// The Store derives the child's root and depth from `parent`.
pub struct ChildSpawn {
    /// The child's owner.
    pub parent: Node,
    /// The latest turn number Core read for each ancestor session whose
    /// bound it checked (the parent, if a session, and every session above
    /// it): exactly those sessions, else a constraint failure.
    pub ancestors: Vec<(SessionId, TurnNumber)>,
    /// Core's §4 verdict on the child's bound, against those turns and the
    /// root's ceiling.
    pub bounds: Bounds,
}

/// The tree part of a resume receipt batch for a tree session (ownership
/// §3.4, §7.1, §8.1).
pub struct TreeGuard {
    /// The latest turn number Core read for each ancestor session of the
    /// resumed session: exactly those sessions, else a constraint failure.
    pub ancestors: Vec<(SessionId, TurnNumber)>,
    /// Core's §4 verdict on the turn's bound, against those turns and the
    /// root's ceiling.
    pub bounds: Bounds,
}

/// Core's verdict on a tree receipt's bound (ownership §4), computed from
/// the ancestor turns the batch names. The Store applies it after its own
/// checks and the version check (§3.3 order: bounds come last, and a
/// verdict from a stale read is never applied).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bounds {
    /// Within every governing bound.
    Within,
    /// A governing bound refuses it: [`TreeRefusal::BoundExceeded`].
    Exceeded,
}

/// Why a tree receipt batch committed nothing (ownership §3.3, §3.12,
/// §8.1): a refusal Core answers, not a Store failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeRefusal {
    /// The parent is a root not `open`, or a session `closing` or `closed`
    /// (`session_closed`, `data.field: "parent"`).
    ParentClosed,
    /// An open tree operation covers the parent (`admission_refused`,
    /// `tree_operation`).
    TreeOperation,
    /// The receipt is at or after the tree's deadline
    /// (`tree_deadline_passed`).
    DeadlinePassed,
    /// The child would be deeper than `max_depth` (`tree_limit`).
    MaxDepth,
    /// The parent has `max_children` open children (`tree_limit`).
    MaxChildren,
    /// The tree has [`TREE_SESSIONS`] open sessions (`tree_limit`).
    TreeSessions,
    /// An ancestor session accepted a newer turn than the batch expected
    /// (§8.1: Core re-checks once, then `parent_changed`).
    AncestorChanged,
    /// Every other check passed and Core's verdict is [`Bounds::Exceeded`]
    /// (`bound_exceeds_parent`).
    BoundExceeded,
}

/// The tree deadline clock (ownership §6.3): now, Unix ms. Core gives the
/// Store the clock its deadline timers keep ([`super::Store::set_deadline_clock`]),
/// and every deadline comparison reads it inside its transaction: the
/// submission gate, the child spawn and tree resume receipts, and the
/// expiry batch. Unset, the Store reads the wall clock.
#[derive(Clone)]
pub struct DeadlineClock(Arc<dyn Fn() -> i64 + Send + Sync>);

impl DeadlineClock {
    /// A clock reading `now_ms`.
    pub fn new(now_ms: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        Self(Arc::new(now_ms))
    }

    /// Now, Unix ms.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        (self.0)()
    }
}

/// Now on the Store's deadline clock: the one set, else the wall clock.
pub(super) fn deadline_now(clock: &OnceLock<DeadlineClock>) -> i64 {
    clock.get().map_or_else(
        || {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .and_then(|since| i64::try_from(since.as_millis()).ok())
                .unwrap_or(0)
        },
        DeadlineClock::now_ms,
    )
}

/// A tree receipt batch's outcome.
#[derive(Debug)]
pub enum TreeReceipt<T> {
    /// Committed.
    Committed(T),
    /// Refused; nothing written.
    Refused(TreeRefusal),
}

/// A mailbox page request (ownership §3.5).
#[derive(Clone, Debug)]
pub struct MailQuery {
    /// The mailbox's owner.
    pub owner: Node,
    /// The page starts after this `seq`; `None` starts after the owner's
    /// current `acked_through`, read in the same request.
    pub after: Option<u64>,
    /// Most notices returned, 1 to [`MAIL_PAGE_LIMIT`].
    pub limit: u32,
}

/// One stored notice (ownership §7.1 `mail`).
#[derive(Clone, Debug)]
pub struct MailNotice {
    /// Its dense per-owner sequence, from 1.
    pub seq: u64,
    /// The direct child whose turn it reports.
    pub child: SessionId,
    /// The turn.
    pub turn: TurnNumber,
    /// The terminal's revision (C1 §7.6).
    pub revision: u32,
    /// The notice as Core built it, stored text.
    pub notice: Box<RawValue>,
    /// The terminal's or revision's event time, Unix ms.
    pub at_ms: i64,
}

/// One mailbox page (ownership §3.5).
#[derive(Clone, Debug)]
pub struct MailPage {
    /// Notices in `seq` order, at most the limit and 1 MiB.
    pub notices: Vec<MailNotice>,
    /// The last `seq` returned, or the start when none was.
    pub next_after: u64,
    /// The owner's cursor, read in the same request.
    pub cursor: MailCursor,
}

/// A close's mode (C1 `close`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CloseMode {
    /// Lets running turns finish within the deadline.
    Graceful,
    /// Stops running turns.
    Force,
}

/// A tree operation's kind (ownership §3.8).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeOpKind {
    /// Subtree cancel (§3.9).
    Cancel,
    /// Subtree close, with its mode (§3.10).
    Close(CloseMode),
}

/// A tree operation's `op_key` and exact retry identity (ownership §3.8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeOpKey {
    /// Caller key, unique per tree.
    pub op_key: String,
    /// Retry identity of the params with the handle replaced by its hash.
    pub identity: Identity,
}

/// A tree operation's row id.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TreeOpId(pub i64);

/// A tree operation's intent, committed at acceptance (ownership §3.8).
/// The Store derives the root from `node` and captures the targets.
pub struct TreeOpIntent {
    /// The selected node.
    pub node: Node,
    /// Cancel, or close with its mode.
    pub kind: TreeOpKind,
    /// The operation key, if the caller gave one.
    pub key: Option<TreeOpKey>,
    /// The operation's allowance, ms. The acceptance time (`created_ms`)
    /// and the absolute operation deadline (`deadline_ms`, cancel's
    /// `force_at`, close's deadline) this much later are read from the
    /// deadline clock inside the acceptance transaction (ownership §3.8):
    /// a writer backlog never spends the allowance.
    pub after_ms: i64,
}

/// What an operation acts on, captured at acceptance (ownership §3.8).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeTargets {
    /// Cancel: every queued and running turn of the subtree's open sessions,
    /// in `(session, turn)` order.
    Turns(Vec<(SessionId, TurnNumber)>),
    /// Close: every open session of the subtree, deepest first.
    Sessions(Vec<SessionId>),
}

/// A stored tree operation (ownership §7.1 `tree_ops`).
#[derive(Clone, Debug)]
pub struct TreeOpRow {
    /// Its id.
    pub id: TreeOpId,
    /// The tree's root.
    pub root: RootId,
    /// The selected node.
    pub node: Node,
    /// Cancel, or close with its current mode.
    pub kind: TreeOpKind,
    /// The key and identity, if keyed.
    pub key: Option<TreeOpKey>,
    /// The absolute operation deadline, Unix ms.
    pub deadline_ms: i64,
    /// The captured targets.
    pub targets: TreeTargets,
    /// Acceptance, Unix ms.
    pub created_ms: i64,
    /// Completion, Unix ms; `None` while open.
    pub done_ms: Option<i64>,
    /// The stored result, once done.
    pub result: Option<Value>,
}

/// Which tree operation to read.
#[derive(Clone, Debug)]
pub enum TreeOpLookup {
    /// The tree's operation under this key.
    Key(RootId, String),
    /// The tree's open operation.
    Open(RootId),
    /// The open operation whose coverage holds a `resume` or `steer` of
    /// this session (ownership §3.8): one on its root or an ancestor, or a
    /// close on the session itself. None for a session in no tree.
    Covering(SessionId),
}

/// A root close's completion (ownership §3.10, §7.1): the root's `closed`
/// state, its `close_result`, and its close operation's result and `done`,
/// in one transaction.
pub struct RootClosure {
    /// The root's open close operation.
    pub op: TreeOpId,
    /// The root's stored close result.
    pub close_result: Value,
    /// The operation's stored result.
    pub result: Value,
    /// Completion time, Unix ms.
    pub done_ms: i64,
}

/// Which sessions an outstanding-cleanup read covers (ownership §3.11).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceScope {
    /// The node's descendants (tree cancel).
    Descendants,
    /// A session node and its descendants (tree close); for a root, its
    /// descendants.
    NodeAndDescendants,
}

/// Outstanding cleanup evidence of a set of sessions (ownership §3.11).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CleanupEvidence {
    /// At most [`EVIDENCE_SESSIONS`] matching sessions, in id order.
    pub sessions: Vec<SessionId>,
    /// Distinct matching sessions seen: exact when complete, else a lower
    /// bound.
    pub total: u64,
    /// The scan stopped at [`EVIDENCE_SCAN`] rows: `total` is a lower bound
    /// and the read never proves quiescence.
    pub incomplete: bool,
}

/// Why the submission gate refused a queued turn (ownership §3.8, §6.3,
/// §7.1): nothing was written and it is not a Store failure; the turn
/// stays durably `queued`. A stop's refusal goes to the turn's
/// cancellation owner; the deadline's to expiry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SubmissionGate {
    /// The session has admission `closing`: a plain close or a tree close's
    /// mark (the cancellation's cause is `close`).
    Closing,
    /// The session is in the subtree of an open tree cancel's node (cause
    /// `cancel`).
    TreeCancel,
    /// The session is in the subtree of an open tree close's node (cause
    /// `close`).
    TreeClose,
    /// No stop covers the turn and the submission is at or after its tree's
    /// `deadline_at`: the turn ends `failed(deadline_tree)`.
    TreeDeadline,
}

/// The expiry batch's outcome ([`StoreClient::commit_tree_expiry`]).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeExpiry {
    /// The turn ended `failed(deadline_tree)`.
    Committed,
    /// A durable stop intent holds the turn (ownership §6.3); nothing was
    /// written and it is not a Store failure. The stop is named as the
    /// submission gate names it (never [`SubmissionGate::TreeDeadline`]):
    /// the turn is settled with that stop's cause, as a gated one is.
    Stopped(SubmissionGate),
}

/// The submission transaction's outcome (runtime §6 write order step 2).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Submitted {
    /// `submitted_at` and `turn.submitted` committed: vendor I/O may follow.
    Committed,
    /// The gate refused the turn; nothing was written.
    Gated(SubmissionGate),
}

/// A node's live subtree for tree `wait` (ownership §3.7), read in one
/// request: open sessions only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TreeSettle {
    /// Open sessions strictly below the node.
    pub open_sessions: u32,
    /// Of those, by the state of their latest turn: `completed`.
    pub completed: u32,
    /// `failed`.
    pub failed: u32,
    /// `cancelled`.
    pub cancelled: u32,
    /// `unknown`.
    pub unknown: u32,
    /// Queued turns of those sessions.
    pub queued: u32,
    /// Running turns of those sessions.
    pub running: u32,
    /// An open tree operation covers the node: one on the root, the node
    /// itself or an ancestor session.
    pub operation_open: bool,
    /// The node's mailbox cursor.
    pub mail: MailCursor,
}

/// One captured cancel target as it stands (ownership §3.9).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetTurn {
    /// The turn's session.
    pub session: SessionId,
    /// The turn.
    pub turn: TurnNumber,
    /// `turns.state`: `queued`, `running` or a terminal state.
    pub state: String,
    /// It has a durable submission: since the gate refuses every
    /// submission in a covered session after acceptance, it was running
    /// at acceptance.
    pub submitted: bool,
    /// The terminal envelope's `cancel`, once terminal.
    pub cancel: Option<super::TerminalCancel>,
    /// Once terminal, a submitted turn's own outstanding cleanup evidence
    /// (ownership §3.11's predicate, for this turn): an anchor it owns, or
    /// the server anchor its link names, whose absence is not proved.
    pub unproven: bool,
}

impl ChildSpawn {
    pub(super) fn bytes(&self) -> usize {
        self.parent.as_str().len() + ancestor_bytes(&self.ancestors)
    }
}

impl TreeGuard {
    pub(super) fn bytes(&self) -> usize {
        ancestor_bytes(&self.ancestors)
    }
}

fn ancestor_bytes(ancestors: &[(SessionId, TurnNumber)]) -> usize {
    ancestors
        .iter()
        .map(|(session, _)| session.as_str().len() + 4)
        .sum()
}

impl RootRecord {
    pub(super) fn bytes(&self) -> usize {
        self.root_id.as_str().len()
            + encoded(&self.receipt)
            + self.label.as_ref().map_or(0, String::len)
            + self.ceiling.as_ref().map_or(0, encoded)
    }
}

impl TreeOpIntent {
    pub(super) fn bytes(&self) -> usize {
        self.node.as_str().len() + self.key.as_ref().map_or(0, |key| key.op_key.len())
    }
}

impl TreeOpLookup {
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Key(root, key) => root.as_str().len() + key.len(),
            Self::Open(root) => root.as_str().len(),
            Self::Covering(session) => session.as_str().len(),
        }
    }
}

impl RootClosure {
    pub(super) fn bytes(&self) -> usize {
        encoded(&self.close_result) + encoded(&self.result)
    }
}

impl StoreClient {
    /// Commits a `root/open` receipt: the root row, its handle hash and,
    /// when keyed, its key, in one transaction (ownership §3.2). A key or
    /// root id already stored is a constraint failure: Core replays a key
    /// before it proposes a root.
    pub async fn commit_root(
        &self,
        record: RootRecord,
        key: Option<RootKey>,
    ) -> Result<ReceiptRecord, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::RootOpen(record, key, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a committed root key.
    pub async fn root_key(&self, key: &str) -> Result<Option<StoredRootKey>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::RootKey(key.to_owned(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a root; `None` for no such root.
    pub async fn root(&self, root: &RootId) -> Result<Option<RootRow>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Root(root.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Compares a Core-computed handle hash with the node's and then each
    /// ancestor's, the root's included (ownership §2): true when one
    /// matches. `None` for no such node.
    pub async fn authenticate_node(
        &self,
        node: &Node,
        hash: &[u8; 32],
    ) -> Result<Option<bool>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::AuthenticateNode(node.clone(), *hash, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a root's `status` facts (ownership §3.11); `None` for no such
    /// root.
    pub async fn root_status(&self, root: &RootId) -> Result<Option<RootStatus>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::RootStatus(root.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads a session's place in its tree; `None` for no such session.
    pub async fn session_tree(
        &self,
        session: &SessionId,
    ) -> Result<Option<SessionTree>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::SessionTree(session.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a child's spawn receipt (ownership §3.3, §8.1): the session
    /// with its edge, its first turn and key, as
    /// [`StoreClient::commit_keyed_spawn`] does, after the tree checks
    /// re-read inside the transaction: the parent open and not covered by
    /// an open tree operation, the tree's deadline, depth, fan-out, tree
    /// size, and each ancestor's expected latest turn. A failed check is
    /// [`TreeReceipt::Refused`], with nothing written.
    pub async fn commit_child_spawn(
        &self,
        record: SpawnRecord,
        key: Option<SpawnKey>,
        child: ChildSpawn,
    ) -> Result<TreeReceipt<ReceiptRecord>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Spawn(record, key, Some(child), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// [`StoreClient::commit_resume`] for a session in a tree, which must
    /// carry its guard (ownership §7.1): refused when an open tree
    /// operation covers the session (§3.8: one on the root or an ancestor,
    /// or a close on the session itself), at or after the tree's deadline,
    /// or when an ancestor accepted a newer turn than expected.
    pub async fn commit_tree_resume(
        &self,
        record: ResumeRecord,
        guard: TreeGuard,
    ) -> Result<TreeReceipt<()>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::Resume(record, Some(guard), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a tree turn's expiry at its tree's deadline (ownership
    /// §6.3): `queued → failed(deadline_tree)` for a turn never submitted,
    /// with its `turn.ended` and its notice, in one transaction and with no
    /// vendor I/O. Only a `failed` envelope of class `deadline_tree`, for a
    /// turn of a tree whose deadline has passed on the deadline clock, is
    /// accepted; anything else is a constraint failure. A turn whose session
    /// is `closing` or closed, or lies in the subtree an open tree operation
    /// stops (a cancel or close on the root or an ancestor, or a close of
    /// the session itself), is [`TreeExpiry::Stopped`] with that stop,
    /// nothing written: the stop intent wins and the turn is settled with
    /// its cause.
    pub async fn commit_tree_expiry(
        &self,
        record: TerminalRecord,
    ) -> Result<TreeExpiry, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeExpiry(record, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// The queued turns of `root`'s tree that its deadline expires
    /// (ownership §6.3): never submitted, in open sessions with admission
    /// `open` and no covering open tree operation. Bounded by the tree's
    /// open sessions and their queues; closed history is never read.
    pub async fn tree_expirable(
        &self,
        root: &RootId,
    ) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeExpirable(root.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one mailbox page (ownership §3.5); `None` for no such owner.
    /// Reading changes nothing.
    pub async fn mail_page(&self, query: MailQuery) -> Result<Option<MailPage>, StoreError> {
        if query.limit == 0 || query.limit > MAIL_PAGE_LIMIT {
            return Err(StoreError::Constraint("mail page limit must be 1 to 1000"));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::MailPage(query, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Moves `owner`'s ack cursor to `max(acked_through, through)`
    /// (ownership §3.6) and returns the cursor. `through` above the head is
    /// [`StoreError::Refused`], with nothing written; a closing or closed
    /// owner is allowed.
    pub async fn commit_mail_ack(
        &self,
        owner: &Node,
        through: u64,
    ) -> Result<MailCursor, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::MailAck(owner.clone(), through, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Commits a tree operation's intent at acceptance (ownership §3.8): the
    /// row with its captured targets and absolute deadline and, for close,
    /// admission `closing` on the node (a root: state `closing`; a closed
    /// session node stays closed) and on every target session, in one
    /// transaction. A second open operation on the tree, or a key the tree
    /// already holds, is a constraint failure (`tree_ops_open`,
    /// `tree_ops_key`); a close of a closed root is
    /// [`StoreError::Refused`] (§3.10).
    pub async fn commit_tree_op(&self, intent: TreeOpIntent) -> Result<TreeOpRow, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeOp(intent, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Escalates an open close operation joined by another close (ownership
    /// §3.8): `force` replaces `graceful` and an earlier deadline replaces a
    /// later one, never the reverse. The joining close's deadline is
    /// `after_ms` from now on the deadline clock, read inside the
    /// transaction. Returns the row.
    pub async fn commit_tree_op_escalation(
        &self,
        op: TreeOpId,
        mode: CloseMode,
        after_ms: i64,
    ) -> Result<TreeOpRow, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeOpEscalation(op, mode, after_ms, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Completes an open operation with its result (ownership §3.9,
    /// §3.10). A root close completes only through
    /// [`StoreClient::commit_root_closed`].
    pub async fn commit_tree_op_done(
        &self,
        op: TreeOpId,
        result: Value,
        done_ms: i64,
    ) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeOpDone(op, result, done_ms, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Closes a `closing` root with its close operation (ownership §3.10,
    /// §7.1): the root's `closed` state and `close_result`, and the
    /// operation's result and `done`, in one transaction. Refused
    /// ([`StoreError::Refused`]) while a session of the tree is open, or
    /// once the root is closed: `closed` never changes back.
    pub async fn commit_root_closed(&self, closure: RootClosure) -> Result<(), StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::RootClosed(closure, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one tree operation.
    pub async fn tree_op(&self, lookup: TreeOpLookup) -> Result<Option<TreeOpRow>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeOpRead(lookup, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads one page of up to `limit` (1 to 256) open tree operations in
    /// root order after the root `after`, for restart replay (ownership
    /// §8.2). A tree has at most one open operation, so the root is the
    /// cursor, and the read seeks the open ones only.
    pub async fn open_tree_ops_page(
        &self,
        after: Option<RootId>,
        limit: u32,
    ) -> Result<Vec<TreeOpRow>, StoreError> {
        if limit == 0 || limit > super::ANCHOR_PAGE_LIMIT {
            return Err(StoreError::Constraint(
                "tree operation page limit must be 1 to 256",
            ));
        }
        let (reply, receive) = oneshot::channel();
        self.send(Command::OpenTreeOps(after, limit, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads the outstanding cleanup evidence of `node`'s `scope`
    /// (ownership §3.11): the sessions, open or closed, with a turn anchor
    /// that has no absence proof, or a turn → server link whose server
    /// anchor has none. Driven from the unproven anchors and their links,
    /// at most [`EVIDENCE_SCAN`] rows daemon-wide; past that the read is
    /// `incomplete`.
    pub async fn cleanup_evidence(
        &self,
        node: &Node,
        scope: EvidenceScope,
    ) -> Result<CleanupEvidence, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::CleanupEvidence(node.clone(), scope, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads `node`'s live subtree for tree `wait` (ownership §3.7): its
    /// open sessions by their latest turn's state, their queued and running
    /// turns, whether an open operation covers the node, and the node's
    /// mailbox cursor. Bounded by the tree's 256 open sessions. `None` for
    /// no such node; a session outside every tree has an empty subtree.
    pub async fn tree_settle(&self, node: &Node) -> Result<Option<TreeSettle>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TreeSettle(node.clone(), reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }

    /// Reads captured cancel targets as they stand now (ownership §3.9), at
    /// most a tree operation's 2,304 turns, in the given order.
    pub async fn target_turns(
        &self,
        turns: Vec<(SessionId, TurnNumber)>,
    ) -> Result<Vec<TargetTurn>, StoreError> {
        let (reply, receive) = oneshot::channel();
        self.send(Command::TargetTurns(turns, reply))?;
        receive.await.map_err(|_| StoreError::WriterLost)?
    }
}
