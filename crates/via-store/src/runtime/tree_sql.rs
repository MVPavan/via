//! SQL of the ownership tables (ownership §7.1): the batches enforce the
//! cross-row rules the v11 columns cannot state, and the reads stay bounded
//! by the tree limits (§1, §6.2) or by an explicit scan bound (§3.11).

use std::collections::BTreeSet;
use std::sync::OnceLock;

use serde_json::value::RawValue;

use super::{
    Connection, OptionalExtension, PAGE_MAX, PAGE_WRAPPER, ReceiptRecord, SessionId, StoreError,
    TransactionBehavior, TurnNumber, Value, params,
    sql::{at_ms, before_commit, commit, identity_len, json, sql_error, stored_identity},
    tree::{
        Bounds, ChildCounts, CleanupEvidence, CloseMode, DeadlineClock, EVIDENCE_SCAN,
        EVIDENCE_SESSIONS, EvidenceScope, MailCursor, MailNotice, MailPage, MailQuery, NOTICE_MAX,
        RootClosure, RootKey, RootRecord, RootRow, RootState, RootStatus, SessionEdge, SessionTree,
        SessionTreeStatus, StoredRootKey, SubmissionGate, TREE_SESSIONS, TargetTurn, TreeGuard,
        TreeLimits, TreeOpId, TreeOpIntent, TreeOpKey, TreeOpKind, TreeOpLookup, TreeOpRow,
        TreeRefusal, TreeSettle, TreeTargets, deadline_now,
    },
};
use crate::{Node, RootId};

/// A new child's edge, derived from its parent's row.
pub(super) struct Edge {
    pub(super) root: String,
    pub(super) parent_session: Option<String>,
    pub(super) depth: u32,
}

/// A row read back as one of VIA's ids; anything else is corrupt.
fn session_id(text: &str) -> Result<SessionId, StoreError> {
    SessionId::try_from(text).map_err(|_| StoreError::CorruptEvidence)
}

fn root_id(text: &str) -> Result<RootId, StoreError> {
    RootId::try_from(text).map_err(|_| StoreError::CorruptEvidence)
}

fn parse(text: &str) -> Result<Value, StoreError> {
    serde_json::from_str(text).map_err(|_| StoreError::CorruptEvidence)
}

fn unsigned(value: i64) -> Result<u64, StoreError> {
    u64::try_from(value).map_err(|_| StoreError::CorruptEvidence)
}

/// A stored handle hash equals `hash`, compared without an early exit.
fn hash_matches(stored: &[u8], hash: &[u8; 32]) -> bool {
    stored.len() == 32
        && stored
            .iter()
            .zip(hash.iter())
            .fold(0_u8, |difference, (left, right)| {
                difference | (left ^ right)
            })
            == 0
}

/// The sessions above `session`, nearest first: at most three, since depth
/// is at most 4 (§6.2).
fn session_ancestors(conn: &Connection, session: &str) -> Result<Vec<String>, StoreError> {
    let mut statement = conn
        .prepare_cached("SELECT parent_session FROM sessions WHERE id=?1")
        .map_err(sql_error)?;
    let mut ancestors = Vec::new();
    let mut current = session.to_owned();
    while let Some(parent) = statement
        .query_row([current.as_str()], |row| row.get::<_, Option<String>>(0))
        .optional()
        .map_err(sql_error)?
        .flatten()
    {
        if ancestors.len() == 4 {
            return Err(StoreError::CorruptEvidence);
        }
        ancestors.push(parent.clone());
        current = parent;
    }
    Ok(ancestors)
}

/// Checks a receipt batch's expected ancestor versions (§8.1): the batch
/// names exactly `ancestors`, else a constraint failure; an ancestor whose
/// latest turn is another is [`TreeRefusal::AncestorChanged`].
fn check_ancestors(
    conn: &Connection,
    ancestors: &[String],
    expected: &[(SessionId, TurnNumber)],
) -> Result<Option<TreeRefusal>, StoreError> {
    let named: BTreeSet<&str> = expected
        .iter()
        .map(|(session, _)| session.as_str())
        .collect();
    let actual: BTreeSet<&str> = ancestors.iter().map(String::as_str).collect();
    if named.len() != expected.len() || named != actual {
        return Err(StoreError::Constraint(
            "a tree receipt names exactly the ancestor sessions",
        ));
    }
    let mut latest = conn
        .prepare_cached("SELECT coalesce(max(number),0) FROM turns WHERE session_id=?1")
        .map_err(sql_error)?;
    for (session, turn) in expected {
        let number: u32 = latest
            .query_row([session.as_str()], |row| row.get(0))
            .map_err(sql_error)?;
        if number != turn.get() {
            return Ok(Some(TreeRefusal::AncestorChanged));
        }
    }
    Ok(None)
}

/// The tree's open operation, through `tree_ops_open`: its node session
/// (none: the root) and whether it is a close.
pub(super) const OPEN_OPERATION: &str =
    "SELECT node_session,kind='close' FROM tree_ops WHERE root=?1 AND done_ms IS NULL";

fn open_operation(
    conn: &Connection,
    root: &str,
) -> Result<Option<(Option<String>, bool)>, StoreError> {
    conn.prepare_cached(OPEN_OPERATION)
        .map_err(sql_error)?
        .query_row([root], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()
        .map_err(sql_error)
}

/// An open operation of `root` covers `parent` for spawning (§3.8): one on
/// the root covers every parent; one on session N covers N and N's
/// subtree.
fn operation_covers(
    conn: &Connection,
    root: &str,
    parent: &Node,
    ancestors: &[String],
) -> Result<bool, StoreError> {
    Ok(match (open_operation(conn, root)?, parent) {
        (None, _) | (Some((Some(_), _)), Node::Root(_)) => false,
        (Some((None, _)), _) => true,
        (Some((Some(node), _)), Node::Session(parent)) => {
            node == parent.as_str() || ancestors.contains(&node)
        }
    })
}

/// An open operation of `root` covers a resume of `session`, whose
/// ancestor sessions are `ancestors` (§3.8): one on the root, or on an
/// ancestor, covers it; on the session itself only a close does, since a
/// cancel's node is not its own target.
fn operation_covers_resume(
    conn: &Connection,
    root: &str,
    session: &SessionId,
    ancestors: &[String],
) -> Result<bool, StoreError> {
    Ok(match open_operation(conn, root)? {
        None => false,
        Some((None, _)) => true,
        Some((Some(node), close)) => {
            ancestors.contains(&node) || (close && node == session.as_str())
        }
    })
}

/// The one submission gate (§3.8, §6.3, §7.1), inside the submission
/// transaction, `now` being the deadline clock's reading in it. The stop
/// conditions come first, so a stop wins over expiry: a session with
/// admission `closing`; then a tree session in the subtree of its tree's
/// open operation's node (the node itself only for a close, whose node is
/// already `closing`; a cancel never gates its node's own turns). Then a
/// tree turn submitted at or after its tree's deadline. The Store walks at
/// most three parents.
pub(super) fn submission_gate(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    now: i64,
) -> Result<Option<SubmissionGate>, StoreError> {
    let (admission, root): (String, Option<String>) = tx
        .query_row(
            "SELECT admission,tree_root FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    if admission == "closing" {
        return Ok(Some(SubmissionGate::Closing));
    }
    let Some(root) = root else {
        return Ok(None);
    };
    if let Some((node, close)) = open_operation(tx, &root)? {
        let covered = match &node {
            None => true,
            Some(node) => session_ancestors(tx, session.as_str())?.contains(node),
        };
        if covered {
            return Ok(Some(if close {
                SubmissionGate::TreeClose
            } else {
                SubmissionGate::TreeCancel
            }));
        }
    }
    Ok(tree_deadline(tx, session)?
        .is_some_and(|deadline| now >= deadline)
        .then_some(SubmissionGate::TreeDeadline))
}

/// Live children of a parent (§6.2): `sessions_children` seeks the open
/// states only, so closed history is never read.
pub(super) const CHILDREN_OPEN: &str = "SELECT count(*) FROM sessions
     WHERE tree_root=?1 AND parent_session IS ?2 AND state IN ('active','idle')";

/// Live sessions of a tree (§6.2), through `sessions_tree`.
pub(super) const TREE_OPEN: &str =
    "SELECT count(*) FROM sessions WHERE tree_root=?1 AND state IN ('active','idle')";

/// Whether a tree has a live session, through `sessions_tree`.
pub(super) const TREE_HAS_OPEN: &str = "SELECT EXISTS(SELECT 1 FROM sessions
     WHERE tree_root=?1 AND state IN ('active','idle'))";

/// The tree checks of a child's spawn receipt, inside its transaction, in
/// §3.3's order, then §8.1's ancestor versions, then Core's bound verdict
/// (§3.3 check 5, applied only to a current read): the edge to insert, or
/// the refusal. `now` is the deadline clock's reading in the transaction,
/// Unix ms (§6.3).
pub(super) fn check_child_spawn(
    tx: &rusqlite::Transaction<'_>,
    child: &super::tree::ChildSpawn,
    now: i64,
) -> Result<Result<Edge, TreeRefusal>, StoreError> {
    let (root, parent_session, parent_depth, parent_open) = match &child.parent {
        Node::Root(root) => {
            let state: String = tx
                .query_row(
                    "SELECT state FROM roots WHERE id=?1",
                    [root.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
                .ok_or(StoreError::Constraint("parent root does not exist"))?;
            (root.as_str().to_owned(), None, 0, state == "open")
        }
        Node::Session(parent) => {
            let (state, admission, root, depth): (String, String, Option<String>, u32) = tx
                .query_row(
                    "SELECT state,admission,tree_root,depth FROM sessions WHERE id=?1",
                    [parent.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()
                .map_err(sql_error)?
                .ok_or(StoreError::Constraint("parent session does not exist"))?;
            let root = root.ok_or(StoreError::Constraint("a parent session must be in a tree"))?;
            let open = state != "closed" && admission == "open";
            (root, Some(parent.as_str().to_owned()), depth, open)
        }
    };
    let ancestors = match &parent_session {
        Some(parent) => {
            let mut chain = vec![parent.clone()];
            chain.extend(session_ancestors(tx, parent)?);
            chain
        }
        None => Vec::new(),
    };
    if !parent_open {
        return Ok(Err(TreeRefusal::ParentClosed));
    }
    if operation_covers(tx, &root, &child.parent, &ancestors)? {
        return Ok(Err(TreeRefusal::TreeOperation));
    }
    let (max_children, max_depth, deadline): (u32, u32, Option<i64>) = tx
        .query_row(
            "SELECT max_children,max_depth,deadline_ms FROM roots WHERE id=?1",
            [root.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(sql_error)?;
    if deadline.is_some_and(|deadline| now >= deadline) {
        return Ok(Err(TreeRefusal::DeadlinePassed));
    }
    let depth = parent_depth + 1;
    if depth > max_depth {
        return Ok(Err(TreeRefusal::MaxDepth));
    }
    let children: u32 = tx
        .prepare_cached(CHILDREN_OPEN)
        .map_err(sql_error)?
        .query_row(params![root, parent_session], |row| row.get(0))
        .map_err(sql_error)?;
    if children >= max_children {
        return Ok(Err(TreeRefusal::MaxChildren));
    }
    let open: u32 = tx
        .prepare_cached(TREE_OPEN)
        .map_err(sql_error)?
        .query_row([root.as_str()], |row| row.get(0))
        .map_err(sql_error)?;
    if open >= TREE_SESSIONS {
        return Ok(Err(TreeRefusal::TreeSessions));
    }
    if let Some(refusal) = check_ancestors(tx, &ancestors, &child.ancestors)? {
        return Ok(Err(refusal));
    }
    if child.bounds == Bounds::Exceeded {
        return Ok(Err(TreeRefusal::BoundExceeded));
    }
    Ok(Ok(Edge {
        root,
        parent_session,
        depth,
    }))
}

/// The tree rule of a resume receipt (§7.1, §8.1), inside its transaction:
/// a tree session's batch carries its guard and one outside a tree none;
/// with it, a receipt covered by an open tree operation (§3.4, §3.8), at
/// or after the tree's deadline, or after an ancestor accepted a newer
/// turn, is refused, and then one whose bound Core found exceeded (§4).
/// `now` is the deadline clock's reading in the transaction, Unix ms
/// (§6.3).
pub(super) fn check_tree_resume(
    tx: &rusqlite::Transaction<'_>,
    session: &SessionId,
    guard: Option<&TreeGuard>,
    now: i64,
) -> Result<Option<TreeRefusal>, StoreError> {
    let root: Option<String> = tx
        .query_row(
            "SELECT tree_root FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let (root, guard) = match (root, guard) {
        (None, None) => return Ok(None),
        (Some(root), Some(guard)) => (root, guard),
        (None, Some(_)) => {
            return Err(StoreError::Constraint(
                "a receipt outside any tree carries no tree guard",
            ));
        }
        (Some(_), None) => {
            return Err(StoreError::Constraint(
                "a tree session's receipt carries its tree guard",
            ));
        }
    };
    let ancestors = session_ancestors(tx, session.as_str())?;
    if operation_covers_resume(tx, &root, session, &ancestors)? {
        return Ok(Some(TreeRefusal::TreeOperation));
    }
    let deadline: Option<i64> = tx
        .query_row(
            "SELECT deadline_ms FROM roots WHERE id=?1",
            [root.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if deadline.is_some_and(|deadline| now >= deadline) {
        return Ok(Some(TreeRefusal::DeadlinePassed));
    }
    if let Some(refusal) = check_ancestors(tx, &ancestors, &guard.ancestors)? {
        return Ok(Some(refusal));
    }
    Ok((guard.bounds == Bounds::Exceeded).then_some(TreeRefusal::BoundExceeded))
}

/// The deadline of `session`'s tree, Unix ms; `None` outside a tree or for
/// a tree without one.
pub(super) fn tree_deadline(
    conn: &Connection,
    session: &SessionId,
) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT r.deadline_ms FROM sessions s JOIN roots r ON r.id=s.tree_root WHERE s.id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .flatten())
}

/// The durable stop intent, if any, that holds a tree session's queued
/// turns against expiry (§6.3), named as the submission gate names it: the
/// session is `closing` or closed ([`SubmissionGate::Closing`]), or an
/// open tree operation stops its turns (one on the root or an ancestor, or
/// a close of the session itself; a cancel's node keeps its own turns),
/// [`SubmissionGate::TreeCancel`] or [`SubmissionGate::TreeClose`]. A
/// session outside every tree has no deadline: a constraint failure.
pub(super) fn expiry_stop(
    conn: &Connection,
    session: &SessionId,
) -> Result<Option<SubmissionGate>, StoreError> {
    let (state, admission, root): (String, String, Option<String>) = conn
        .query_row(
            "SELECT state,admission,tree_root FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    let root = root.ok_or(StoreError::Constraint(
        "a session outside any tree has no tree deadline",
    ))?;
    if state == "closed" || admission == "closing" {
        return Ok(Some(SubmissionGate::Closing));
    }
    let ancestors = session_ancestors(conn, session.as_str())?;
    if !operation_covers_resume(conn, &root, session, &ancestors)? {
        return Ok(None);
    }
    let close = open_operation(conn, &root)?.is_some_and(|(_, close)| close);
    Ok(Some(if close {
        SubmissionGate::TreeClose
    } else {
        SubmissionGate::TreeCancel
    }))
}

/// The expiry sweep's candidates (§6.3): the queued turns, never submitted,
/// of a tree's open sessions with admission `open`. `sessions_tree` seeks
/// the open sessions and `turns_live` their live turns, so closed history
/// is never read; the tree's caps bound the rows.
pub(super) const TREE_QUEUED: &str = "SELECT s.id,t.number FROM sessions s
     JOIN turns t ON t.session_id=s.id AND t.state IN ('queued','running')
     WHERE s.tree_root=?1 AND s.state IN ('active','idle') AND s.admission='open'
       AND t.state='queued' AND t.submitted_at IS NULL";

/// The queued turns of `root`'s tree its deadline expires (§6.3):
/// [`TREE_QUEUED`]'s, less those an open tree operation stops.
pub(super) fn read_tree_expirable(
    conn: &Connection,
    root: &RootId,
) -> Result<Vec<(SessionId, TurnNumber)>, StoreError> {
    let mut statement = conn.prepare_cached(TREE_QUEUED).map_err(sql_error)?;
    let rows = statement
        .query_map([root.as_str()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    let open = open_operation(conn, root.as_str())?.is_some();
    let mut expirable = Vec::with_capacity(rows.len());
    for (session, number) in rows {
        let session = session_id(&session)?;
        let turn = TurnNumber::try_from(number).map_err(|_| StoreError::CorruptEvidence)?;
        if open && expiry_stop(conn, &session)?.is_some() {
            continue;
        }
        expirable.push((session, turn));
    }
    Ok(expirable)
}

/// Appends a turn's notice with its terminal or revision (§5.1, §7.1),
/// inside that transaction: a tree session's batch must carry it and one
/// outside a tree must not. The owner is derived from the child's row: its
/// parent session, else its root; the owner's head advances by one.
pub(super) fn append_notice(
    tx: &rusqlite::Transaction<'_>,
    (session, turn): (&SessionId, TurnNumber),
    revision: u32,
    notice: Option<&Value>,
    at: &str,
) -> Result<(), StoreError> {
    let (root, parent): (Option<String>, Option<String>) = tx
        .query_row(
            "SELECT tree_root,parent_session FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    let (root, notice) = match (root, notice) {
        (None, None) => return Ok(()),
        (Some(root), Some(notice)) => (root, notice),
        (None, Some(_)) => {
            return Err(StoreError::Constraint(
                "a session outside any tree has no notice",
            ));
        }
        (Some(_), None) => {
            return Err(StoreError::Constraint(
                "a tree session's terminal carries its notice",
            ));
        }
    };
    let text = json(notice)?;
    if text.len() > NOTICE_MAX {
        return Err(StoreError::Constraint("a notice is at most 4 KiB"));
    }
    let seq: i64 = match &parent {
        Some(parent) => tx.query_row(
            "UPDATE sessions SET mail_head=mail_head+1 WHERE id=?1 RETURNING mail_head",
            [parent.as_str()],
            |row| row.get(0),
        ),
        None => tx.query_row(
            "UPDATE roots SET mail_head=mail_head+1 WHERE id=?1 RETURNING mail_head",
            [root.as_str()],
            |row| row.get(0),
        ),
    }
    .map_err(sql_error)?;
    tx.execute(
        "INSERT INTO mail(owner,seq,child,turn,revision,notice,at_ms) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        params![
            parent.as_deref().unwrap_or(&root),
            seq,
            session.as_str(),
            turn.get(),
            revision,
            text,
            at_ms(at)?
        ],
    )
    .map_err(|error| match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::ConstraintViolation) => {
            StoreError::Constraint("a notice for this turn and revision exists")
        }
        _ => sql_error(error),
    })?;
    Ok(())
}

pub(super) fn commit_root(
    conn: &mut Connection,
    record: RootRecord,
    key: Option<&RootKey>,
) -> Result<ReceiptRecord, StoreError> {
    let TreeLimits {
        max_children,
        max_depth,
    } = record.limits;
    if !(1..=32).contains(&max_children) || !(1..=4).contains(&max_depth) {
        return Err(StoreError::Constraint("tree limits out of range"));
    }
    let receipt = json(&record.receipt)?;
    let ceiling = record.ceiling.as_ref().map(json).transpose()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM roots WHERE id=?1)
                 OR EXISTS(SELECT 1 FROM root_keys WHERE key=?2)",
            params![record.root_id.as_str(), key.map(|key| key.key.as_str())],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if exists {
        return Err(StoreError::Constraint("root or root key already recorded"));
    }
    tx.execute(
        "INSERT INTO roots(id,handle_hash,receipt,state,max_children,max_depth,deadline_ms,ceiling,label,created_ms,updated_ms)
         VALUES (?1,?2,?3,'open',?4,?5,?6,?7,?8,?9,?9)",
        params![
            record.root_id.as_str(),
            &record.handle_hash[..],
            receipt,
            max_children,
            max_depth,
            record.deadline_ms,
            ceiling,
            record.label,
            record.created_ms
        ],
    )
    .map_err(sql_error)?;
    if let Some(key) = key {
        tx.execute(
            "INSERT INTO root_keys(key,root_id,identity_len,identity_sha256,receipt) VALUES (?1,?2,?3,?4,?5)",
            params![
                key.key,
                record.root_id.as_str(),
                identity_len(&key.identity)?,
                &key.identity.sha256[..],
                receipt
            ],
        )
        .map_err(sql_error)?;
    }
    before_commit!("store.commit.receipt");
    commit(tx)?;
    Ok(ReceiptRecord {
        receipt: record.receipt,
    })
}

pub(super) fn read_root_key(
    conn: &Connection,
    key: &str,
) -> Result<Option<StoredRootKey>, StoreError> {
    let row: Option<(String, i64, Vec<u8>, String)> = conn
        .query_row(
            "SELECT root_id,identity_len,identity_sha256,receipt FROM root_keys WHERE key=?1",
            [key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    row.map(|(root, len, sha256, receipt)| {
        Ok(StoredRootKey {
            root_id: root_id(&root)?,
            identity: stored_identity(len, &sha256)?,
            receipt: parse(&receipt)?,
        })
    })
    .transpose()
}

fn root_state(state: &str) -> Result<RootState, StoreError> {
    match state {
        "open" => Ok(RootState::Open),
        "closing" => Ok(RootState::Closing),
        "closed" => Ok(RootState::Closed),
        _ => Err(StoreError::CorruptEvidence),
    }
}

fn cursor(head: i64, acked: i64) -> Result<MailCursor, StoreError> {
    Ok(MailCursor {
        head: unsigned(head)?,
        acked_through: unsigned(acked)?,
    })
}

pub(super) fn read_root(conn: &Connection, root: &RootId) -> Result<Option<RootRow>, StoreError> {
    /// The `roots` columns `read_root` reads, in order.
    type Row = (
        String,
        String,
        Option<String>,
        u32,
        u32,
        Option<i64>,
        Option<String>,
        i64,
        i64,
        Option<String>,
        i64,
        i64,
    );
    let row: Option<Row> = conn
        .query_row(
            "SELECT state,receipt,label,max_children,max_depth,deadline_ms,ceiling,
                mail_head,mail_acked,close_result,created_ms,updated_ms
             FROM roots WHERE id=?1",
            [root.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                ))
            },
        )
        .optional()
        .map_err(sql_error)?;
    let Some((
        state,
        receipt,
        label,
        max_children,
        max_depth,
        deadline_ms,
        ceiling,
        head,
        acked,
        close_result,
        created_ms,
        updated_ms,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(RootRow {
        root_id: root.clone(),
        state: root_state(&state)?,
        receipt: parse(&receipt)?,
        label,
        limits: TreeLimits {
            max_children,
            max_depth,
        },
        deadline_ms,
        ceiling: ceiling.as_deref().map(parse).transpose()?,
        mail: cursor(head, acked)?,
        close_result: close_result.as_deref().map(parse).transpose()?,
        created_ms,
        updated_ms,
    }))
}

/// The node's handle hash and every ancestor's, the root's included (§2):
/// whether one equals `hash`; `None` for no such node.
pub(super) fn authenticate_node(
    conn: &Connection,
    node: &Node,
    hash: &[u8; 32],
) -> Result<Option<bool>, StoreError> {
    let (own, root, session) = match node {
        Node::Root(root) => (
            conn.query_row(
                "SELECT handle_hash FROM roots WHERE id=?1",
                [root.as_str()],
                |row| row.get::<_, Vec<u8>>(0),
            ),
            None,
            None,
        ),
        Node::Session(session) => {
            let row: Option<(Vec<u8>, Option<String>)> = conn
                .query_row(
                    "SELECT handle_hash,tree_root FROM sessions WHERE id=?1",
                    [session.as_str()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(sql_error)?;
            let Some((own, root)) = row else {
                return Ok(None);
            };
            (Ok(own), root, Some(session.as_str()))
        }
    };
    let Some(own) = own.optional().map_err(sql_error)? else {
        return Ok(None);
    };
    let mut hashes = vec![own];
    if let Some(session) = session {
        let mut hash_of = conn
            .prepare_cached("SELECT handle_hash FROM sessions WHERE id=?1")
            .map_err(sql_error)?;
        for ancestor in session_ancestors(conn, session)? {
            hashes.push(
                hash_of
                    .query_row([ancestor.as_str()], |row| row.get(0))
                    .map_err(sql_error)?,
            );
        }
    }
    if let Some(root) = root {
        hashes.push(
            conn.query_row(
                "SELECT handle_hash FROM roots WHERE id=?1",
                [root.as_str()],
                |row| row.get(0),
            )
            .map_err(sql_error)?,
        );
    }
    // Every hash is compared, so the answer's time names no ancestor.
    Ok(Some(hashes.iter().fold(false, |found, stored| {
        hash_matches(stored, hash) | found
    })))
}

pub(super) fn read_session_tree(
    conn: &Connection,
    session: &SessionId,
) -> Result<Option<SessionTree>, StoreError> {
    let row: Option<(Option<String>, Option<String>, u32)> = conn
        .query_row(
            "SELECT tree_root,parent_session,depth FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let Some((root, parent, depth)) = row else {
        return Ok(None);
    };
    let Some(root) = root else {
        return Ok(Some(SessionTree::Outside));
    };
    let root = root_id(&root)?;
    let parent = match parent {
        Some(parent) => Node::Session(session_id(&parent)?),
        None => Node::Root(root.clone()),
    };
    Ok(Some(SessionTree::Member(SessionEdge {
        root,
        parent,
        depth,
    })))
}

/// A node's open direct children (ownership §3.11): through
/// `sessions_children` over the open states only.
pub(super) const CHILD_COUNTS: &str =
    "SELECT count(*),coalesce(sum(state='active'),0) FROM sessions
     WHERE tree_root=?1 AND parent_session IS ?2 AND state IN ('active','idle')";

fn child_counts(
    conn: &Connection,
    root: &str,
    parent: Option<&str>,
) -> Result<ChildCounts, StoreError> {
    conn.prepare_cached(CHILD_COUNTS)
        .map_err(sql_error)?
        .query_row(params![root, parent], |row| {
            Ok(ChildCounts {
                open: row.get(0)?,
                active: row.get(1)?,
            })
        })
        .map_err(sql_error)
}

/// A session's open direct children (§3.4, §3.11); none outside a tree.
pub(super) fn open_children(conn: &Connection, session: &SessionId) -> Result<u32, StoreError> {
    let root: Option<String> = conn
        .query_row(
            "SELECT tree_root FROM sessions WHERE id=?1",
            [session.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?
        .ok_or(StoreError::Constraint("session does not exist"))?;
    match root {
        None => Ok(0),
        Some(root) => Ok(child_counts(conn, &root, Some(session.as_str()))?.open),
    }
}

/// A session's mailbox cursor (§3.4 close result); the session exists.
pub(super) fn session_mail(
    conn: &Connection,
    session: &SessionId,
) -> Result<MailCursor, StoreError> {
    read_cursor(conn, &Node::Session(session.clone()))?
        .ok_or(StoreError::Constraint("session does not exist"))
}

/// A session's ownership facts for `status` (§3.11); the session exists.
pub(super) fn read_session_tree_status(
    conn: &Connection,
    session: &SessionId,
) -> Result<SessionTreeStatus, StoreError> {
    let tree = read_session_tree(conn, session)?.ok_or(StoreError::CorruptEvidence)?;
    let mail =
        read_cursor(conn, &Node::Session(session.clone()))?.ok_or(StoreError::CorruptEvidence)?;
    let children = match &tree {
        // Only a session in a tree can own children.
        SessionTree::Outside => ChildCounts::default(),
        SessionTree::Member(edge) => {
            child_counts(conn, edge.root.as_str(), Some(session.as_str()))?
        }
    };
    Ok(SessionTreeStatus {
        tree,
        children,
        mail,
    })
}

/// The queued and running turns of a tree's open sessions (§3.11): through
/// `sessions_tree` and `turns_live`, so closed history is never read.
pub(super) const TREE_TURNS: &str =
    "SELECT coalesce(sum(t.state='queued'),0),coalesce(sum(t.state='running'),0)
     FROM sessions s JOIN turns t ON t.session_id=s.id AND t.state IN ('queued','running')
     WHERE s.tree_root=?1 AND s.state IN ('active','idle')";

/// A root's `status` facts (§3.11); `None` for no such root.
pub(super) fn read_root_status(
    conn: &Connection,
    root: &RootId,
) -> Result<Option<RootStatus>, StoreError> {
    let Some(row) = read_root(conn, root)? else {
        return Ok(None);
    };
    let children = child_counts(conn, root.as_str(), None)?;
    let open_sessions: u32 = conn
        .prepare_cached(TREE_OPEN)
        .map_err(sql_error)?
        .query_row([root.as_str()], |row| row.get(0))
        .map_err(sql_error)?;
    let (queued_turns, running_turns): (u32, u32) = conn
        .prepare_cached(TREE_TURNS)
        .map_err(sql_error)?
        .query_row([root.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(sql_error)?;
    let operation = read_tree_op(conn, &TreeOpLookup::Open(root.clone()))?;
    Ok(Some(RootStatus {
        row,
        children,
        open_sessions,
        queued_turns,
        running_turns,
        operation,
    }))
}

/// The owner's cursor; `None` for no such owner.
fn read_cursor(conn: &Connection, owner: &Node) -> Result<Option<MailCursor>, StoreError> {
    let sql = match owner {
        Node::Root(_) => "SELECT mail_head,mail_acked FROM roots WHERE id=?1",
        Node::Session(_) => "SELECT mail_head,mail_acked FROM sessions WHERE id=?1",
    };
    conn.query_row(sql, [owner.as_str()], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
    })
    .optional()
    .map_err(sql_error)?
    .map(|(head, acked)| cursor(head, acked))
    .transpose()
}

pub(super) fn read_mail_page(
    conn: &Connection,
    query: &MailQuery,
) -> Result<Option<MailPage>, StoreError> {
    let Some(cursor) = read_cursor(conn, &query.owner)? else {
        return Ok(None);
    };
    let after = query.after.unwrap_or(cursor.acked_through);
    let mut notices = Vec::new();
    if after < cursor.head {
        let start = i64::try_from(after).map_err(|_| StoreError::CorruptEvidence)?;
        let mut statement = conn
            .prepare_cached(
                "SELECT seq,child,turn,revision,notice,at_ms FROM mail
                 WHERE owner=?1 AND seq>?2 ORDER BY seq LIMIT ?3",
            )
            .map_err(sql_error)?;
        let mut rows = statement
            .query(params![query.owner.as_str(), start, query.limit])
            .map_err(sql_error)?;
        let mut bytes = 0_usize;
        while let Some(row) = rows.next().map_err(sql_error)? {
            let notice: String = row.get(4).map_err(sql_error)?;
            // Each notice is at most 4 KiB, so the first always fits.
            if bytes + notice.len() + 192 > PAGE_MAX - PAGE_WRAPPER {
                break;
            }
            bytes += notice.len() + 192;
            let child: String = row.get(1).map_err(sql_error)?;
            notices.push(MailNotice {
                seq: unsigned(row.get(0).map_err(sql_error)?)?,
                child: session_id(&child)?,
                turn: TurnNumber::try_from(row.get::<_, u32>(2).map_err(sql_error)?)
                    .map_err(|_| StoreError::CorruptEvidence)?,
                revision: row.get(3).map_err(sql_error)?,
                notice: RawValue::from_string(notice).map_err(|_| StoreError::CorruptEvidence)?,
                at_ms: row.get(5).map_err(sql_error)?,
            });
        }
    }
    let next_after = notices.last().map_or(after, |notice| notice.seq);
    Ok(Some(MailPage {
        notices,
        next_after,
        cursor,
    }))
}

/// `acked_through := max(acked_through, through)`, refused above the head
/// (§3.6, §7.1). Any owner state is allowed.
pub(super) fn commit_mail_ack(
    conn: &mut Connection,
    owner: &Node,
    through: u64,
) -> Result<MailCursor, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let cursor =
        read_cursor(&tx, owner)?.ok_or(StoreError::Constraint("mailbox owner does not exist"))?;
    if through > cursor.head {
        return Err(StoreError::Refused("ack through is above the mailbox head"));
    }
    if through <= cursor.acked_through {
        return Ok(cursor);
    }
    let sql = match owner {
        Node::Root(_) => "UPDATE roots SET mail_acked=?2 WHERE id=?1",
        Node::Session(_) => "UPDATE sessions SET mail_acked=?2 WHERE id=?1",
    };
    let through_column = i64::try_from(through).map_err(|_| StoreError::CorruptEvidence)?;
    tx.execute(sql, params![owner.as_str(), through_column])
        .map_err(sql_error)?;
    before_commit!("store.commit.mail_ack");
    commit(tx)?;
    Ok(MailCursor {
        head: cursor.head,
        acked_through: through,
    })
}

/// The open sessions of `root`'s tree strictly below `node` (the whole
/// tree for no node), deepest first: at most [`TREE_SESSIONS`] (§6.2),
/// sought through `sessions_tree` over the open states only. Ancestors may
/// be closed (§8.6), so each candidate's parents are read by key.
pub(super) const SUBTREE_OPEN: &str = "SELECT x.id FROM sessions x
     LEFT JOIN sessions p1 ON p1.id=x.parent_session
     LEFT JOIN sessions p2 ON p2.id=p1.parent_session
     WHERE x.tree_root=?1 AND x.state IN ('active','idle')
       AND (?2 IS NULL OR x.parent_session=?2 OR p1.parent_session=?2 OR p2.parent_session=?2)
     ORDER BY x.depth DESC, x.id";

fn subtree_open(
    conn: &Connection,
    root: &str,
    node: Option<&str>,
) -> Result<Vec<String>, StoreError> {
    let mut statement = conn.prepare_cached(SUBTREE_OPEN).map_err(sql_error)?;
    statement
        .query_map(params![root, node], |row| row.get(0))
        .map_err(sql_error)?
        .collect::<Result<Vec<String>, _>>()
        .map_err(sql_error)
}

/// The node's root and, for a session node, the session; a session
/// outside any tree is a constraint failure.
fn node_root(conn: &Connection, node: &Node) -> Result<(String, Option<String>), StoreError> {
    match node {
        Node::Root(root) => Ok((root.as_str().to_owned(), None)),
        Node::Session(session) => {
            let root: Option<String> = conn
                .query_row(
                    "SELECT tree_root FROM sessions WHERE id=?1",
                    [session.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
                .ok_or(StoreError::Constraint("session does not exist"))?;
            let root = root.ok_or(StoreError::Constraint("session is outside any tree"))?;
            Ok((root, Some(session.as_str().to_owned())))
        }
    }
}

fn index_violation(error: rusqlite::Error) -> StoreError {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::ConstraintViolation) => StoreError::Constraint(
            "the tree has an open operation, or already holds the operation key",
        ),
        _ => sql_error(error),
    }
}

/// Now on the deadline clock, read inside a transaction, and the deadline
/// `after_ms` later (§3.8).
fn op_deadline(clock: &OnceLock<DeadlineClock>, after_ms: i64) -> Result<(i64, i64), StoreError> {
    let now = deadline_now(clock);
    let deadline = now
        .checked_add(after_ms)
        .ok_or(StoreError::Constraint("operation deadline out of range"))?;
    Ok((now, deadline))
}

/// The intent at acceptance (§3.8): targets captured, the row inserted
/// (the unique indexes refuse a second open operation or a reused key),
/// and for close the `closing` marks, in one transaction. Acceptance time
/// and the operation deadline are read from the deadline clock inside it.
pub(super) fn commit_tree_op(
    conn: &mut Connection,
    intent: &TreeOpIntent,
    clock: &OnceLock<DeadlineClock>,
) -> Result<TreeOpRow, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let (created_ms, deadline_ms) = op_deadline(clock, intent.after_ms)?;
    let (root, node) = node_root(&tx, &intent.node)?;
    let root_state: String = tx
        .query_row(
            "SELECT state FROM roots WHERE id=?1",
            [root.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    let closing = matches!(intent.kind, TreeOpKind::Close(_));
    if closing && node.is_none() && root_state == "closed" {
        return Err(StoreError::Refused("root is closed"));
    }
    let sessions = subtree_open(&tx, &root, node.as_deref())?;
    let targets = if closing {
        sessions.clone()
    } else {
        let mut turns = tx.prepare_cached(LIVE_TURNS).map_err(sql_error)?;
        let mut sorted = sessions.clone();
        sorted.sort();
        let mut addresses = Vec::new();
        for session in &sorted {
            for number in turns
                .query_map([session.as_str()], |row| row.get::<_, u32>(0))
                .map_err(sql_error)?
            {
                addresses.push(format!("{session}/{}", number.map_err(sql_error)?));
            }
        }
        addresses
    };
    let (kind, mode) = kind_columns(intent.kind);
    let id: i64 = tx
        .query_row(
            "INSERT INTO tree_ops(root,node_session,kind,op_key,identity_len,identity_sha256,mode,deadline_ms,targets,created_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) RETURNING id",
            params![
                root,
                node,
                kind,
                intent.key.as_ref().map(|key| key.op_key.as_str()),
                intent.key.as_ref().map(|key| identity_len(&key.identity)).transpose()?,
                intent.key.as_ref().map(|key| &key.identity.sha256[..]),
                mode,
                deadline_ms,
                serde_json::to_string(&targets).map_err(|error| StoreError::Write(error.to_string()))?,
                created_ms
            ],
            |row| row.get(0),
        )
        .map_err(index_violation)?;
    if closing {
        let mut mark = tx
            .prepare_cached(
                "UPDATE sessions SET admission='closing' WHERE id=?1 AND state!='closed'",
            )
            .map_err(sql_error)?;
        for session in sessions.iter().chain(node.iter()) {
            mark.execute([session.as_str()]).map_err(sql_error)?;
        }
        if node.is_none() {
            tx.execute(
                "UPDATE roots SET state='closing',updated_ms=?2 WHERE id=?1",
                params![root, created_ms],
            )
            .map_err(sql_error)?;
        }
    }
    let row = read_tree_op_row(&tx, "id=?1", params![id])?.ok_or(StoreError::CorruptEvidence)?;
    before_commit!("store.commit.tree_op");
    commit(tx)?;
    Ok(row)
}

/// A session's queued and running turns in order, through the partial
/// index `turns_live`: terminal history is never read.
pub(super) const LIVE_TURNS: &str = "SELECT number FROM turns
     WHERE session_id=?1 AND state IN ('queued','running') ORDER BY number";

fn kind_columns(kind: TreeOpKind) -> (&'static str, Option<&'static str>) {
    match kind {
        TreeOpKind::Cancel => ("cancel", None),
        TreeOpKind::Close(CloseMode::Graceful) => ("close", Some("graceful")),
        TreeOpKind::Close(CloseMode::Force) => ("close", Some("force")),
    }
}

/// A joining close escalates monotonically (§3.8); its deadline is
/// `after_ms` from now on the deadline clock, read inside the transaction.
pub(super) fn commit_tree_op_escalation(
    conn: &mut Connection,
    (op, mode, after_ms): (TreeOpId, CloseMode, i64),
    clock: &OnceLock<DeadlineClock>,
) -> Result<TreeOpRow, StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let (_, deadline_ms) = op_deadline(clock, after_ms)?;
    let force = mode == CloseMode::Force;
    let changed = tx
        .execute(
            "UPDATE tree_ops SET mode=CASE WHEN ?2 THEN 'force' ELSE mode END,
                deadline_ms=min(deadline_ms,?3)
             WHERE id=?1 AND kind='close' AND done_ms IS NULL",
            params![op.0, force, deadline_ms],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint("no open close operation"));
    }
    let row = read_tree_op_row(&tx, "id=?1", params![op.0])?.ok_or(StoreError::CorruptEvidence)?;
    before_commit!("store.commit.tree_op");
    commit(tx)?;
    Ok(row)
}

/// Completes an open operation that is not a root close (§3.9, §3.10).
pub(super) fn commit_tree_op_done(
    conn: &mut Connection,
    op: TreeOpId,
    result: &Value,
    done_ms: i64,
) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let changed = tx
        .execute(
            "UPDATE tree_ops SET done_ms=?2,result=?3 WHERE id=?1 AND done_ms IS NULL
               AND NOT (kind='close' AND node_session IS NULL)",
            params![op.0, done_ms, json(result)?],
        )
        .map_err(sql_error)?;
    if changed != 1 {
        return Err(StoreError::Constraint(
            "no open operation, or a root close, which completes with its root",
        ));
    }
    before_commit!("store.commit.tree_op_done");
    commit(tx)
}

/// The root's `closed` state, `close_result`, and its close operation's
/// result and `done`, together (§3.10, §7.1).
pub(super) fn commit_root_closed(
    conn: &mut Connection,
    closure: &RootClosure,
) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql_error)?;
    let op: Option<(String, Option<String>, String, Option<i64>)> = tx
        .query_row(
            "SELECT root,node_session,kind,done_ms FROM tree_ops WHERE id=?1",
            [closure.op.0],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let Some((root, None, kind, done)) = op else {
        return Err(StoreError::Constraint("no root operation under the id"));
    };
    let state: String = tx
        .query_row(
            "SELECT state FROM roots WHERE id=?1",
            [root.as_str()],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if state == "closed" {
        return Err(StoreError::Refused("root is closed"));
    }
    if kind != "close" || done.is_some() || state != "closing" {
        return Err(StoreError::Constraint(
            "a root closes only with its open close operation",
        ));
    }
    let open: bool = tx
        .prepare_cached(TREE_HAS_OPEN)
        .map_err(sql_error)?
        .query_row([root.as_str()], |row| row.get(0))
        .map_err(sql_error)?;
    if open {
        return Err(StoreError::Refused("the tree has open sessions"));
    }
    tx.execute(
        "UPDATE roots SET state='closed',close_result=?2,updated_ms=?3 WHERE id=?1",
        params![root, json(&closure.close_result)?, closure.done_ms],
    )
    .map_err(sql_error)?;
    tx.execute(
        "UPDATE tree_ops SET done_ms=?2,result=?3 WHERE id=?1",
        params![closure.op.0, closure.done_ms, json(&closure.result)?],
    )
    .map_err(sql_error)?;
    before_commit!("store.commit.root_closed");
    commit(tx)
}

const TREE_OP_COLUMNS: &str = "id,root,node_session,kind,op_key,identity_len,identity_sha256,
    mode,deadline_ms,targets,created_ms,done_ms,result";

/// One `tree_ops` row matching `filter`.
fn read_tree_op_row(
    conn: &Connection,
    filter: &str,
    values: impl rusqlite::Params,
) -> Result<Option<TreeOpRow>, StoreError> {
    let mut statement = conn
        .prepare_cached(&format!(
            "SELECT {TREE_OP_COLUMNS} FROM tree_ops WHERE {filter}"
        ))
        .map_err(sql_error)?;
    let mut rows = statement.query(values).map_err(sql_error)?;
    rows.next().map_err(sql_error)?.map(tree_op_row).transpose()
}

fn tree_op_row(row: &rusqlite::Row<'_>) -> Result<TreeOpRow, StoreError> {
    let text = |index: usize| row.get::<_, String>(index).map_err(sql_error);
    let optional = |index: usize| row.get::<_, Option<String>>(index).map_err(sql_error);
    let root = text(1)?;
    let node = match optional(2)? {
        Some(session) => Node::Session(session_id(&session)?),
        None => Node::Root(root_id(&root)?),
    };
    let kind = match (text(3)?.as_str(), optional(7)?.as_deref()) {
        ("cancel", None) => TreeOpKind::Cancel,
        ("close", Some("graceful")) => TreeOpKind::Close(CloseMode::Graceful),
        ("close", Some("force")) => TreeOpKind::Close(CloseMode::Force),
        _ => return Err(StoreError::CorruptEvidence),
    };
    let key = match (
        optional(4)?,
        row.get::<_, Option<i64>>(5).map_err(sql_error)?,
        row.get::<_, Option<Vec<u8>>>(6).map_err(sql_error)?,
    ) {
        (None, None, None) => None,
        (Some(op_key), Some(len), Some(sha256)) => Some(TreeOpKey {
            op_key,
            identity: stored_identity(len, &sha256)?,
        }),
        _ => return Err(StoreError::CorruptEvidence),
    };
    let captured: Vec<String> =
        serde_json::from_str(&text(9)?).map_err(|_| StoreError::CorruptEvidence)?;
    let targets = match kind {
        TreeOpKind::Cancel => TreeTargets::Turns(
            captured
                .iter()
                .map(|address| {
                    let (session, turn) =
                        address.split_once('/').ok_or(StoreError::CorruptEvidence)?;
                    let turn: u32 = turn.parse().map_err(|_| StoreError::CorruptEvidence)?;
                    Ok((
                        session_id(session)?,
                        TurnNumber::try_from(turn).map_err(|_| StoreError::CorruptEvidence)?,
                    ))
                })
                .collect::<Result<_, StoreError>>()?,
        ),
        TreeOpKind::Close(_) => TreeTargets::Sessions(
            captured
                .iter()
                .map(|session| session_id(session))
                .collect::<Result<_, _>>()?,
        ),
    };
    Ok(TreeOpRow {
        id: TreeOpId(row.get(0).map_err(sql_error)?),
        root: root_id(&root)?,
        node,
        kind,
        key,
        deadline_ms: row.get(8).map_err(sql_error)?,
        targets,
        created_ms: row.get(10).map_err(sql_error)?,
        done_ms: row.get(11).map_err(sql_error)?,
        result: optional(12)?.as_deref().map(parse).transpose()?,
    })
}

pub(super) fn read_tree_op(
    conn: &Connection,
    lookup: &TreeOpLookup,
) -> Result<Option<TreeOpRow>, StoreError> {
    match lookup {
        TreeOpLookup::Key(root, key) => {
            read_tree_op_row(conn, "root=?1 AND op_key=?2", params![root.as_str(), key])
        }
        TreeOpLookup::Open(root) => {
            read_tree_op_row(conn, "root=?1 AND done_ms IS NULL", params![root.as_str()])
        }
        TreeOpLookup::Covering(session) => {
            let root: Option<String> = conn
                .query_row(
                    "SELECT tree_root FROM sessions WHERE id=?1",
                    [session.as_str()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
                .flatten();
            let Some(root) = root else {
                return Ok(None);
            };
            let ancestors = session_ancestors(conn, session.as_str())?;
            if !operation_covers_resume(conn, &root, session, &ancestors)? {
                return Ok(None);
            }
            read_tree_op_row(conn, "root=?1 AND done_ms IS NULL", params![root])
        }
    }
}

/// Open operations in root order after root ?1, through `tree_ops_open`
/// (one per tree): completed operations are never read.
pub(super) const OPEN_OPS_PAGE: &str = "SELECT id,root,node_session,kind,op_key,identity_len,
     identity_sha256,mode,deadline_ms,targets,created_ms,done_ms,result FROM tree_ops
     WHERE done_ms IS NULL AND root>?1 ORDER BY root LIMIT ?2";

pub(super) fn read_open_tree_ops(
    conn: &Connection,
    after: Option<&RootId>,
    limit: u32,
) -> Result<Vec<TreeOpRow>, StoreError> {
    let mut statement = conn.prepare_cached(OPEN_OPS_PAGE).map_err(sql_error)?;
    let mut rows = statement
        .query(params![after.map_or("", RootId::as_str), limit])
        .map_err(sql_error)?;
    let mut ops = Vec::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        ops.push(tree_op_row(row)?);
    }
    Ok(ops)
}

/// The evidence rows (§3.11), driven from the unproven anchors in id order:
/// a turn anchor names its session; a server anchor yields one row per link
/// of a turn to it, naming that turn's session, or one row naming none.
/// The predicate is the close and status cleanup predicate's
/// (`session_cleanup_uncertain`), read daemon-wide. Ordered by the anchor
/// only, which `anchors_unproven` already yields, so rows stream and the
/// limit bounds the rows examined, even inside one server anchor's links.
pub(super) const EVIDENCE_ROWS: &str =
    "SELECT coalesce(a.owner_session,l.session_id) FROM anchors a
     LEFT JOIN server_turns l ON a.owner_server IS NOT NULL AND l.anchor_id=a.anchor_id
     WHERE a.absence_time IS NULL ORDER BY a.anchor_id LIMIT ?1";

/// Whether session ?1 is in scope: in tree ?2 and, for a session node ?3,
/// below it, or ?3 itself when ?4 (depth ≤ 4: three session ancestors).
const IN_SCOPE: &str = "SELECT EXISTS(SELECT 1 FROM sessions x
     LEFT JOIN sessions p1 ON p1.id=x.parent_session
     LEFT JOIN sessions p2 ON p2.id=p1.parent_session
     WHERE x.id=?1 AND x.tree_root=?2
       AND (?3 IS NULL OR (?4 AND x.id=?3) OR x.parent_session=?3
            OR p1.parent_session=?3 OR p2.parent_session=?3))";

pub(super) fn read_cleanup_evidence(
    conn: &Connection,
    node: &Node,
    scope: EvidenceScope,
) -> Result<CleanupEvidence, StoreError> {
    let (root, session) = node_root(conn, node)?;
    let include_node = scope == EvidenceScope::NodeAndDescendants;
    let mut statement = conn.prepare_cached(EVIDENCE_ROWS).map_err(sql_error)?;
    let scan = i64::try_from(EVIDENCE_SCAN).map_err(|_| StoreError::CorruptEvidence)?;
    let rows = statement
        .query_map([scan], |row| row.get::<_, Option<String>>(0))
        .map_err(sql_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(sql_error)?;
    // At most EVIDENCE_SCAN rows are examined; reaching the cap may have
    // left rows unread, so it is conservatively incomplete.
    let incomplete = rows.len() >= EVIDENCE_SCAN;
    let seen: BTreeSet<String> = rows.into_iter().flatten().collect();
    let mut in_scope = conn.prepare_cached(IN_SCOPE).map_err(sql_error)?;
    let mut sessions = Vec::new();
    let mut total = 0_u64;
    for candidate in seen {
        let matches: bool = in_scope
            .query_row(params![candidate, root, session, include_node], |row| {
                row.get(0)
            })
            .map_err(sql_error)?;
        if matches {
            total += 1;
            if sessions.len() < EVIDENCE_SESSIONS {
                sessions.push(session_id(&candidate)?);
            }
        }
    }
    Ok(CleanupEvidence {
        sessions,
        total,
        incomplete,
    })
}

/// A session's latest turn's state.
const LATEST_STATE: &str =
    "SELECT state FROM turns WHERE session_id=?1 ORDER BY number DESC LIMIT 1";

/// A session's queued and running turns, through `turns_live`.
const LIVE_COUNTS: &str = "SELECT coalesce(sum(state='queued'),0),coalesce(sum(state='running'),0)
     FROM turns WHERE session_id=?1 AND state IN ('queued','running')";

/// Tree `wait`'s read (§3.7): the node's open descendants, read through
/// `sessions_tree` and `turns_live` only, so closed history is never read.
pub(super) fn read_tree_settle(
    conn: &Connection,
    node: &Node,
) -> Result<Option<TreeSettle>, StoreError> {
    let Some(mail) = read_cursor(conn, node)? else {
        return Ok(None);
    };
    let (root, session) = match node {
        Node::Root(root) => (root.as_str().to_owned(), None),
        Node::Session(session) => {
            let root: Option<String> = conn
                .query_row(
                    "SELECT tree_root FROM sessions WHERE id=?1",
                    [session.as_str()],
                    |row| row.get(0),
                )
                .map_err(sql_error)?;
            let Some(root) = root else {
                // Outside every tree: no subtree, no operation.
                return Ok(Some(TreeSettle {
                    mail,
                    ..TreeSettle::default()
                }));
            };
            (root, Some(session.as_str()))
        }
    };
    // One on the root covers every node; one on a session, that session
    // and its subtree, never the root.
    let operation_open = match (open_operation(conn, &root)?, session) {
        (Some((None, _)), _) => true,
        (Some((Some(op_node), _)), Some(session)) => {
            op_node == session || session_ancestors(conn, session)?.contains(&op_node)
        }
        (None, _) | (Some((Some(_), _)), None) => false,
    };
    let mut settle = TreeSettle {
        operation_open,
        mail,
        ..TreeSettle::default()
    };
    let mut latest = conn.prepare_cached(LATEST_STATE).map_err(sql_error)?;
    let mut live = conn.prepare_cached(LIVE_COUNTS).map_err(sql_error)?;
    for member in subtree_open(conn, &root, session)? {
        settle.open_sessions += 1;
        let state: Option<String> = latest
            .query_row([member.as_str()], |row| row.get(0))
            .optional()
            .map_err(sql_error)?;
        match state.as_deref() {
            Some("completed") => settle.completed += 1,
            Some("failed") => settle.failed += 1,
            Some("cancelled") => settle.cancelled += 1,
            Some("unknown") => settle.unknown += 1,
            Some("queued" | "running") | None => {}
            Some(_) => return Err(StoreError::CorruptEvidence),
        }
        let (queued, running): (u32, u32) = live
            .query_row([member.as_str()], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(sql_error)?;
        settle.queued += queued;
        settle.running += running;
    }
    Ok(Some(settle))
}

/// Whether turn (?1, ?2) has outstanding cleanup evidence (§3.11): an
/// anchor it owns, one seek of `anchors_unproven_turn`, or the server
/// anchor its link names (one primary-key seek each), whose absence is not
/// proved. Other turns' evidence is never read.
pub(super) const UNPROVEN_TURN: &str = "SELECT EXISTS(SELECT 1 FROM anchors
         WHERE absence_time IS NULL AND owner_session=?1 AND owner_turn=?2)
     OR EXISTS(SELECT 1 FROM server_turns l JOIN anchors a ON a.anchor_id=l.anchor_id
         WHERE l.session_id=?1 AND l.turn=?2 AND a.absence_time IS NULL)";

/// Captured cancel targets as they stand (§3.9): each turn's state, whether
/// it has a durable submission, its terminal's `cancel`, and a submitted
/// terminal turn's own outstanding cleanup evidence.
pub(super) fn read_target_turns(
    conn: &Connection,
    turns: &[(SessionId, TurnNumber)],
) -> Result<Vec<TargetTurn>, StoreError> {
    let mut row = conn
        .prepare_cached(
            "SELECT state,submitted_at IS NOT NULL FROM turns WHERE session_id=?1 AND number=?2",
        )
        .map_err(sql_error)?;
    let mut unproven_turn = conn.prepare_cached(UNPROVEN_TURN).map_err(sql_error)?;
    let mut targets = Vec::with_capacity(turns.len());
    for (session, turn) in turns {
        let (state, submitted): (String, bool) = row
            .query_row(params![session.as_str(), turn.get()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .optional()
            .map_err(sql_error)?
            .ok_or(StoreError::CorruptEvidence)?;
        let (cancel, unproven) = if matches!(state.as_str(), "queued" | "running") {
            (None, false)
        } else {
            let cancel = super::sql::read_terminal_facts(conn, session, *turn)?
                .ok_or(StoreError::CorruptEvidence)?
                .cancel;
            let unproven = submitted
                && unproven_turn
                    .query_row(params![session.as_str(), turn.get()], |row| row.get(0))
                    .map_err(sql_error)?;
            (cancel, unproven)
        };
        targets.push(TargetTurn {
            session: session.clone(),
            turn: *turn,
            state,
            submitted,
            cancel,
            unproven,
        });
    }
    Ok(targets)
}

#[cfg(test)]
mod tests;
