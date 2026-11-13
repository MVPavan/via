//! Ownership trees in Core (ownership §2, §3, §5): `root/open`, a child's
//! parent at spawn, the tree guard of a resume, the mailbox and its
//! acknowledgement, a root's `status`, and the notice every terminal or
//! revision of a tree session's turn carries.

use std::time::SystemTime;

use serde_json::{Value, json};
use via_store::{
    ChildSpawn, MailPage, Node, ReceiptRecord, RootId, RootKey, RootRecord, RootRow, SpawnKey,
    SpawnRecord, StoreError, TREE_SESSIONS, TreeGuard, TreeReceipt, TreeRefusal,
};

use super::{Engine, lock};
use crate::api::{
    MailAckParams, MailboxParams, Named, RootOpenParams, new_root_id, parse_node, retry_key,
    rfc3339,
};
use crate::intake::Frozen;
use crate::{ApiError, SessionId, SpawnParams, TurnNumber, hash_handle, retry_identity};

/// A tree session's turn notice (ownership §3.5, §5.1), from the turn's C1
/// envelope: metadata of the terminal only, never text, structured output
/// or vendor data. `None` for a session outside every tree, whose
/// terminals carry none (§7.1). Its warning codes are distinct, from C1's
/// closed list, so with the label at most 120 bytes it stays far below
/// 4 KiB.
pub(super) fn notice(frozen: &Frozen, envelope: &Value) -> Option<Value> {
    if !frozen.in_tree {
        return None;
    }
    let mut warnings: Vec<&str> = Vec::new();
    for code in envelope["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|warning| warning["code"].as_str())
    {
        if !warnings.contains(&code) {
            warnings.push(code);
        }
    }
    Some(json!({
        "child": envelope["session_id"],
        "turn": envelope["address"],
        "label": frozen.label,
        "state": envelope["state"],
        "revision": envelope["revision"],
        "failure_class": envelope["failure"]["class"],
        "stop_reason": envelope["stop_reason"],
        "cleanup": envelope["cancel"]["cleanup"],
        "ended_at": envelope["timestamps"]["ended_at"],
        "auto_declined_requests_total": envelope["auto_declined_requests_total"],
        "warnings": warnings,
    }))
}

/// A spawn's authenticated parent (ownership §2, §3.3): the root, its row
/// (for the limits a refusal names) and the parent handle's hash, which the
/// retry identity holds.
pub(super) struct Parent {
    pub(super) root: RootRow,
    pub(super) hash: [u8; 32],
}

/// A child's receipt members (ownership §3.3): its parent, root and depth,
/// and its effective tree deadline, the root's `deadline_at`.
pub(super) fn child_receipt(receipt: &mut Value, parent: &Parent) {
    let root = parent.root.root_id.as_str();
    receipt["parent"] = root.into();
    receipt["root"] = root.into();
    receipt["depth"] = 1.into();
    receipt["effective"]["tree_deadline_at"] = parent.root.deadline_ms.map(at_of).into();
}

/// Unix milliseconds of `at`.
fn unix_ms(at: SystemTime) -> i64 {
    at.duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .and_then(|since| i64::try_from(since.as_millis()).ok())
        .unwrap_or(0)
}

/// Unix milliseconds as RFC 3339.
fn at_of(ms: i64) -> String {
    super::deadline::deadline_at(ms)
}

/// `tree_deadline_passed` with the tree's `deadline_at` (ownership §3.12).
pub(super) fn deadline_passed(deadline: Option<i64>) -> ApiError {
    ApiError::tree_deadline_passed(deadline.map(at_of).as_deref())
}

/// The C1 error of a tree receipt's refusal (ownership §3.3, §3.12).
pub(super) fn refused(refusal: TreeRefusal, root: Option<&RootRow>) -> ApiError {
    match refusal {
        TreeRefusal::ParentClosed => ApiError::naming(
            ApiError::SESSION_CLOSED,
            Named::field("parent"),
            "the parent is closing or closed",
        ),
        TreeRefusal::TreeOperation => ApiError::TREE_OPERATION,
        TreeRefusal::DeadlinePassed => deadline_passed(root.and_then(|root| root.deadline_ms)),
        TreeRefusal::MaxDepth => {
            ApiError::tree_limit("max_depth", root.map_or(1, |root| root.limits.max_depth))
        }
        TreeRefusal::MaxChildren => ApiError::tree_limit(
            "max_children",
            root.map_or(0, |root| root.limits.max_children),
        ),
        TreeRefusal::TreeSessions => ApiError::tree_limit("tree_sessions", TREE_SESSIONS),
        TreeRefusal::AncestorChanged => ApiError::PARENT_CHANGED,
    }
}

/// A tree resume's refusal; a deadline refusal names `deadline`, the
/// root's (ownership §3.12).
pub(super) fn resume_refused(refusal: TreeRefusal, deadline: Option<i64>) -> ApiError {
    if matches!(refusal, TreeRefusal::DeadlinePassed) {
        deadline_passed(deadline)
    } else {
        refused(refusal, None)
    }
}

impl Engine {
    /// Commits a child's spawn receipt (ownership §8.1): the tree checks
    /// re-read inside its transaction; a root parent has no ancestor
    /// session. A refusal wrote nothing and is the outer error. The tree's
    /// deadline is checked on the tree clock first (ownership §6.3), which
    /// the deadline timers keep too; Store checks it again at the
    /// receipt's time.
    pub(super) async fn commit_child(
        &self,
        record: SpawnRecord,
        key: Option<SpawnKey>,
        parent: &Parent,
    ) -> Result<Result<ReceiptRecord, StoreError>, ApiError> {
        if self.trees.passed(parent.root.deadline_ms) {
            return Err(refused(TreeRefusal::DeadlinePassed, Some(&parent.root)));
        }
        let child = ChildSpawn {
            parent: Node::Root(parent.root.root_id.clone()),
            ancestors: Vec::new(),
        };
        match self.store.commit_child_spawn(record, key, child).await {
            Ok(TreeReceipt::Committed(stored)) => Ok(Ok(stored)),
            Ok(TreeReceipt::Refused(refusal)) => Err(refused(refusal, Some(&parent.root))),
            Err(error) => Ok(Err(error)),
        }
    }

    /// The ownership §3.2 `root/open`: the handle hashed, the limits
    /// checked and the identity streamed with no lock held; under
    /// `admission` a keyed retry is looked up first (ownership §2): the
    /// same key, handle and byte-identical params replay the stored
    /// receipt, anything else under the key is `idempotency_conflict`. Then
    /// the disk floor, the stop and the root row, its handle hash and key
    /// in one transaction before the reply.
    pub async fn root_open(
        &self,
        params: RootOpenParams,
        raw_params: &str,
    ) -> Result<Value, ApiError> {
        let hash = hash_handle(&params.handle)?;
        let limits = params.limits()?;
        // Ownership §3.2: converted once to an absolute time at receipt.
        let deadline = params.deadline_at(self.trees.now_ms())?;
        let key = retry_key(params.idempotency_key.as_deref())?
            .map(|key| {
                retry_identity(raw_params, &hash, None).map(|identity| RootKey {
                    key: key.to_owned(),
                    identity,
                })
            })
            .transpose()?;
        let free = self.free_space().await;
        let admission = self.admission.lock().await;
        // Runtime §7: no new mutation, not even a keyed replay, after a failed write.
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        if let Some(key) = &key
            && let Some(stored) = self
                .store
                .root_key(&key.key)
                .await
                .map_err(|_| ApiError::STORE)?
        {
            return if stored.identity == key.identity {
                Ok(stored.receipt)
            } else {
                Err(ApiError::IDEMPOTENCY_CONFLICT)
            };
        }
        self.floor_admits(free.as_ref())?;
        if lock(&self.signal.stop).is_some() {
            return Err(ApiError::DAEMON_STOPPING);
        }
        let root_id = new_root_id()?;
        let now = SystemTime::now();
        let receipt = json!({
            "root_id": root_id.as_str(),
            "state": "open",
            "label": params.label,
            "limits": {"max_children": limits.max_children, "max_depth": limits.max_depth},
            "deadline_at": deadline.map(at_of),
            "ceiling": null,
            "created_at": rfc3339(now),
        });
        let committed = self
            .store
            .commit_root(
                RootRecord {
                    root_id,
                    handle_hash: hash,
                    receipt: receipt.clone(),
                    label: params.label,
                    limits,
                    deadline_ms: deadline,
                    ceiling: None,
                    created_ms: unix_ms(now),
                },
                key,
            )
            .await;
        match committed {
            Ok(_) => Ok(receipt),
            // Task 4 design §5.4: refused before `BEGIN`; not a Store failure.
            Err(StoreError::WalFull) => Err(ApiError::WAL_FULL),
            Err(error) => Err(self.receipt_failed(&error, &admission)),
        }
    }

    /// A spawn's `parent` and `parent_handle` (ownership §2, §3.3), checked
    /// before any prompt I/O or lock: both or neither; a session parent is
    /// refused until session parents land; the root exists
    /// (`root_not_found`) and the handle is its own (`invalid_handle`
    /// naming `parent_handle`). Edges and handles never change, so the
    /// check holds when the receipt commits. `None` without a parent.
    pub(super) async fn spawn_parent(
        &self,
        params: &SpawnParams,
    ) -> Result<Option<Parent>, ApiError> {
        let (parent, handle) = match (&params.parent, &params.parent_handle) {
            (None, None) => return Ok(None),
            (Some(parent), Some(handle)) => (parent, handle),
            (Some(_), None) => {
                return Err(ApiError::naming(
                    ApiError::INVALID_PARAMS,
                    Named::field("parent_handle"),
                    "parent needs parent_handle",
                ));
            }
            (None, Some(_)) => {
                return Err(ApiError::naming(
                    ApiError::INVALID_PARAMS,
                    Named::field("parent_handle"),
                    "parent_handle needs parent",
                ));
            }
        };
        let root = match parse_node(parent).map_err(|_| {
            ApiError::naming(
                ApiError::INVALID_PARAMS,
                Named::field("parent"),
                "parent must be a root or session id",
            )
        })? {
            Node::Root(root) => root,
            Node::Session(_) => {
                return Err(ApiError::naming(
                    ApiError::INVALID_PARAMS,
                    Named::field("parent"),
                    "a session parent is not supported yet",
                ));
            }
        };
        let invalid_handle = || {
            ApiError::naming(
                ApiError::INVALID_HANDLE,
                Named::field("parent_handle"),
                "parent_handle does not authorize the parent",
            )
        };
        // C1 §3.2 order: the root exists before its handle is examined.
        let row = self
            .store
            .root(&root)
            .await
            .map_err(|error| ApiError::read(&error))?
            .ok_or(ApiError::ROOT_NOT_FOUND)?;
        let hash = hash_handle(handle).map_err(|_| invalid_handle())?;
        let authorized = self
            .store
            .authenticate_node(&Node::Root(root), &hash)
            .await
            .map_err(|error| ApiError::read(&error))?
            .ok_or(ApiError::ROOT_NOT_FOUND)?;
        if !authorized {
            return Err(invalid_handle());
        }
        Ok(Some(Parent { root: row, hash }))
    }

    /// The root of `session`'s tree, for its deadline timer (ownership
    /// §6.3); `None` outside every tree.
    pub(super) async fn tree_root(&self, session: &SessionId) -> Result<Option<RootId>, ApiError> {
        match self.store.session_tree(session).await {
            Ok(Some(via_store::SessionTree::Member(edge))) => Ok(Some(edge.root)),
            Ok(Some(via_store::SessionTree::Outside)) => Ok(None),
            Ok(None) => Err(ApiError::SESSION_NOT_FOUND),
            Err(_) => Err(ApiError::STORE),
        }
    }

    /// The tree guard of a resume of `session` (ownership §7.1, §8.1): the
    /// latest turn of each ancestor session; `None` outside every tree.
    /// A depth-1 child's only ancestor is its root, so its guard names no
    /// session.
    pub(super) async fn tree_guard(
        &self,
        session: &SessionId,
    ) -> Result<Option<TreeGuard>, ApiError> {
        let tree = self
            .store
            .session_tree(session)
            .await
            .map_err(|_| ApiError::STORE)?
            .ok_or(ApiError::SESSION_NOT_FOUND)?;
        let via_store::SessionTree::Member(mut edge) = tree else {
            return Ok(None);
        };
        let mut ancestors = Vec::new();
        while let Node::Session(parent) = edge.parent {
            let snapshot = self
                .store
                .session_snapshot(&parent)
                .await
                .map_err(|_| ApiError::STORE)?
                .ok_or(ApiError::STORE)?;
            let latest = TurnNumber::try_from(snapshot.turns).map_err(|_| ApiError::STORE)?;
            ancestors.push((parent.clone(), latest));
            match self.store.session_tree(&parent).await {
                Ok(Some(via_store::SessionTree::Member(next))) => edge = next,
                _ => return Err(ApiError::STORE),
            }
        }
        Ok(Some(TreeGuard { ancestors }))
    }

    /// The ownership §3.5 `mailbox`: one Public read of the page after
    /// `after` (the owner's `acked_through` by default). With `wait_ms`, a
    /// page with no notice is read again after the next commit or the 5 s
    /// recheck until one has notices or the bound passes, then the empty
    /// page is the reply, as `events` (C1 §3.11). `wait_ms` bounds the
    /// reads too: a re-read pending at the bound is cut and the last empty
    /// page is the reply; a first read pending at the bound gives the
    /// empty page at `after` with `more: true` and an unknown cursor
    /// ([`cut_reply`]). Final shutdown ends a long-poll that found nothing
    /// `daemon_stopping`. Reading changes nothing.
    pub async fn mailbox(&self, params: MailboxParams) -> Result<Value, ApiError> {
        let wait = params.wait()?;
        let mut query = params.query()?;
        let Some(wait) = wait else {
            return Ok(mail_reply(&query.owner, &self.mail_read(&query).await?));
        };
        let deadline = tokio::time::Instant::now()
            .checked_add(wait)
            .ok_or(ApiError::INVALID_PARAMS)?;
        let mut wakes = self.wakes();
        let mut last = None;
        let mut registered = false;
        loop {
            let finalized = *self.finalized.borrow();
            // Dropping a read at the bound only drops its reply receiver;
            // Store keeps ownership of a read it admitted.
            let Ok(read) = tokio::time::timeout_at(deadline, self.mail_read(&query)).await else {
                break;
            };
            let page = read?;
            if !page.notices.is_empty() || tokio::time::Instant::now() >= deadline {
                return Ok(mail_reply(&query.owner, &page));
            }
            // Later reads keep the first read's window.
            query.after = Some(page.next_after);
            last = Some(page);
            if finalized {
                return Err(ApiError::DAEMON_STOPPING);
            }
            if !registered {
                registered = true;
                // The first read found nothing; the long-poll is registered.
                #[cfg(feature = "test-failpoints")]
                let _ = via_store::failpoint::hit_async("core.mailbox.registered").await;
            }
            wakes.next(Some(deadline)).await;
            if tokio::time::Instant::now() >= deadline {
                break;
            }
        }
        Ok(match last {
            Some(page) => mail_reply(&query.owner, &page),
            None => cut_reply(&query),
        })
    }

    /// One mailbox page on the Public lane; an absent owner is
    /// `root_not_found` or `session_not_found`.
    async fn mail_read(&self, query: &via_store::MailQuery) -> Result<MailPage, ApiError> {
        self.store
            .public()
            .mail_page(query.clone())
            .await
            .map_err(|error| ApiError::read(&error))?
            .ok_or_else(|| not_found(&query.owner))
    }

    /// The ownership §3.6 `mailbox/ack`: the owner and the handle (the
    /// owner's or an ancestor's, ownership §2); after the latch
    /// `store_error`; then `acked_through := max(acked_through, through)`,
    /// `through` above the head being `invalid_params`. Allowed on a
    /// closing or closed owner and while the daemon stops. A failed write
    /// is the request's, as a receipt's: one not committed is scoped, an
    /// uncertain one latches.
    pub async fn mailbox_ack(&self, params: MailAckParams) -> Result<Value, ApiError> {
        let owner = parse_node(&params.parent)?;
        let hash = hash_handle(params.handle.as_deref().ok_or(ApiError::INVALID_HANDLE)?)?;
        let authorized = self
            .store
            .authenticate_node(&owner, &hash)
            .await
            .map_err(|error| ApiError::read(&error))?
            .ok_or_else(|| not_found(&owner))?;
        if !authorized {
            return Err(ApiError::INVALID_HANDLE);
        }
        let admission = self.admission.lock().await;
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        let cursor = match self.store.commit_mail_ack(&owner, params.through).await {
            Ok(cursor) => cursor,
            Err(StoreError::Refused(_)) => {
                return Err(ApiError::naming(
                    ApiError::INVALID_PARAMS,
                    Named::field("through"),
                    "through is above the mailbox head",
                ));
            }
            Err(StoreError::WalFull) => return Err(ApiError::WAL_FULL),
            Err(error) => return Err(self.receipt_failed(&error, &admission)),
        };
        Ok(json!({
            "parent": owner.as_str(),
            "acked_through": cursor.acked_through,
            "head": cursor.head,
            "pending": cursor.head - cursor.acked_through,
        }))
    }

    /// A root's ownership §3.11 `status`: its row, open children, the
    /// tree's open sessions and live turns, its open operation and its
    /// mailbox, from one Public read.
    pub(super) async fn root_status(&self, root: &RootId) -> Result<Value, ApiError> {
        let status = self
            .store
            .public()
            .root_status(root)
            .await
            .map_err(|error| ApiError::read(&error))?
            .ok_or(ApiError::ROOT_NOT_FOUND)?;
        let row = &status.row;
        let operation = status.operation.as_ref().map(|op| {
            json!({
                "id": op.id.0,
                "kind": match op.kind {
                    via_store::TreeOpKind::Cancel => "cancel",
                    via_store::TreeOpKind::Close(_) => "close",
                },
                "node": op.node.as_str(),
                "state": "open",
                "error": null,
            })
        });
        Ok(json!({
            "root_id": row.root_id.as_str(),
            "state": match row.state {
                via_store::RootState::Open => "open",
                via_store::RootState::Closing => "closing",
                via_store::RootState::Closed => "closed",
            },
            "label": row.label,
            "limits": {"max_children": row.limits.max_children, "max_depth": row.limits.max_depth},
            "ceiling": row.ceiling,
            "deadline_at": row.deadline_ms.map(at_of),
            "created_at": at_of(row.created_ms),
            "children": {"open": status.children.open, "active": status.children.active},
            "tree": {
                "open_sessions": status.open_sessions,
                "queued_turns": status.queued_turns,
                "running_turns": status.running_turns,
            },
            "operation": operation,
            "mailbox": {"head": row.mail.head, "acked_through": row.mail.acked_through},
        }))
    }
}

/// The `not_found` of an absent node.
fn not_found(node: &Node) -> ApiError {
    match node {
        Node::Root(_) => ApiError::ROOT_NOT_FOUND,
        Node::Session(_) => ApiError::SESSION_NOT_FOUND,
    }
}

/// The reply of a long-poll whose first Store read `wait_ms` cut, as
/// `events`' (C1 §3.11): the empty page at `after` with `more: true`. The
/// cursor was not read, so `head` and `acked_through` are `null`, as is
/// `next_after` when `after` was omitted; the caller reads again.
fn cut_reply(query: &via_store::MailQuery) -> Value {
    json!({
        "parent": query.owner.as_str(),
        "notices": [],
        "next_after": query.after,
        "head": null,
        "acked_through": null,
        "more": true,
    })
}

/// The ownership §3.5 page: each stored notice with its `seq`, the cursor
/// read with it, and `more` while notices follow the page. A notice is at
/// most 4 KiB and the page at most 1 MiB, cut by the Store.
fn mail_reply(owner: &Node, page: &MailPage) -> Value {
    let notices: Vec<Value> = page
        .notices
        .iter()
        .map(|stored| {
            let mut notice: Value =
                serde_json::from_str(stored.notice.get()).unwrap_or(Value::Null);
            if let Some(members) = notice.as_object_mut() {
                members.insert("seq".to_owned(), stored.seq.into());
            }
            notice
        })
        .collect();
    json!({
        "parent": owner.as_str(),
        "notices": notices,
        "next_after": page.next_after,
        "head": page.cursor.head,
        "acked_through": page.cursor.acked_through,
        "more": page.next_after < page.cursor.head,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use via_store::TreeRefusal;

    use super::refused;

    /// Ownership §3.12, §6.2: the receipt transaction's refusals map to
    /// their C1 errors. The 256-session tree cap cannot be reached through
    /// C1 in O2 (at most 32 children at depth 1); its Store refusal is O1's.
    #[test]
    fn tree_refusals_map_to_their_errors() {
        let tree = refused(TreeRefusal::TreeSessions, None);
        assert_eq!((tree.code, tree.kind), (-32024, "tree_limit"));
        assert_eq!(
            tree.data(),
            json!({"kind":"tree_limit","limit":"tree_sessions","max":256})
        );
        let changed = refused(TreeRefusal::AncestorChanged, None);
        assert_eq!(changed.data()["reason"], "parent_changed");
        let operation = refused(TreeRefusal::TreeOperation, None);
        assert_eq!(operation.data()["reason"], "tree_operation");
        let closed = refused(TreeRefusal::ParentClosed, None);
        assert_eq!(
            (closed.kind, &closed.data()["field"]),
            ("session_closed", &json!("parent"))
        );
    }
}
