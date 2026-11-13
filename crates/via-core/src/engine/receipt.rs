//! Receipts: `spawn`, `resume`, the queued-turn commit and `steer`.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::SystemTime,
};

use serde_json::Value;
use via_store::{
    BLOB_CHUNK, BlobRef, INLINE_MAX, OperationRecord, Prompt, PromptFileError, ResumeRecord,
    SessionSnapshot, SpawnKey, SpawnRecord, StoreError,
};

use via_adapters::{
    DescribeRequest, RoutePlan, SteerError, SteerInput, Support, VendorTurnId, Verb,
};

use super::bounds;
use super::drive::steer_delivery;
use super::journal::{self, Head};
use super::lane::SteerKey;
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::queue::{DAEMON_QUEUE_LIMIT, SESSION_QUEUE_LIMIT, Slot, Steering};
use super::tree::{self, Parent};
use super::{Admission, Engine, Receipted, lock};
use crate::api::retry_identity_with;
use crate::api::{
    Event, EventBody, Named, PATH_MAX, PlanFields, PromptSource, Receipt, TurnReceipt, Warning,
    retry_key, rfc3339,
};
use crate::intake::{self, Effective, Frozen, SessionMembers};
use crate::{
    ApiError, ResumeParams, SessionId, SpawnParams, SteerParams, TurnNumber, hash_handle,
    retry_identity,
};

impl Engine {
    /// A receipt commit that reported failure (C1 §8.1, design §7.2 row 1):
    /// `store_error` with `commit_outcome`. Not committed, it is scoped to
    /// the request; one that may have committed, or hit corruption, latches
    /// and is `unknown` with `retry: same_key_only`, which restart recovery
    /// settles.
    pub(super) fn receipt_failed(&self, error: &StoreError, admission: &Admission<'_>) -> ApiError {
        let outcome = WriteOutcome::of(error);
        self.store_failure(FailureSite::Receipt, outcome, FailureScope::Request)
            .finish_held(admission);
        outcome.api_error()
    }

    /// A receipt commit's reply, lost by the test fault backend when armed.
    #[cfg_attr(
        not(test),
        expect(clippy::unused_self, reason = "the fault backend exists only in tests")
    )]
    fn receipt_reply<T>(&self, reply: Result<T, StoreError>) -> Result<T, StoreError> {
        #[cfg(test)]
        if reply.is_ok() && self.faults.receipt_reply_lost.swap(false, Ordering::AcqRel) {
            return Err(StoreError::Uncertain("injected reply loss".to_owned()));
        }
        reply
    }

    /// Design §6.5, §10.4: a turn's prompt, staged with no lock held. An
    /// inline prompt over `INLINE_MAX` is written to a finished blob in
    /// 64 KiB chunks; a prompt file is copied into one in a single pass,
    /// which also gives its content token `sha256:<64 hex>:<len>` for the
    /// retry identity. A blob write that fails is `not_committed` for the
    /// request, and its handle unlinks the unfinished file.
    async fn stage_prompt(&self, source: PromptSource) -> Result<Staged, ApiError> {
        let not_committed = |_| WriteOutcome::NotCommitted.api_error();
        let text = match source {
            PromptSource::Inline(text) => text,
            PromptSource::File(path) => {
                if path.len() > PATH_MAX {
                    return Err(ApiError::prompt_file("unreadable"));
                }
                if !Path::new(&path).is_absolute() {
                    return Err(ApiError::prompt_file("not_absolute"));
                }
                let deadline = tokio::time::Instant::now() + PROMPT_FILE_PASS;
                let blob = self
                    .store
                    .copy_prompt_file(PathBuf::from(path), deadline)
                    .await
                    .map_err(|error| match error {
                        PromptFileError::Refused(reason) => ApiError::prompt_file(reason),
                        PromptFileError::Store(_) => WriteOutcome::NotCommitted.api_error(),
                    })?;
                let content = content_token(&blob);
                // x.3.2 X5: a route bounds the prompt's JSON encoding
                // (C2 `ParamSizes.prompt_json`); the copy is read back once.
                let encoded = match self.encoded_blob(&blob).await {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        self.store.discard_blob(blob).await;
                        return Err(not_committed(error));
                    }
                };
                return Ok(Staged {
                    prompt: Prompt::Blob(blob.clone()),
                    pending: Some(blob),
                    content: Some(content),
                    encoded,
                });
            }
        };
        let encoded = json_encoded(text.as_bytes()).saturating_add(2);
        if text.len() <= INLINE_MAX {
            return Ok(Staged {
                prompt: Prompt::Inline(text),
                pending: None,
                content: None,
                encoded,
            });
        }
        let mut writer = self.store.blob_writer().await.map_err(not_committed)?;
        for chunk in text.as_bytes().chunks(BLOB_CHUNK) {
            if let Err(error) = writer.write(chunk).await {
                writer.discard().await;
                return Err(not_committed(error));
            }
        }
        drop(text);
        let blob = writer.finish().await.map_err(not_committed)?;
        Ok(Staged {
            prompt: Prompt::Blob(blob.clone()),
            pending: Some(blob),
            content: None,
            encoded,
        })
    }

    /// The JSON string encoding's length, quotes included, of a staged
    /// prompt blob, read back in chunks.
    async fn encoded_blob(&self, blob: &BlobRef) -> Result<usize, StoreError> {
        let mut reader = self.store.blob_reader(blob).await?;
        let mut encoded = 2_usize;
        while let Some(chunk) = reader.next_chunk().await? {
            encoded = encoded.saturating_add(json_encoded(&chunk));
        }
        Ok(encoded)
    }

    /// Sol r1 #4 (C1 §4 `instructions`): the text of an `instructions
    /// {path}`, read once when the request is received with the prompt
    /// file's copy pass: an absolute path to a regular UTF-8 file of at
    /// most 1 MiB that does not change during the copy, else
    /// `invalid_params` naming `instructions` with the copy's `reason`.
    /// The copy is then loaded and discarded; its content token is the
    /// retry identity's. The path itself is never kept.
    async fn read_instructions(&self, path: String) -> Result<(String, String), ApiError> {
        if path.len() > PATH_MAX {
            return Err(intake::instructions_refused(
                "instructions path is too long",
                Some("unreadable"),
            ));
        }
        if !Path::new(&path).is_absolute() {
            return Err(intake::instructions_refused(
                "instructions path must be absolute",
                Some("not_absolute"),
            ));
        }
        let deadline = tokio::time::Instant::now() + PROMPT_FILE_PASS;
        let blob = self
            .store
            .copy_text_file(PathBuf::from(path), deadline, INSTRUCTIONS_MAX)
            .await
            .map_err(|error| match error {
                PromptFileError::Refused(reason) => {
                    intake::instructions_refused("instructions file refused", Some(reason))
                }
                PromptFileError::Store(_) => WriteOutcome::NotCommitted.api_error(),
            })?;
        let text = self.store.load_prompt(&blob).await;
        let content = content_token(&blob);
        self.store.discard_blob(blob).await;
        let text = text.map_err(|_| WriteOutcome::NotCommitted.api_error())?;
        Ok((text, content))
    }

    /// Design §6.5: a staged blob that no commit adopted (a replay, a
    /// conflict, a refusal, a commit known not to have happened) is
    /// discarded after `admission` is released.
    async fn discard_unadopted(&self, pending: Option<BlobRef>) {
        if let Some(blob) = pending {
            self.store.discard_blob(blob).await;
        }
    }

    /// C1 §4 `output_schema` (Q2): a given schema must compile as a
    /// self-contained draft 2020-12 schema within VIA's compile limits.
    /// Compiling is bounded, and runs as a Store blocking step, off the
    /// executor and owned until it ends (fix round 1 #1).
    async fn check_schema(&self, schema: Option<&serde_json::Value>) -> Result<(), ApiError> {
        let Some(schema) = schema.cloned() else {
            return Ok(());
        };
        let compiles = self
            .store
            .blocking_step(move || Ok(crate::schema::compiles(&schema)))
            .await
            .map_err(|_| WriteOutcome::NotCommitted.api_error())?;
        if compiles {
            Ok(())
        } else {
            Err(intake::schema_refused())
        }
    }

    /// Design §11.1: the session's `cwd`, checked by an owned blocking step
    /// with no lock held: at most 4 KiB encoded (C1 §5), absolute and an
    /// existing directory. An omitted `cwd` is the daemon's working directory at
    /// startup (§5.1 #22).
    async fn session_cwd(&self, cwd: Option<String>) -> Result<String, ApiError> {
        let invalid =
            |message| ApiError::naming(ApiError::INVALID_PARAMS, Named::field("cwd"), message);
        let Some(cwd) = cwd else {
            // Sol r1 #15: the startup directory is held to the same cap.
            let cwd = self
                .cwd
                .to_str()
                .ok_or_else(|| invalid("the daemon's working directory is not UTF-8; give cwd"))?;
            return if intake::cwd_fits(cwd) {
                Ok(cwd.to_owned())
            } else {
                Err(invalid(
                    "the daemon's working directory is over 4 KiB encoded; give cwd",
                ))
            };
        };
        if !intake::cwd_fits(&cwd) {
            return Err(invalid(
                "cwd must be an absolute path of at most 4 KiB encoded",
            ));
        }
        let path = PathBuf::from(&cwd);
        // An owned, bounded blocking step: a stalled filesystem holds a
        // Store blob-step slot, never an unowned thread.
        let directory = self
            .store
            .blocking_step(move || {
                Ok(std::fs::metadata(path).is_ok_and(|metadata| metadata.is_dir()))
            })
            .await
            .map_err(|_| WriteOutcome::NotCommitted.api_error())?;
        if directory {
            Ok(cwd)
        } else {
            Err(invalid("cwd is not an existing directory"))
        }
    }

    /// Commits a receipt before authorizing any process launch.
    ///
    /// Design §10.3: the prompt is staged, the `cwd` checked and the retry
    /// identity streamed with no lock held; under `admission` a keyed retry
    /// is looked up before any admission check, the `cwd` check's result
    /// included (runtime §6): the same key,
    /// handle and byte-identical `raw_params` (a prompt file by its
    /// content) replay the stored receipt, anything else under the key is
    /// `idempotency_conflict`.
    pub async fn spawn(
        &self,
        mut params: SpawnParams,
        raw_params: &str,
    ) -> Result<Receipted, ApiError> {
        let source = params.take_prompt()?;
        let mut members = params.session_members()?;
        // Fix round 1 #1: the schema compiles off the executor, no lock held.
        self.check_schema(params.per_turn().overrides()?.schema())
            .await?;
        let hash = hash_handle(&params.handle)?;
        let key = retry_key(params.idempotency_key.as_deref())?.map(str::to_owned);
        // Ownership §2: the parent exists and its handle authenticates
        // before the key is looked up and before any file I/O or blob.
        let parent = self.spawn_parent(&params).await?;
        // Sol r1 #4: an `instructions {path}` is read when the request is received.
        let instructions = match members.instructions_path.take() {
            Some(path) => {
                let (text, content) = self.read_instructions(path).await?;
                members.instructions = Some(text);
                Some(content)
            }
            None => None,
        };
        // Checked with no lock held, applied only to new work: a keyed
        // replay comes before any current-state check (runtime §6).
        let cwd = self.session_cwd(params.cwd.take()).await;
        let Staged {
            prompt,
            mut pending,
            content,
            encoded,
        } = self.stage_prompt(source).await?;
        // Task 4 design §5.3: read before `admission`, applied only to new work.
        let free = self.free_space().await;
        let receipted = match key
            .map(|key| {
                // Ownership §2: each handle replaced by its hash.
                retry_identity_with(
                    raw_params,
                    (&hash, parent.as_ref().map(|parent| &parent.hash)),
                    content.as_deref(),
                    instructions.as_deref(),
                )
                .map(|identity| SpawnKey { key, identity })
            })
            .transpose()
        {
            Ok(key) => {
                self.spawn_admitted(
                    (params, members, parent),
                    (prompt, encoded, cwd),
                    (hash, key, free),
                    &mut pending,
                )
                .await
            }
            Err(error) => Err(error),
        };
        self.discard_unadopted(pending).await;
        receipted
    }

    /// A keyed spawn's stored receipt, under `admission` before any
    /// admission check (runtime §6); another identity under the key is
    /// `idempotency_conflict`. `None` when there is no key or none stored.
    async fn spawn_replay(&self, key: Option<&SpawnKey>) -> Result<Option<Receipted>, ApiError> {
        let Some(key) = key else {
            return Ok(None);
        };
        let Some(stored) = self
            .store
            .spawn_key(&key.key)
            .await
            .map_err(|_| ApiError::STORE)?
        else {
            return Ok(None);
        };
        if stored.identity == key.identity {
            Ok(Some(Receipted {
                receipt: stored.receipt,
                enqueued: None,
            }))
        } else {
            Err(ApiError::IDEMPOTENCY_CONFLICT)
        }
    }

    /// `spawn` under `admission`: `pending` is taken by a commit that may
    /// have happened, and left for discard otherwise.
    async fn spawn_admitted(
        &self,
        (params, members, parent): (SpawnParams, SessionMembers, Option<Parent>),
        (prompt, encoded, cwd): (Prompt, usize, Result<String, ApiError>),
        (hash, key, free): ([u8; 32], Option<SpawnKey>, Option<FreeSpace>),
        pending: &mut Option<BlobRef>,
    ) -> Result<Receipted, ApiError> {
        let admission = self.admission.lock().await;
        // Runtime §7: no new mutation, not even a keyed replay, after a failed write.
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        if let Some(replayed) = self.spawn_replay(key.as_ref()).await? {
            return Ok(replayed);
        }
        // No key was found: the `cwd` check and the floor apply to this new
        // work (§5.3).
        let cwd = cwd?;
        self.floor_admits(free.as_ref())?;
        if lock(&self.signal.stop).is_some() {
            return Err(ApiError::DAEMON_STOPPING);
        }
        // Bounds the turns retained for their `store_error` reads.
        journal::admission(&self.store, &self.unresolved).await?;
        // C2 §2 `plan` (design §5.2): the harness, route and model, and the
        // route's refusal of any member; with its harness named, a model
        // the catalog lacks passes through for the vendor to judge.
        let planned = intake::plan_spawn(&self.adapter, &params, &members, (&cwd, encoded))?;
        if is_empty(&prompt) {
            return Err(ApiError::INVALID_PARAMS);
        }
        if self.queued.load(Ordering::Acquire) >= DAEMON_QUEUE_LIMIT {
            return Err(ApiError::QUEUED_AT_CAPACITY);
        }
        let turn = TurnNumber::try_from(1).map_err(|_| ApiError::STORE)?;
        let session = crate::api::new_session_id()?;
        let version = version_of(&planned.plan);
        let mut warnings = plan_warnings(&version, &planned.plan);
        // Owner, 2026-10-06 (C1 §5): the session's raw vendor arguments.
        if !members.vendor_args.is_empty() {
            warnings.push(Warning::VENDOR_PASSTHROUGH);
        }
        let receipt = Receipt {
            session_id: session.clone(),
            turn: format!("{}/{}", session.as_str(), turn.get()),
            state: "queued",
            warnings,
            plan: version,
            capabilities: planned.plan.capabilities.clone(),
            effective: planned.effective.c1(),
        };
        let mut receipt = serde_json::to_value(&receipt).map_err(|_| ApiError::STORE)?;
        // Ownership §3.3: a child's receipt names its parent, root and
        // depth, and its effective tree deadline.
        if let Some(parent) = &parent {
            tree::child_receipt(&mut receipt, parent);
        }
        let at = rfc3339(SystemTime::now());
        let initial_event = Event {
            seq: 1,
            session_id: &session,
            turn: Some(turn.get()),
            late: false,
            at: &at,
            body: EventBody::TurnQueued { queue_position: 0 },
        }
        .to_value()?;
        // Ownership §4: the child's bound facts, checked against every
        // governing bound with the receipt.
        let child = bounds::Child {
            bound: planned.effective.bound().cloned(),
            cwd: PathBuf::from(&cwd),
            passthrough: !members.vendor_args.is_empty(),
        };
        #[cfg(test)]
        self.hold(&self.faults.hold_receipt).await;
        let adopting = pending.take();
        let record = SpawnRecord {
            session_id: session.clone(),
            handle_hash: hash,
            receipt: receipt.clone(),
            // Design §11.1 (A14), adapter design §5.1 #25: the
            // frozen session parameters, from the plan.
            params: intake::frozen_params(&planned, (&params, &members, &cwd))?,
            label: params.label,
            effective: planned.effective.stored()?,
            prompt,
            initial_event,
        };
        let stored = match &parent {
            None => self.store.commit_keyed_spawn(record, key).await,
            Some(parent) => match self.commit_child(record, key, (parent, &child)).await {
                Ok(stored) => stored,
                Err(refused) => {
                    *pending = adopting;
                    return Err(refused);
                }
            },
        };
        if let Err(error) = self.receipt_reply(stored) {
            if WriteOutcome::of(&error) == WriteOutcome::NotCommitted {
                *pending = adopting;
            }
            // Task 4 design §5.4: refused before `BEGIN`; not a Store failure.
            if matches!(error, StoreError::WalFull) {
                return Err(ApiError::WAL_FULL);
            }
            return Err(self.receipt_failed(&error, &admission));
        }
        #[cfg(test)]
        self.hold(&self.faults.hold_published).await;
        self.spawn_published(&session, turn, parent.as_ref());
        Ok(Receipted {
            receipt,
            enqueued: Some((session, turn)),
        })
    }

    /// A committed spawn, under admission: its session's lane slot, its
    /// receipted first turn, and the tree's deadline timer (ownership §6.3:
    /// the tree now has a queued turn).
    fn spawn_published(&self, session: &SessionId, turn: TurnNumber, parent: Option<&Parent>) {
        self.session_opened();
        let slot = Slot::new(Head::new(Some(2)), std::sync::Weak::clone(&self.me));
        lock(&self.sessions).insert(session.clone(), Arc::clone(&slot));
        self.receipted(session, turn, &slot);
        if let Some(parent) = parent {
            self.arm_tree(&parent.root.root_id, parent.root.deadline_ms);
        }
    }

    /// C1 §3.3: authenticates, replays a keyed retry, then commits the next
    /// turn `queued` with its `turn.queued` event before the receipt. The
    /// prompt is staged and the identity streamed with no lock held, after
    /// the session and its handle ([`Self::authenticate_existing`]): a wrong
    /// or missing handle does no prompt-file I/O and writes no blob.
    pub async fn resume(
        &self,
        mut params: ResumeParams,
        raw_params: &str,
    ) -> Result<Receipted, ApiError> {
        let (hash, _) = self
            .authenticate_existing(&params.session, params.handle.as_deref())
            .await?;
        let source = params.take_prompt()?;
        let key = retry_key(params.op_key.as_deref())?.map(str::to_owned);
        let Staged {
            prompt,
            mut pending,
            content,
            encoded,
        } = self.stage_prompt(source).await?;
        // Task 4 design §5.3: read before `admission`, applied only to new work.
        let free = self.free_space().await;
        let receipted = match key
            .map(|key| {
                retry_identity(raw_params, &hash, content.as_deref())
                    .map(|identity| (key, identity))
            })
            .transpose()
        {
            Ok(operation) => {
                self.resume_admitted(params, (prompt, encoded), (operation, free), &mut pending)
                    .await
            }
            Err(error) => Err(error),
        };
        self.discard_unadopted(pending).await;
        receipted
    }

    /// `resume` under `admission`; `pending` as for `spawn_admitted`.
    async fn resume_admitted(
        &self,
        params: ResumeParams,
        (prompt, encoded): (Prompt, usize),
        (operation, free): (Option<(String, via_store::Identity)>, Option<FreeSpace>),
        pending: &mut Option<BlobRef>,
    ) -> Result<Receipted, ApiError> {
        params.refuse_session_scope()?;
        let overrides = params.per_turn().overrides()?;
        // Fix round 1 #1: the schema compiles off the executor, no lock held.
        self.check_schema(overrides.schema()).await?;
        let admission = self.admission.lock().await;
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        if is_empty(&prompt) {
            return Err(ApiError::INVALID_PARAMS);
        }
        let session = params.session;
        let snapshot = self
            .store
            .session_snapshot(&session)
            .await
            .map_err(|_| ApiError::STORE)?
            .ok_or(ApiError::SESSION_NOT_FOUND)?;
        // Sol r1 #5 (C1 §4.1): the session's frozen route cannot resume;
        // refused before any receipt or driver call.
        let frozen = Frozen::of(&snapshot.route);
        if frozen.lacks(Verb::Resume) {
            return Err(intake::unsupported_on(Verb::Resume, &frozen));
        }
        if let Some((key, identity)) = &operation
            && let Some(stored) = self
                .store
                .operation(&session, key)
                .await
                .map_err(|_| ApiError::STORE)?
        {
            return if stored.identity == *identity {
                Ok(Receipted {
                    enqueued: None,
                    receipt: stored.result,
                })
            } else {
                Err(ApiError::IDEMPOTENCY_CONFLICT)
            };
        }
        // No key was found: the floor applies to this new work (§5.3).
        self.floor_admits(free.as_ref())?;
        // Design §4: a closing session refuses `resume`, from Store's gate
        // or, after an uncertain `Closing`, from memory.
        if snapshot.closed || snapshot.closing || lock(&self.closing).contains(&session) {
            return Err(ApiError::SESSION_CLOSED);
        }
        if lock(&self.signal.stop).is_some() {
            return Err(ApiError::DAEMON_STOPPING);
        }
        journal::admission(&self.store, &self.unresolved).await?;
        if snapshot.queued >= SESSION_QUEUE_LIMIT {
            return Err(ApiError::QUEUE_FULL);
        }
        if self.queued.load(Ordering::Acquire) >= DAEMON_QUEUE_LIMIT {
            return Err(ApiError::QUEUED_AT_CAPACITY);
        }
        // C1 P5: omitted values inherit from the latest accepted turn,
        // resolved under `admission`, which every receipt commit holds;
        // Store's next-turn check in the same transaction confirms it.
        let latest: Effective = snapshot
            .latest_effective
            .clone()
            .and_then(|latest| serde_json::from_value(latest).ok())
            .ok_or(ApiError::STORE)?;
        let effective = latest.inherit(overrides);
        // C2 §2 `check_turn` (decision F12): the turn's values against the
        // session's frozen route, AD12's adapter version included. The
        // requested bound, given or inherited, takes the effective one the
        // route reports now (Sol r2 #4, r3 #2); an inherited one stays
        // marked so.
        // The session's frozen `cwd`, else the daemon's, as its driver opens.
        let cwd = frozen
            .cwd
            .as_deref()
            .map_or_else(|| self.cwd.to_string_lossy(), std::borrow::Cow::Borrowed);
        let params = effective.turn_params(
            (frozen.instructions.as_deref(), &frozen.vendor_args),
            (&cwd, encoded),
            frozen.inherit,
        );
        let checked = self
            .adapter
            .check_turn(&frozen.session_ref(), &params)
            .map_err(|refusal| intake::refused(&refusal))?;
        let effective = match params.bound {
            Some(requested) => effective.with_bound(intake::EffectiveBound::of(
                Some(&requested),
                checked.effective_bound,
                intake::route_name(&frozen.route).ok_or(ApiError::STORE)?,
            )?),
            None => effective,
        };
        // Ownership §3.4, §4: a tree session's every resume, its bound
        // given or inherited, is checked against every governing bound.
        let tree = if snapshot.route.in_tree {
            let child = bounds::Child {
                bound: effective.bound().cloned(),
                cwd: PathBuf::from(cwd.as_ref()),
                passthrough: !frozen.vendor_args.is_empty(),
            };
            self.tree_turn(&session, child).await?
        } else {
            None
        };
        let warnings = self.resume_warnings(&frozen);
        self.queue_turn(
            (session, tree),
            &snapshot,
            (prompt, effective, warnings),
            operation,
            (&admission, pending),
        )
        .await
    }

    /// Commits the session's next turn `queued` with its frozen effective
    /// values, its `turn.queued` event at the shared head and any `op_key`
    /// result, then returns the turn receipt. A tree session's receipt
    /// carries its tree checks (`tree`, ownership §3.4, §8.1).
    async fn queue_turn(
        &self,
        (session, tree): (SessionId, Option<tree::TreeTurn>),
        snapshot: &SessionSnapshot,
        (prompt, effective, warnings): (Prompt, Effective, Vec<Warning>),
        operation: Option<(String, via_store::Identity)>,
        (admission, pending): (&Admission<'_>, &mut Option<BlobRef>),
    ) -> Result<Receipted, ApiError> {
        // Ownership §6.3: a tree with a deadline arms its timer with the turn.
        let deadline = snapshot.route.tree_deadline_ms;
        let root = tree
            .as_ref()
            .filter(|_| deadline.is_some())
            .map(|tree| tree.root().clone());
        let turn = TurnNumber::try_from(snapshot.turns + 1).map_err(|_| ApiError::STORE)?;
        let slot = self.slot_for(&session);
        let receipt = TurnReceipt {
            turn: format!("{}/{}", session.as_str(), turn.get()),
            state: "queued",
            queue_position: snapshot.queued,
            effective: effective.c1(),
            warnings,
        };
        let receipt = serde_json::to_value(&receipt).map_err(|_| ApiError::STORE)?;
        // Nothing was written; Store's read reply already reported SQLite
        // corruption (design §7.1, T3-S5 round 2, decision 11).
        let Ok(head) = slot.head.lock(&self.store, &session).await else {
            return Err(ApiError::STORE);
        };
        let at = rfc3339(SystemTime::now());
        let event = Event {
            seq: head.next(),
            session_id: &session,
            turn: Some(turn.get()),
            late: false,
            at: &at,
            body: EventBody::TurnQueued {
                queue_position: snapshot.queued,
            },
        }
        .to_value()?;
        let adopting = pending.take();
        let record = ResumeRecord {
            session_id: session.clone(),
            turn,
            prompt,
            effective: effective.stored()?,
            event,
            operation: operation.map(|(op_key, identity)| OperationRecord {
                op_key,
                identity,
                result: receipt.clone(),
            }),
        };
        // Ownership §7.1, §8.1: a tree session's receipt carries its guard;
        // its refusal wrote nothing.
        let committed = match &tree {
            None => self.store.commit_resume(record).await,
            Some(tree) => match self.commit_tree_turn(record, (tree, deadline)).await {
                Ok(committed) => committed,
                Err(refused) => {
                    *pending = adopting;
                    drop(head);
                    drop(slot);
                    self.retire(&session);
                    return Err(refused);
                }
            },
        };
        match self.receipt_reply(committed) {
            Ok(()) => head.committed(1),
            // Store's same-transaction closing check: a refusal, not a
            // Store failure; nothing was written (design §4).
            Err(StoreError::Refused(_)) => {
                *pending = adopting;
                drop(head);
                drop(slot);
                self.retire(&session);
                return Err(ApiError::SESSION_CLOSED);
            }
            // Task 4 design §5.4: refused before `BEGIN` at `wal.max`;
            // nothing was written, and it is not a Store failure.
            Err(StoreError::WalFull) => {
                *pending = adopting;
                drop(head);
                drop(slot);
                self.retire(&session);
                return Err(ApiError::WAL_FULL);
            }
            Err(error) => {
                if WriteOutcome::of(&error) == WriteOutcome::NotCommitted {
                    *pending = adopting;
                }
                if WriteOutcome::of(&error).head_unknown() {
                    head.lost();
                } else {
                    drop(head);
                }
                // A slot this request created holds nothing: retire it.
                drop(slot);
                self.retire(&session);
                return Err(self.receipt_failed(&error, admission));
            }
        }
        self.receipted(&session, turn, &slot);
        if let Some(root) = &root {
            self.arm_tree(root, deadline);
        }
        Ok(Receipted {
            receipt,
            enqueued: Some((session, turn)),
        })
    }

    /// A turn receipt's warnings (C1 §3.3): the route's version status, as
    /// a fresh plan of the session's harness and model reports it, the
    /// session's frozen `config_switch_unverified`, and its
    /// `vendor_passthrough` (owner, 2026-10-06).
    fn resume_warnings(&self, frozen: &Frozen) -> Vec<Warning> {
        let request = DescribeRequest {
            harness: Some(frozen.harness.clone()),
            model: Some(frozen.model.clone()),
            ..DescribeRequest::default()
        };
        let mut warnings: Vec<Warning> = self
            .adapter
            .plan(&request)
            .ok()
            .and_then(|plan| version_of(&plan).warning())
            .into_iter()
            .collect();
        warnings.extend(frozen.config_warning());
        warnings.extend(frozen.passthrough_warning());
        warnings
    }

    /// C1 §3.4 `steer`: the session and its handle
    /// ([`Self::authenticate_existing`]), then the latch, then `op_key`
    /// ([`Self::keyed_steer`]), whose look-up comes before every other
    /// check (K2 r1 #3); then a route whose stored capabilities do not
    /// support steer is `unsupported_verb`. The running turn is the one
    /// steered: none is `no_active_turn`, another than `expect_turn` is
    /// `turn_mismatch`, and one still submitting is waited for until its
    /// acceptance, `no_active_turn` if it ends first.
    /// Core mints the input's token, unique within the session, and
    /// registers the request's completion ticket on the session's lane
    /// under it before the input goes to the driver (C2 §2
    /// `SteerInput.token`, critical r2 #2). The driver answers with the
    /// delivery once the vendor took the input and the `steer.delivered`
    /// observation carrying that token is on the session channel; a refusal
    /// or a delivery it could not record maps under C1 §3.4. The steer is
    /// answered only once the lane committed that observation, which
    /// resolves the ticket (C1 §3.4, critical r1 #5): a failed commit, or
    /// the lane's end first, is `store_error`, never success. The ticket
    /// retires with the request, whichever way it ends; a keyed steer's
    /// request is its attempt's own task. A keyed steer's retry identity is
    /// `raw_params`' bytes with the handle replaced by its hash.
    pub async fn steer(&self, params: SteerParams, raw_params: &str) -> Result<Value, ApiError> {
        let (hash, snapshot) = self
            .authenticate_existing(&params.session, params.handle.as_deref())
            .await?;
        if self.store_failed() {
            return Err(ApiError::STORE);
        }
        let frozen = Frozen::of(&snapshot.route);
        // Ownership §3.4: a keyed steer replays first; only a fresh one
        // meets the tree fence ([`Self::keyed_steer`]).
        if let Some(key) = retry_key(params.op_key.as_deref())?.map(str::to_owned) {
            let identity = retry_identity(raw_params, &hash, None)?;
            return self.keyed_steer(params, &frozen, (key, identity)).await;
        }
        // Ownership §3.4, §3.8: a session an open tree operation covers is
        // not steered; checked under `admission`, which acceptance commits
        // its intent under.
        {
            let admission = self.admission.lock().await;
            self.tree_op_fence(&params.session, false, &admission)
                .await?;
        }
        self.deliver_steer(params, &frozen, None).await
    }

    /// Checks the route's steer support, selects the steered turn, waits
    /// for its acceptance, then hands the input to the driver and answers
    /// once its `steer.delivered` committed ([`Self::steer`]). A keyed
    /// steer (`keyed`: its `op_key` and its ownership) is handed to the
    /// lane with its ticket, so that commit records its outcome whatever
    /// becomes of this request (K2 r3); a refusal by the driver hands it
    /// back.
    pub(super) async fn deliver_steer(
        &self,
        params: SteerParams,
        frozen: &Frozen,
        keyed: Option<(&str, &mut Option<super::steer::Owner>)>,
    ) -> Result<Value, ApiError> {
        if !matches!(
            frozen.steer(),
            Some(Support::Native | Support::Partial { .. })
        ) {
            return Err(intake::unsupported_on(Verb::Steer, frozen));
        }
        #[cfg(test)]
        self.faults.steer_selecting.notify_one();
        // Sol r2 #5: selected under the slot's `selection`, so a submission
        // committed before this steer is published to it; released here,
        // before the acceptance wait.
        let selected = match self.slot(&params.session) {
            Some(slot) => {
                let _selection = slot.selection.lock().await;
                slot.steering()
            }
            None => None,
        };
        let Some((turn, mut steering)) = selected else {
            return Err(ApiError::NO_ACTIVE_TURN);
        };
        if params
            .expect_turn
            .is_some_and(|expected| expected != turn.get())
        {
            return Err(ApiError::TURN_MISMATCH);
        }
        let vendor_turn = loop {
            let current = steering.borrow_and_update().clone();
            match current {
                Steering::Accepted(vendor_turn) => break vendor_turn,
                Steering::Ended => return Err(ApiError::NO_ACTIVE_TURN),
                Steering::Submitting => {}
            }
            #[cfg(test)]
            self.faults.steer_waiting.notify_one();
            // The turn ended without an acceptance.
            if steering.changed().await.is_err() {
                return Err(ApiError::NO_ACTIVE_TURN);
            }
        };
        let lane = self
            .kept_lane(&params.session)
            .ok_or(ApiError::NO_ACTIVE_TURN)?;
        // Critical r2 #2: the request's completion ticket, registered
        // before the driver can emit its report; dropped with the request,
        // whichever way it ends, an unkeyed one retires itself, and a keyed
        // one stays the lane's to resolve (K2 r3) until its turn settles (K2
        // r4).
        let address = format!("{}/{}", params.session.as_str(), turn.get());
        let (key, owner) = match keyed {
            Some((op_key, owner)) => (
                owner.take().map(|handed| SteerKey {
                    op_key: op_key.to_owned(),
                    turn: address.clone(),
                    number: turn,
                    owner: handed,
                }),
                Some(owner),
            ),
            None => (None, None),
        };
        let mut ticket = lane.keyed_steer_ticket(key);
        let input = SteerInput {
            // Sol r1 #8: the driver admits it only into the selected turn.
            turn,
            token: ticket.token(),
            text: params.text,
            expected_vendor_turn: vendor_turn.and_then(|id| VendorTurnId::try_from(id).ok()),
        };
        #[cfg(test)]
        self.faults.steer_calls.fetch_add(1, Ordering::AcqRel);
        let delivery = lane.driver.steer(input).await.map_err(|error| {
            // The driver reports no delivery of a refused input: the
            // request owns a keyed steer again, to record the refusal.
            if let Some(owner) = owner {
                *owner = ticket.reclaim();
            }
            match error {
                // Sol r1 #11 (C1 §3.4, C2 §2).
                SteerError::Unsupported => intake::unsupported_on(Verb::Steer, frozen),
                SteerError::NoActiveTurn => ApiError::NO_ACTIVE_TURN,
                SteerError::TurnMismatch => ApiError::TURN_MISMATCH,
                SteerError::OverCapacity => ApiError::CONTROL_LANE_FULL,
                SteerError::NotSteerable => ApiError::steer_failed("not_steerable", "none".into()),
                SteerError::NotDelivered => {
                    ApiError::steer_failed("not_delivered", "uncertain".into())
                }
                // Critical r2 #3: the vendor took it; no event records it.
                SteerError::NotRecorded { delivery } => ApiError::steer_failed(
                    "not_recorded",
                    steer_delivery(&delivery).to_owned().into(),
                ),
            }
        })?;
        if !ticket.committed().await {
            return Err(ApiError::STORE);
        }
        Ok(super::steer::delivered(&address, &delivery))
    }
}

/// The receipt's route and version fields of a plan (C1 §3.2).
fn version_of(plan: &RoutePlan) -> PlanFields {
    PlanFields {
        route: plan.route.to_owned(),
        adapter_version: plan.adapter_version.clone(),
        vendor_version: plan.vendor_version.clone(),
        version_status: plan.version_status,
    }
}

/// A spawn receipt's warnings (C1 §3.2, §5): the version status, then the
/// plan's own warnings of C1's closed list with VIA's messages, its
/// `config_switch_unverified` among them.
fn plan_warnings(version: &PlanFields, plan: &RoutePlan) -> Vec<Warning> {
    let mut warnings: Vec<Warning> = version.warning().into_iter().collect();
    warnings.extend(
        plan.warnings
            .iter()
            .filter(|warning| warning.code != "vendor_version_untested")
            .filter_map(|warning| Warning::adapter(warning.code, warning.data.clone()))
            .map(Warning::capped),
    );
    warnings
}

/// An empty prompt: an empty inline text, or an empty prompt file's blob.
fn is_empty(prompt: &Prompt) -> bool {
    match prompt {
        Prompt::Inline(text) => text.is_empty(),
        Prompt::Blob(blob) => blob.is_empty(),
    }
}

/// A receipt's free-space read (Task 4 design §5.3); `None` with the
/// floor off.
type FreeSpace = Result<u64, StoreError>;

/// Longest `instructions {path}` file (C1 §4).
const INSTRUCTIONS_MAX: u64 = 1024 * 1024;

/// Design §10.4: the whole prompt-file pass ends within this bound.
const PROMPT_FILE_PASS: std::time::Duration = std::time::Duration::from_secs(10);

/// A staged turn prompt: what the commit stores, the blob it adopts, and a
/// prompt file's content token for the retry identity.
struct Staged {
    prompt: Prompt,
    pending: Option<BlobRef>,
    content: Option<String>,
    /// The prompt's JSON string encoding's length, quotes included (C2
    /// `ParamSizes.prompt_json`).
    encoded: usize,
}

/// The bytes UTF-8 text `bytes` takes inside a JSON string, quotes
/// excluded, as `serde_json` escapes it: a byte at a time, since only
/// ASCII is escaped, so a chunk boundary inside a character does not
/// matter.
fn json_encoded(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .map(|byte| match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// A prompt file's content token (design §10.3): `sha256:<64 hex>:<len>`.
fn content_token(blob: &BlobRef) -> String {
    use std::fmt::Write as _;
    let mut token = String::from("sha256:");
    for byte in blob.sha256() {
        let _ = write!(token, "{byte:02x}");
    }
    let _ = write!(token, ":{}", blob.len());
    token
}
