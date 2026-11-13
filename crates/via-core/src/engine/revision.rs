//! The late revision of an `unknown` turn (C1 §5, §7.6 late row; C2 §4
//! `turn.late_terminal`): a vendor terminal for a turn whose end retained
//! none revises its stored envelope once, with `turn.revised`, in one
//! guarded Store batch.

use std::time::SystemTime;

use serde_json::{Map, Value};
use via_adapters::{Cleanup, TurnEvidence, VendorTerminal, VendorTerminalStatus};
use via_store::{CancelCause, RevisableTurn, RevisionRecord, StoreError};

use super::journal::Head;
use super::lane::Retained;
use super::latch::{FailureScope, FailureSite, WriteOutcome};
use super::output::project_invalid;
use super::progress::UsageLedger;
use super::terminal::classify;
use super::{Admission, Engine, Terminal, release_write_slot, write_slot};
use crate::api::{Cost, Event, EventBody, Usage, Warning, rfc3339};
use crate::intake::{Effective, Frozen, TurnPlan};
use crate::{SessionId, TurnNumber};

/// `turn.revised` `evidence` of a revision by a late vendor terminal.
const LATE_TERMINAL: &str = "late_terminal";

/// A built revision, before its sequence is known.
struct Revised {
    envelope: Value,
    state: &'static str,
    revision: u32,
    /// The structured output's spill took the commit's one retry.
    retried: bool,
    /// A tree session's notice of the revision (ownership §5.4).
    notice: Option<Value>,
}

impl Engine {
    /// Revises `session`'s turn `turn` by its late vendor terminal (C1
    /// §7.6): only while it is `unknown` and its end retained no terminal,
    /// which the Store's guard holds to (a turn never accepted, one that
    /// kept its terminal, one revised already or a closed session is left
    /// as it is). The state is Core's classification of the late terminal
    /// as of an accepted turn; a stored cancel the vendor's terminal
    /// answers is settled by it. The present structured output is
    /// validated against the frozen schema and spilled as at the turn's
    /// end (C1 Q2, §5), under a file name of the revision's own, so a file
    /// an attempt that did not commit wrote is never in the way; frozen
    /// values that do not decode are a corrupt row, and the
    /// revision is declined. A revision not committed is retried once at
    /// the same sequence and, failing again, is not made: the failure is
    /// scoped to the turn. An uncertain or corrupt outcome latches Store
    /// failure and is reconciled at restart (runtime §7), never assumed
    /// absent. Nothing is written once Store failure is pending.
    pub(super) async fn revise(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        late: &VendorTerminal,
    ) {
        if self.store_failed() {
            return;
        }
        let scope = FailureScope::Turn(session, turn);
        let revisable = match self.store.revisable(session, turn).await {
            Ok(Some(revisable)) => revisable,
            Ok(None) => return,
            Err(error) => {
                let outcome = WriteOutcome::of_read(&error);
                self.store_failure(FailureSite::Read, outcome, scope)
                    .finish()
                    .await;
                return;
            }
        };
        let Some(plan) = frozen_plan(&revisable) else {
            // C1 Q2, design §7.3 (fix r1 #6): never validated against
            // inputs that are absent only because they do not decode.
            self.store_failure(FailureSite::CorruptRow, WriteOutcome::NotCommitted, scope)
                .finish()
                .await;
            return;
        };
        let stored = (revisable.envelope, revisable.cancel_cause);
        let Some(revised) = self.revised((session, turn), &plan, stored, late).await else {
            // The spill that the revision names failed, its retry too.
            self.store_failure(FailureSite::Revision, WriteOutcome::NotCommitted, scope)
                .finish()
                .await;
            return;
        };
        // Test builds: the revision is built, its commit not yet sent.
        #[cfg(feature = "test-failpoints")]
        let _ = via_store::failpoint::hit_async("core.revision.commit").await;
        let admission = self.admission.lock().await;
        if self.store_failed() {
            return;
        }
        let (slot, made) = write_slot(&self.sessions, session);
        let head = std::sync::Arc::clone(&slot.head);
        let outcome = self
            .commit_revision((session, turn), &head, revised, &admission)
            .await;
        drop(head);
        release_write_slot(&self.sessions, session, &slot, made);
        if let Some(outcome) = outcome {
            self.store_failure(FailureSite::Revision, outcome, scope)
                .finish_held(&admission);
        }
    }

    /// [`Engine::revise`] by the running turn's own late terminal, kept
    /// until its terminal committed, if there is one.
    pub(super) async fn revise_kept(
        &self,
        session: &SessionId,
        turn: TurnNumber,
        late: Option<VendorTerminal>,
    ) {
        if let Some(late) = late {
            self.revise(session, turn, &late).await;
        }
    }

    /// Commits `revised` at the session's next sequence on `head`, under
    /// `admission`; the retry, unless the spill took it, holds the same
    /// head. The failed outcome to report, `None` once committed or
    /// refused by the guard. A first attempt not committed is reported
    /// here, before its retry.
    async fn commit_revision(
        &self,
        (session, turn): (&SessionId, TurnNumber),
        head: &Head,
        mut revised: Revised,
        admission: &Admission<'_>,
    ) -> Option<WriteOutcome> {
        let head = match head.lock(&self.store, session).await {
            Ok(head) => head,
            Err(error) => return Some(WriteOutcome::of_read(&error)),
        };
        let seq = head.next();
        let at = rfc3339(SystemTime::now());
        let Ok(event) = (Event {
            seq,
            session_id: session,
            turn: Some(turn.get()),
            late: true,
            at: &at,
            body: EventBody::TurnRevised {
                revision: revised.revision,
                from_state: "unknown",
                state: revised.state,
                evidence: LATE_TERMINAL,
            },
        })
        .to_value() else {
            return Some(WriteOutcome::NotCommitted);
        };
        // C1 §5: the range runs to the revision's event.
        if let Some(events) = revised.envelope.get_mut("events")
            && let Some(first) = events.get("first_seq").and_then(Value::as_u64)
        {
            events["last_seq"] = seq.into();
            events["count"] = (seq + 1 - first).into();
        }
        let mut retry = !revised.retried;
        loop {
            let record = RevisionRecord {
                session_id: session.clone(),
                turn,
                envelope: revised.envelope.clone(),
                event: event.clone(),
                notice: revised.notice.clone(),
            };
            let error = match self.store.commit_revision(record).await {
                Ok(()) => {
                    head.committed(1);
                    return None;
                }
                Err(StoreError::Refused(_)) => return None,
                Err(error) => error,
            };
            let outcome = WriteOutcome::of(&error);
            if outcome.head_unknown() {
                head.lost();
                return Some(outcome);
            }
            if !retry {
                return Some(outcome);
            }
            // The first attempt rolled back; the retry holds the same head.
            retry = false;
            self.store_failure(
                FailureSite::Revision,
                outcome,
                FailureScope::Turn(session, turn),
            )
            .finish_held(admission);
        }
    }

    /// The revised envelope of the turn's stored `envelope`, stopped by
    /// the caller's `cause` if one did, by `late`: `None` when the
    /// structured output it names could not be written. A spill whose
    /// retry wrote it reports its first failure, scoped to the turn, as a
    /// retried terminal's does (fix r1 #11).
    async fn revised(
        &self,
        (session, turn): (&SessionId, TurnNumber),
        plan: &TurnPlan,
        (mut envelope, cause): (Value, Option<CancelCause>),
        late: &VendorTerminal,
    ) -> Option<Revised> {
        let mut retained = Retained::of(late);
        let revision = envelope
            .get("revision")
            .and_then(Value::as_u64)
            .and_then(|revision| u32::try_from(revision).ok())
            .unwrap_or(0)
            .saturating_add(1);
        let missing = match &plan.effective {
            Some(effective) => self.validate_retained(effective, Some(&mut retained)).await,
            None => false,
        };
        let retried = self
            .spill_retained((session, turn), Some(revision), Some(&mut retained), true)
            .await?;
        if retried {
            let scope = FailureScope::Turn(session, turn);
            self.store_failure(FailureSite::Revision, WriteOutcome::NotCommitted, scope)
                .finish()
                .await;
        }
        // Only the exit comes from the evidence; the stored one stands.
        let evidence = TurnEvidence {
            exit: None,
            cleanup: Cleanup::Quiescent,
            journal_uncertain: false,
        };
        let mut terminal = classify(true, Some(late), Ok(evidence));
        settle_cancel(&mut envelope, &mut terminal, (late.status, cause));
        if missing && terminal.state == "completed" {
            terminal.warnings.push(Warning::STRUCTURED_OUTPUT_MISSING);
        }
        project_invalid(retained.output_invalid, &mut terminal);
        let state = terminal.state;
        apply(&mut envelope, terminal, retained, plan, revision);
        // Ownership §5.4: a revision appends a notice of its own, pending
        // even when the `unknown` one was acknowledged.
        let notice = super::tree::notice(&plan.frozen, &envelope);
        Some(Revised {
            envelope,
            state,
            revision,
            retried,
            notice,
        })
    }
}

/// The plan of the revisable turn's frozen inputs, decoded strictly (C1
/// Q2): `None` when its session's frozen values or the turn's effective
/// values do not decode, a corrupt row.
fn frozen_plan(revisable: &RevisableTurn) -> Option<TurnPlan> {
    let frozen = Frozen::decode(&revisable.route)?;
    let effective = serde_json::from_value::<Effective>(revisable.effective.clone()).ok()?;
    Some(TurnPlan {
        frozen,
        effective: Some(effective),
    })
}

/// C1 §7.6 late row for the stop the late terminal answers. Only a
/// caller's `cancel` or `close` (its recorded `cause`) makes an interrupted
/// terminal the vendor's acknowledgement, so the turn is `cancelled`; a
/// Core deadline's, Store's or protocol's stop leaves it a vendor
/// terminal, classified. A stored outcome `requested` or `unknown` becomes
/// `acknowledged` for an interrupted terminal; for any other, which ended
/// on its own, `unknown` becomes `requested`. `acknowledged` and `forced`
/// stand.
fn settle_cancel(
    envelope: &mut Value,
    terminal: &mut Terminal,
    (status, cause): (VendorTerminalStatus, Option<CancelCause>),
) {
    let interrupted = status == VendorTerminalStatus::Interrupted;
    if interrupted && cause.is_some() {
        terminal.state = "cancelled";
        terminal.failure = None;
        terminal.stop_reason = "interrupted";
    }
    let Some(cancel) = envelope
        .get_mut("cancel")
        .filter(|cancel| cancel.is_object())
    else {
        return;
    };
    let settled = match (interrupted, cancel.get("outcome").and_then(Value::as_str)) {
        (true, Some("requested" | "unknown")) => "acknowledged",
        (false, Some("unknown")) => "requested",
        _ => return,
    };
    cancel["outcome"] = settled.into();
}

/// Writes the revision's facts into the stored envelope: `revision`, the
/// state, failure and stop reasons, the structured output, and what the
/// late terminal reports of steps, usage, cost and vendor data (AD4, AD6);
/// its warnings are added once per code. A usage aggregate supersedes the
/// stored usage and its warning of an unverified interval (C1 §5). The
/// final text, timestamps, exit and cleanup stand: a vendor terminal
/// carries no text.
fn apply(
    envelope: &mut Value,
    terminal: Terminal,
    retained: Retained,
    plan: &TurnPlan,
    revision: u32,
) {
    let Some(members) = envelope.as_object_mut() else {
        return;
    };
    members.insert("revision".into(), revision.into());
    members.insert("state".into(), terminal.state.into());
    members.insert(
        "failure".into(),
        serde_json::to_value(&terminal.failure).unwrap_or(Value::Null),
    );
    members.insert("stop_reason".into(), terminal.stop_reason.into());
    members.insert(
        "vendor_stop_reason".into(),
        terminal.vendor_stop_reason.into(),
    );
    members.insert(
        "structured_output".into(),
        retained.structured_output.unwrap_or(Value::Null),
    );
    members.insert(
        "structured_output_file".into(),
        serde_json::to_value(&retained.structured_output_file).unwrap_or(Value::Null),
    );
    if let Some(steps) = retained.steps {
        members.insert("steps".into(), steps.into());
    }
    if let Some(aggregate) = &retained.usage {
        let figure = UsageLedger::default().figure(Some(aggregate));
        // Unavailable usage covers no interval (picrit round 4).
        let unverified = figure
            .as_ref()
            .is_some_and(|(tokens, interval)| *interval && !tokens.unavailable());
        let usage = Usage::reported(
            figure.map(|(tokens, _)| tokens),
            unverified,
            plan.frozen.token_scope(),
        );
        if let Ok(usage) = serde_json::to_value(usage) {
            members.insert("usage".into(), usage);
            if let Some(Value::Array(warnings)) = members.get_mut("warnings") {
                // The aggregate's own interval decides the warning (C2 §5).
                let code = Warning::USAGE_INTERVAL_UNVERIFIED.code();
                let warned = |kept: &Value| kept.get("code").and_then(Value::as_str) == Some(code);
                if !unverified {
                    warnings.retain(|kept| !warned(kept));
                } else if !warnings.iter().any(warned)
                    && let Ok(warning) = serde_json::to_value(Warning::USAGE_INTERVAL_UNVERIFIED)
                {
                    warnings.push(warning);
                }
            }
        }
    }
    if let Some(cost) = &retained.cost
        && let Ok(cost) = serde_json::to_value(Cost::reported(cost))
    {
        members.insert("cost".into(), cost);
    }
    if let Some(Value::Object(vendor)) = members.get_mut("vendor") {
        // The acceptance's own turn ID is the envelope's.
        merge(vendor, retained.vendor);
    }
    if let Some(Value::Array(warnings)) = members.get_mut("warnings") {
        for warning in terminal.warnings {
            let known = warnings
                .iter()
                .any(|kept| kept.get("code").and_then(Value::as_str) == Some(warning.code()));
            if !known && let Ok(warning) = serde_json::to_value(warning.capped()) {
                warnings.push(warning);
            }
        }
    }
}

/// The late terminal's vendor data over the stored members, but for its
/// `turn_id`.
fn merge(vendor: &mut Map<String, Value>, mut data: Map<String, Value>) {
    data.remove("turn_id");
    vendor.extend(data);
}
