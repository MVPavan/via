//! The shared `drive()` harness's run half (x.3.2 plan, C2): the turns of
//! a conformance case that plan, run through the real `SessionDriver` over
//! Route, Wire and Host, against the fake replaying the case's fixture.
//! [`Pure::drive`] finishes what [`Pure::run`] started.
//!
//! In the checker's order (`conformance_expect.rs`, `drive()` obligations):
//! - every session is opened logically with its spawn plan, its frozen
//!   values and a working directory of the case's own (the fixtures' `cwd`
//!   is a recorded path the vendor never reads back);
//! - the turns run in order: a turn waits for the previous turn of the
//!   case to settle, or, with `start_after`, for that event of the named
//!   turn; a session's turns never overlap (Core's FIFO). Each turn is
//!   committed to the Store first, as Core commits it before the driver
//!   runs it;
//! - a turn's `stop`, `steer` attempts and `gates` act at their events: a
//!   turn event (`accepted`, `tool_started`, `handshake`, the first
//!   identity confirmation or acceptance, whichever comes first) seen on
//!   the session's observation channel, or a gate's `at <step> launch <n>`
//!   line on the fake's progress log (a steer's `after` names one as
//!   `progress:<line>`); a steer attempt with `overlap` is made at its
//!   event without waiting for the answer of the one before it, and one
//!   with `turn` is selected for that turn rather than the running one;
//!   one with `decoded` also waits until Route read that many messages;
//! - a session's stated `close` runs as soon as its own last turn settled;
//! - `launches` and every checkpoint come from the launch log, and each
//!   launch a per-turn route's turn made is judged by the replay's own
//!   verdict ([`replay_exit`]) from the turn's exit and its `stderr.log`.
//!
//! Time is real, not paused: Host's own waits poll with timers, which a
//! paused clock would never fire. What the checker calls controlled time
//! is kept by the gates' ordering (the fake waits at each `await_signal`
//! until the driver snapshots and signals it) and by a gate's `advance_ms`,
//! which the driver waits out before its snapshot, so every timer armed
//! before it has fired.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use via_adapters::{
    AdapterError, AdapterSet, AdapterShutdown, Admitted, CancellationToken, ClassHint, Cleanup,
    CloseMode, CloseReport, Deadline, DenialKind, DriverFailure, DriverHealth, InheritPlan,
    Observation, ObservationItem, ParamSizes, Prepared, RouteError, RoutePlan, SessionCx,
    SessionDriver, SessionRef, SessionSpec, StartRejected, SteerDelivery, SteerError, SteerInput,
    SteerToken, StopCause, StopOrder, StopReason, TaskTracker, TurnActivity, TurnCx, TurnEnd,
    TurnNumber, TurnParams, TurnSpec, UnparsedOutput, VendorTerminal, VendorTerminalStatus,
    VendorTurnId, observation_channel,
};
use via_store::{ResumeRecord, SessionId, SpawnRecord, SubmissionRecord, TerminalRecord};

use crate::conformance_drive::{Pure, refusal_name};

#[path = "fake_signal.rs"]
mod fake_signal;
use crate::conformance_expect::{TurnOutcome, replay_exit};

/// Marks each reported leftover process `escapee: true` when it is one of
/// `escapees` (same pid, still live with the recorded start ticks), else
/// `false`: an expectation states which it reports.
fn mark_escapees(outcome: &mut TurnOutcome, escapees: &[fake_signal::Escapee]) {
    let Some(processes) = outcome
        .leftovers
        .as_mut()
        .and_then(|report| report["processes"].as_array_mut())
    else {
        return;
    };
    for process in processes {
        let pid = process["pid"].as_u64();
        let own = escapees
            .iter()
            .any(|escapee| Some(u64::from(escapee.pid)) == pid && escapee.is_live());
        process["escapee"] = json!(own);
    }
}

/// Whether `path` appears within [`FIXTURE_WAIT`].
#[cfg(feature = "test-failpoints")]
async fn until_file(path: &Path) -> bool {
    let started = tokio::time::Instant::now();
    while !path.exists() {
        if started.elapsed() > FIXTURE_WAIT {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
    true
}

/// The wall of a turn whose case states no deadline.
const WALL: Duration = Duration::from_secs(30);
/// C1 P7's tool-grace window when a turn states none.
const TOOL_GRACE: Duration = Duration::from_secs(60);
/// A stop order's `force_at` after its event: room for the soft stop.
const STOP_FORCE: Duration = Duration::from_secs(5);
/// S1's cleanup allowance after `force_at`.
const CLOSE_BY: Duration = Duration::from_secs(3);
/// A session close's deadline.
const CLOSE_DEADLINE: Duration = Duration::from_secs(10);
/// The bound on any wait for the fake's progress log.
const FIXTURE_WAIT: Duration = Duration::from_secs(10);
/// How often the driver polls the fake's logs.
const POLL: Duration = Duration::from_millis(10);
/// A gate's observations are taken once none arrived for this long.
const QUIET: Duration = Duration::from_millis(200);
/// How long the real opens' interval stays open after the last one: a
/// start or write an open spawned asynchronously counts there. A time
/// window, not a barrier (review r2 #5): `open_session` gives no
/// completion signal for work it might schedule, so an effect delayed past
/// this window would land during the turn, outside `pure_writes` and
/// `after_open`.
const OPEN_SETTLE: Duration = Duration::from_millis(100);

/// How a case is driven beyond its expectation: a test seam for cases the
/// schema cannot state.
#[derive(Clone, Copy, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one independent test seam"
)]
pub(crate) struct Knobs {
    /// Core takes no observation of launch 1 until the fake has read its
    /// `n`th input line (`read <n> launch 1`): the session's channel
    /// fills, as when Core's consumer stalls.
    pub(crate) hold_until_read: Option<usize>,
    /// The stop is ordered twice, a fresh order 50 ms after the first: a
    /// duplicate cancel, which must not write a second interrupt.
    pub(crate) repeat_stop: bool,
    /// Every session is opened with `allow_untested` set.
    pub(crate) allow_untested: bool,
    /// Core never takes an observation while the turn runs: its consumer
    /// stalls past the driver's stall bound.
    pub(crate) stall_consumer: bool,
    /// The daemon force is set once the fake logs this progress line (for
    /// example `at 5 launch 1`); or, as `scan <n>`, once Route holds the
    /// case's `n`th leftover scan (`routes.leftovers.scan`, armed `pause`
    /// by the test in the active failpoint directory), which is then
    /// released (via-daz review r1 #1).
    pub(crate) force_on: Option<&'static str>,
    /// Core takes no observation for this long after the turn starts.
    pub(crate) hold_for: Option<Duration>,
    /// A cancel is ordered this long after the turn starts.
    pub(crate) stop_after: Option<Duration>,
    /// [`Knobs::stop_after`] sets the daemon force instead of a cancel.
    pub(crate) force_not_stop: bool,
    /// Each session's health is read once it left `open` (within
    /// [`FIXTURE_WAIT`]): a failure an idle driver latches after its last
    /// turn settled (x.3.2 X0 item 13.2).
    pub(crate) await_failure: bool,
    /// A cancel's stop order is already set when the turn starts (x.3.2
    /// Q5: nothing launches).
    pub(crate) stop_before: bool,
    /// The daemon force is already set when the turn starts (x.3.2 Q5).
    pub(crate) force_before: bool,
    /// The `run_turn` future of the turn at this index is dropped as Core
    /// takes its acceptance (x.3.2 X3 fix r2 #7): the turn is abandoned,
    /// with no end of its own. Its outcome is what was observed, its
    /// error, terminal and cleanup null.
    pub(crate) abandon_on_accept: Option<u32>,
    /// A turn's `run_turn` future is dropped once the fake logs
    /// [`Abandon::at`], and its fake is sent its gate signal at once,
    /// before Route's task runs again; the case then waits for
    /// [`Abandon::until`] and fails if the fake logged [`Abandon::never`]
    /// (review r2 #1: what the drop withdrew never reaches the vendor).
    /// Its outcome is that of [`Knobs::abandon_on_accept`].
    pub(crate) abandon_at: Option<&'static Abandon>,
    /// The case injects this many server-registry task panics: the final
    /// shutdown reports exactly them failed, and nothing else unsettled.
    pub(crate) panicked_tasks: usize,
    /// `(admitted, point)`: the turn at index `admitted` is admitted only
    /// once failpoint `point` paused its first occurrence (its `ack`
    /// marker exists), and the point is released once that turn's run
    /// ended (x.3.2 X3 fix r4 #7: an observable gate holds the case's
    /// window open).
    pub(crate) admit_while_paused: Option<(usize, &'static str)>,
    /// `(admitted, earlier)`: the turn at index `admitted` is admitted only
    /// once Route read, under turn `earlier`'s decode fence, a message it
    /// delivered for no turn (x.3.2 X3 fix r3 #7: a routing gate).
    pub(crate) admit_after_routed: Option<(usize, usize)>,
    /// `(admitted, count)`: the turn at index `admitted` is admitted only
    /// once its session's channel, drained between turns as Core drains
    /// it, gave `count` late observations (x.3.2 X3 fix r3 #3).
    pub(crate) admit_after_late: Option<(usize, usize)>,
    /// The turn at this index is admitted only once its session's health
    /// failed (x.3.2 X3 fix r4 #5).
    pub(crate) admit_after_failure: Option<usize>,
    /// A session's stated close waits until the fake read this input
    /// line (`read <n> launch 1`): a late request's reply was written, so
    /// its placeholder is in the lane before the close (x.3.2 X3 fix r3
    /// #3).
    pub(crate) close_after_read: Option<usize>,
    /// x.3.2 X4 D4.2: the turn's stop is a cancel Core would publish
    /// capped at the turn's wall, before the wall but noticed after it:
    /// once failpoint `adapter.codex.ordered` paused the accepted turn's
    /// wait, before it polls its orders, the order is published (its
    /// `attached` asserted before the wall), the harness waits until its
    /// own clock reaches the wall, then releases the point. It replaces
    /// the stated stop's action.
    pub(crate) order_noticed_late: bool,
    /// x.3.2 X4 D4.2 R1: the turn's stop is a cancel Core would publish
    /// capped at the turn's wall, after the wall: once the fake logged
    /// this progress line (its gate after the wall's interrupt, `at
    /// <step> launch 1`), the order is published (its `attached` asserted
    /// at or after the wall), then the gate is signalled. It replaces the
    /// stated stop's action.
    pub(crate) order_after_wall: Option<&'static str>,
    /// `(admitted, point)`: before the turn at index `admitted` starts,
    /// failpoint `point`'s first occurrence is released, and the case
    /// waits [`RELEASE_SETTLE`] (a paused anchor's cleanup runs meanwhile).
    pub(crate) release_before: Option<(usize, &'static str)>,
    /// `(before, change)`: `change` runs on the case's state directory
    /// before the turn at index `before` starts (a profile fixed between
    /// turns); with `before` `None`, at each gate, after its fences are
    /// sampled and before the fake is signalled (a profile changed while
    /// the turn executes).
    pub(crate) change: Option<(Option<u32>, Change)>,
}

/// A test's change to the case's state directory, given its path.
pub(crate) type Change = fn(&Path) -> std::io::Result<()>;

/// How long [`Knobs::release_before`] waits after the release.
const RELEASE_SETTLE: Duration = Duration::from_secs(2);

/// The failpoint at an accepted Codex turn's wait, before it polls its
/// orders.
const ORDERED: &str = "adapter.codex.ordered";

/// The stop kind `wall`: the turn's own wall (`deadlines.wall_ms`) is the
/// stop, so no order is sent, and the event `after`, seen at `now`, must
/// come before it.
fn before_wall(
    now: tokio::time::Instant,
    wall: tokio::time::Instant,
    after: &str,
) -> Result<(), String> {
    if now < wall {
        Ok(())
    } else {
        Err(format!("the wall passed before {after}"))
    }
}

/// What a running turn has shown so far, for its side actions.
#[derive(Clone, Copy, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one event a side action waits for"
)]
struct Seen {
    accepted: bool,
    tool_started: bool,
    handshake: bool,
    settled: bool,
}

impl Seen {
    fn has(self, event: &str) -> bool {
        match event {
            "accepted" => self.accepted,
            "tool_started" => self.tool_started,
            "handshake" => self.handshake,
            _ => false,
        }
    }
}

/// One opened session.
struct Session {
    id: SessionId,
    driver: SessionDriver,
    receiver: RefCell<Option<mpsc::Receiver<Admitted>>>,
    plan: RoutePlan,
    /// The frozen `instructions`' and `cwd`'s sizes in bytes, as Core's
    /// `check_turn` of a later turn carries them; `None` instructions when
    /// the session has none.
    sizes: (Option<usize>, usize),
    /// The turns committed so far.
    turns: RefCell<u32>,
    /// Each vendor turn an accepted turn named, with the turn's index.
    vendor_turns: RefCell<Vec<(String, usize)>>,
}

/// The shared state of one case's run.
struct Run<'a> {
    pure: &'a Pure,
    expect: &'a Value,
    replay: &'a Value,
    knobs: Knobs,
    sessions: BTreeMap<String, Session>,
    /// Each opened session's launch count right after its real
    /// `open_session()`: its `after_open` checkpoint.
    opened: BTreeMap<String, u64>,
    /// Each turn's progress, by index.
    seen: Vec<watch::Sender<Seen>>,
    /// The connection IDs and acceptance tokens of the case, first seen
    /// first: an observation's ordinal among them.
    ordinals: RefCell<(Vec<String>, Vec<u64>)>,
    tracker: TaskTracker,
    cancel: CancellationToken,
    /// Each settled turn's activity, by index.
    settled: RefCell<BTreeMap<usize, TurnActivity>>,
}

impl Pure {
    /// Runs the case: its planned turns through the real driver, then the
    /// outcome. A case whose every turn was refused needs no driver.
    pub(crate) fn drive(
        self,
        expect: &Value,
        replay: &Path,
        knobs: Knobs,
    ) -> Result<crate::conformance_expect::Outcome, String> {
        self.drive_then(expect, replay, knobs, |_| Ok(()))
    }

    /// [`Pure::drive`], with `then` on the adapter set the case ran on
    /// once every turn settled (and every stated close ran), before the
    /// shutdown closes the rest: a test's checks of what the run left
    /// behind (a cached refusal, a live server's catalog).
    pub(crate) fn drive_then(
        self,
        expect: &Value,
        replay: &Path,
        knobs: Knobs,
        then: impl FnOnce(&Self) -> Result<(), String>,
    ) -> Result<crate::conformance_expect::Outcome, String> {
        if self.pending.is_empty() {
            then(&self)?;
            return self.planned_only();
        }
        let text = fs::read_to_string(replay).map_err(|e| format!("replay: {e}"))?;
        let replay: Value = serde_json::from_str(&text).map_err(|e| format!("replay: {e}"))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime: {e}"))?;
        let mut pure = self;
        let result = runtime.block_on(async {
            let mut run = Run::open(&pure, expect, &replay, knobs)?;
            // The open interval ends once whatever the opens spawned had
            // its chance to run: a start counts at the last open.
            tokio::time::sleep(OPEN_SETTLE).await;
            let settled = pure.launches()?;
            if let Some(last) = run.opened.values_mut().last() {
                *last = settled;
            }
            let opened = (std::mem::take(&mut run.opened), pure.writes()?);
            let turns = run.all().await;
            if knobs.await_failure {
                run.until_failed().await;
            }
            let health = run.health();
            let checked = then(&pure);
            let servers = run.shutdown().await;
            let turns = turns?;
            servers?;
            checked?;
            Ok::<_, String>((turns, health, opened))
        });
        let (turns, health, (opened, writes)) = result?;
        pure.outcome.checkpoints.after_open.extend(opened);
        pure.outcome.pure_writes = writes;
        let launches = pure.launches()?;
        for (index, (outcome, after)) in turns.into_iter().enumerate() {
            if pure.pending.contains(&index) {
                pure.outcome.turns[index] = outcome.turn;
                if let Some((label, close)) = outcome.close {
                    pure.outcome.closes.insert(label, Some(close));
                }
            }
            pure.outcome.checkpoints.after_turn.push(after);
        }
        pure.outcome.health = health;
        pure.outcome.launches = launches;
        Ok(std::mem::take(&mut pure.outcome))
    }
}

/// One turn's result in the run.
#[derive(Default)]
struct Ran {
    turn: TurnOutcome,
    /// The session's close, when this turn was its last and it states one.
    close: Option<(String, Value)>,
}

impl<'a> Run<'a> {
    /// Opens every planned session, in label order.
    fn open(
        pure: &'a Pure,
        expect: &'a Value,
        replay: &'a Value,
        knobs: Knobs,
    ) -> Result<Self, String> {
        let turns = expect["turns"].as_array().ok_or("turns")?;
        let tracker = TaskTracker::new();
        let cancel = CancellationToken::new();
        let mut sessions = BTreeMap::new();
        let mut opened = BTreeMap::new();
        for (number, (label, plan)) in pure.plans.iter().enumerate() {
            let session = &expect["sessions"][label];
            let first = turns
                .iter()
                .find(|turn| session_of(turn) == label)
                .ok_or_else(|| format!("session {label} has no turn"))?;
            let id = SessionId::try_from(format!("s_{:012}", number + 1).as_str())
                .map_err(str::to_owned)?;
            // A server route sends the session's directory to the vendor,
            // which the fixture pins: the recorded `cwd` itself, never
            // created (x.3.2 X3). A per-turn route gets one of the case's.
            let cwd = if let (Some(_), Some(recorded)) = (&plan.server_key, session["cwd"].as_str())
            {
                PathBuf::from(recorded)
            } else {
                let cwd = pure.case_dir.path().join(format!("work-{label}"));
                fs::create_dir_all(&cwd).map_err(|e| format!("cwd: {e}"))?;
                cwd
            };
            let sizes = (
                session["instructions"].as_str().map(str::len),
                cwd.as_os_str().len(),
            );
            let spec = SessionSpec {
                session_id: id.clone(),
                model: plan.model.resolved.clone(),
                instructions: session["instructions"].as_str().map(str::to_owned),
                initial_bound: optional(&first["params"]["bound"])?,
                cwd,
                vendor: optional(&session["vendor_options"])?.unwrap_or_default(),
                inherit: InheritPlan {
                    requested: plan.inherit.requested,
                    effective: plan.inherit.effective,
                },
                confirmed_vendor_session_id: session["resume"].as_str().map(str::to_owned),
                allow_untested: knobs.allow_untested,
                vendor_args: via_adapters::VendorArgs::default(),
            };
            let session_ref = SessionRef {
                harness: plan.harness.to_owned(),
                route: plan.route.to_owned(),
                adapter_version: plan.adapter_version.clone(),
            };
            let (observations, receiver) = observation_channel();
            let cx = SessionCx {
                observations,
                tracker: tracker.clone(),
                cancel: cancel.clone(),
            };
            let driver = pure.set.open_session(&session_ref, spec, cx);
            opened.insert(label.clone(), pure.launches()?);
            sessions.insert(
                label.clone(),
                Session {
                    id,
                    driver,
                    receiver: RefCell::new(Some(receiver)),
                    plan: plan.clone(),
                    sizes,
                    turns: RefCell::new(0),
                    vendor_turns: RefCell::default(),
                },
            );
        }
        let seen = turns
            .iter()
            .map(|_| watch::Sender::new(Seen::default()))
            .collect();
        Ok(Self {
            pure,
            expect,
            replay,
            knobs,
            sessions,
            opened,
            seen,
            ordinals: RefCell::new((Vec::new(), Vec::new())),
            tracker,
            cancel,
            settled: RefCell::new(BTreeMap::new()),
        })
    }

    /// Runs every turn, each at its start condition; returns each turn's
    /// result and the launch count once it settled.
    async fn all(&self) -> Result<Vec<(Ran, u64)>, String> {
        let turns = self.expect["turns"].as_array().ok_or("turns")?;
        let futures: Vec<Running<'_>> = turns
            .iter()
            .enumerate()
            .map(|(index, turn)| {
                Box::pin(self.turn(index, turn)) as Pin<Box<dyn Future<Output = _> + '_>>
            })
            .collect();
        join_all(futures).await.into_iter().collect()
    }

    /// One turn: its start condition, then the turn (or its refusal),
    /// then the session's close when it was the session's last.
    async fn turn(&self, index: usize, turn: &Value) -> Result<(Ran, u64), String> {
        self.start_condition(index, turn).await?;
        let label = session_of(turn).to_owned();
        let mut ran = Ran::default();
        // Dropped once the turn's run ended, or on an early error, so the
        // paused point never holds the case past it.
        let release = self
            .knobs
            .admit_while_paused
            .filter(|(at, _)| *at == index)
            .map(|(_, point)| Release(point));
        if !self.pure.pending.contains(&index) {
            self.dispatch(index, turn).await?;
        }
        if self.pure.pending.contains(&index) {
            let session = self
                .sessions
                .get(&label)
                .ok_or_else(|| format!("turn {index}: session {label} was not opened"))?;
            let spec = self.turn_spec(turn)?;
            ran.turn = match resume_refusal(&self.pure.set, session, &spec) {
                Some(refusal) => TurnOutcome {
                    plan_refusal: Some(refusal),
                    ..TurnOutcome::default()
                },
                None => self.run_turn(index, turn, session).await?,
            };
            drop(release);
            let last = self.expect["turns"]
                .as_array()
                .and_then(|turns| turns.iter().rposition(|t| session_of(t) == label));
            if last == Some(index)
                && let Some(close) = self.expect["sessions"][&label]["close"].as_object()
            {
                let mode = match close.get("mode").and_then(Value::as_str) {
                    Some("force") => CloseMode::Force,
                    _ => CloseMode::Graceful,
                };
                if let Some(read) = self.knobs.close_after_read {
                    self.until_progress(&format!("read {read} launch 1"))
                        .await?;
                }
                let deadline = Deadline::at(tokio::time::Instant::now() + CLOSE_DEADLINE);
                let report = self.close_draining(session, mode, deadline).await;
                ran.close = Some((
                    label.clone(),
                    json!({
                        "vendor_closed": report.vendor_closed,
                        "cleanup": cleanup_name(report.cleanup),
                    }),
                ));
            }
        }
        let after = self.pure.launches()?;
        self.seen[index].send_modify(|seen| seen.settled = true);
        Ok((ran, after))
    }

    /// A turn is admitted (committed, as Core queues it) at its
    /// `start_after` event, else once the turn before it settled; it runs
    /// only once its session's previous turn settled ([`Self::dispatch`]),
    /// so a turn admitted during its predecessor's tool waits queued
    /// (critical r1 #5).
    async fn start_condition(&self, index: usize, turn: &Value) -> Result<(), String> {
        if let Some(after) = turn.get("start_after").filter(|after| !after.is_null()) {
            let earlier = after["turn"]
                .as_u64()
                .and_then(|turn| usize::try_from(turn).ok())
                .filter(|turn| *turn < index)
                .ok_or_else(|| format!("turn {index}: start_after.turn"))?;
            let event = after["event"].as_str().unwrap_or_default().to_owned();
            let mut seen = self.seen[earlier].subscribe();
            let _ = seen.wait_for(|seen| seen.has(&event) || seen.settled).await;
        } else if index > 0 {
            let mut seen = self.seen[index - 1].subscribe();
            let _ = seen.wait_for(|seen| seen.settled).await;
        }
        if let Some((at, point)) = self.knobs.admit_while_paused
            && at == index
        {
            paused(point).await?;
        }
        if let Some((at, earlier)) = self.knobs.admit_after_routed
            && at == index
        {
            self.routed_after(earlier).await?;
        }
        if let Some((at, count)) = self.knobs.admit_after_late
            && at == index
        {
            self.late_between_turns(turn, count).await?;
        }
        if self.knobs.admit_after_failure == Some(index) {
            self.health_failed(turn).await?;
        }
        if let Some((at, point)) = self.knobs.release_before
            && at == index
        {
            drop(Release(point));
            tokio::time::sleep(RELEASE_SETTLE).await;
        }
        if let Some((Some(at), change)) = self.knobs.change
            && usize::try_from(at).is_ok_and(|at| at == index)
        {
            change(self.pure.state.path()).map_err(|e| format!("turn {index}: change: {e}"))?;
        }
        Ok(())
    }

    /// [`Knobs::change`] at gate `step`, when it runs at gates.
    fn change_at_gate(&self, step: u64) -> Result<(), String> {
        match self.knobs.change {
            Some((None, change)) => {
                change(self.pure.state.path()).map_err(|e| format!("gate {step}: change: {e}"))
            }
            Some((Some(_), _)) | None => Ok(()),
        }
    }

    /// Resolves once the health of the session of `turn` failed, within
    /// [`FIXTURE_WAIT`].
    async fn health_failed(&self, turn: &Value) -> Result<(), String> {
        let label = session_of(turn);
        let session = self
            .sessions
            .get(label)
            .ok_or_else(|| format!("session {label} was not opened"))?;
        let mut health = session.driver.health();
        let failed = health.wait_for(|health| matches!(health, DriverHealth::Failed { .. }));
        match tokio::time::timeout(FIXTURE_WAIT, failed).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) | Err(_) => Err(format!("session {label}'s health never failed")),
        }
    }

    /// Drains the session of `turn` between its turns, as Core does,
    /// until [`Pure::late`] holds `count` observations, within
    /// [`FIXTURE_WAIT`].
    async fn late_between_turns(&self, turn: &Value, count: usize) -> Result<(), String> {
        let label = session_of(turn);
        let session = self
            .sessions
            .get(label)
            .ok_or_else(|| format!("session {label} was not opened"))?;
        let mut receiver = session
            .receiver
            .borrow_mut()
            .take()
            .ok_or("the session's channel is in use")?;
        let started = tokio::time::Instant::now();
        let mut outcome = Ok(());
        while self.pure.late.borrow().len() < count {
            let left = FIXTURE_WAIT.saturating_sub(started.elapsed());
            let Ok(Some(admitted)) = tokio::time::timeout(left, receiver.recv()).await else {
                outcome = Err(format!(
                    "{} of {count} late observations between turns",
                    self.pure.late.borrow().len()
                ));
                break;
            };
            self.observe_late(session, &admitted.item);
        }
        *session.receiver.borrow_mut() = Some(receiver);
        outcome
    }

    /// Resolves once Route read, under settled turn `earlier`'s decode
    /// fence, a message it delivered for no turn, within [`FIXTURE_WAIT`].
    async fn routed_after(&self, earlier: usize) -> Result<(), String> {
        let activity = self
            .settled
            .borrow()
            .get(&earlier)
            .cloned()
            .ok_or_else(|| format!("turn {earlier} has not settled"))?;
        let started = tokio::time::Instant::now();
        while activity.decoded() <= activity.delivered() {
            if started.elapsed() > FIXTURE_WAIT {
                return Err(format!(
                    "nothing undelivered was routed under turn {earlier}'s fence"
                ));
            }
            tokio::time::sleep(POLL).await;
        }
        Ok(())
    }

    /// Core's FIFO: a turn runs only once its session's previous turn
    /// settled.
    async fn dispatch(&self, index: usize, turn: &Value) -> Result<(), String> {
        let label = session_of(turn);
        let turns = self.expect["turns"].as_array().ok_or("turns")?;
        for earlier in (0..index).rev() {
            if session_of(&turns[earlier]) == label {
                let mut seen = self.seen[earlier].subscribe();
                let _ = seen.wait_for(|seen| seen.settled).await;
                break;
            }
        }
        Ok(())
    }

    /// Commits the session's next turn, as Core does before running it.
    async fn commit(&self, session: &Session, prompt: &str) -> Result<TurnNumber, String> {
        let number = {
            let mut turns = session.turns.borrow_mut();
            *turns += 1;
            *turns
        };
        let turn = TurnNumber::try_from(number).map_err(|e| format!("turn number: {e:?}"))?;
        let at = "2026-01-01T00:00:00.000Z";
        let client = self.pure.store().client();
        let committed = if number == 1 {
            client
                .commit_spawn(SpawnRecord {
                    session_id: session.id.clone(),
                    handle_hash: [7_u8; 32],
                    receipt: json!({"state": "queued"}),
                    params: json!({"harness": session.plan.harness}),
                    label: None,
                    prompt: prompt.into(),
                    effective: json!({"deadlines": {"wall_ms": 1}}),
                    initial_event: json!({"seq": 1, "type": "turn.queued", "turn": 1, "at": at}),
                })
                .await
                .map(drop)
        } else {
            // A server route's turn stays running until its terminal
            // commits, as Core commits it; the harness ends it here so the
            // next submission may run (x.3.2 X3).
            if session.plan.server_key.is_some() {
                let previous =
                    TurnNumber::try_from(number - 1).map_err(|e| format!("turn number: {e:?}"))?;
                let seq = client
                    .next_seq(&session.id)
                    .await
                    .map_err(|e| format!("next seq: {e}"))?
                    .ok_or("no next seq")?;
                client
                    .commit_terminal(TerminalRecord {
                        session_id: session.id.clone(),
                        turn: previous,
                        envelope: json!({"state": "failed"}),
                        event: json!({"seq": seq, "type": "turn.ended", "turn": number - 1, "at": at}),
                        steps: Vec::new(),
                        link_released: true,
                        notice: None,
                    })
                    .await
                    .map_err(|e| format!("end turn {}: {e}", number - 1))?;
            }
            // A server route's submissions took sequence numbers too.
            let seq = if session.plan.server_key.is_some() {
                client
                    .next_seq(&session.id)
                    .await
                    .map_err(|e| format!("next seq: {e}"))?
                    .ok_or("no next seq")?
            } else {
                u64::from(number)
            };
            client
                .commit_resume(ResumeRecord {
                    session_id: session.id.clone(),
                    turn,
                    prompt: prompt.into(),
                    effective: json!({"deadlines": {"wall_ms": 1}}),
                    event: json!({"seq": seq, "type": "turn.queued", "turn": number, "at": at}),
                    operation: None,
                })
                .await
                .map(drop)
        };
        committed.map_err(|e| format!("commit turn {number}: {e}"))?;
        // A server route links the turn to its server, which needs the
        // turn running, as Core's submission makes it (x.3.2 X3).
        if session.plan.server_key.is_some() {
            let seq = client
                .next_seq(&session.id)
                .await
                .map_err(|e| format!("next seq: {e}"))?
                .ok_or("no next seq")?;
            client
                .commit_submission(SubmissionRecord {
                    session_id: session.id.clone(),
                    turn,
                    event: json!({"seq": seq, "type": "turn.submitted", "turn": number, "at": at}),
                })
                .await
                .map_err(|e| format!("submit turn {number}: {e}"))?;
        }
        Ok(turn)
    }

    /// The turn's spec, from its `params` and its session's vendor
    /// options.
    fn turn_spec(&self, turn: &Value) -> Result<TurnSpec, String> {
        let params = &turn["params"];
        Ok(TurnSpec {
            prompt: params["prompt"].as_str().unwrap_or_default().to_owned(),
            effort: params["effort"].as_str().map(str::to_owned),
            bound: optional(&params["bound"])?,
            output_schema: if params["output_schema"].is_null() {
                None
            } else {
                Some(
                    serde_json::value::to_raw_value(&params["output_schema"])
                        .map_err(|e| format!("output_schema: {e}"))?,
                )
            },
            max_steps: params["max_steps"].as_u64(),
            vendor: optional(&self.expect["sessions"][session_of(turn)]["vendor_options"])?
                .unwrap_or_default(),
        })
    }

    /// Runs one planned turn beside its side actions and collects its
    /// outcome.
    #[expect(
        clippy::too_many_lines,
        reason = "one turn's drive: its drain with Core's idle deadline, side actions and outcome"
    )]
    async fn run_turn(
        &self,
        index: usize,
        turn: &Value,
        session: &Session,
    ) -> Result<TurnOutcome, String> {
        let spec = self.turn_spec(turn)?;
        let number = self.commit(session, &spec.prompt).await?;
        self.dispatch(index, turn).await?;
        let (wall, tool_grace) = bounds(turn);
        let now = tokio::time::Instant::now();
        let ((stop, stop_rx), (force, force_rx)) = self.ordered_before(now);
        let prepared = session.driver.prepare();
        let capacity = matches!(prepared, Prepared::NeedsConnection)
            .then(|| Box::new(()) as via_adapters::CapacityToken);
        let activity = TurnActivity::new(now);
        let cx = TurnCx {
            turn: number,
            prepared,
            capacity,
            activity: activity.clone(),
            wall: Deadline::at(now + wall),
            tool_grace,
            stop: stop_rx,
            force: force_rx,
            stop_ack: via_adapters::StopAck::new(),
        };
        let launches_before = self.pure.launches()?;
        let observed = Rc::new(RefCell::new(Vec::<Value>::new()));
        let mut receiver = session
            .receiver
            .borrow_mut()
            .take()
            .ok_or("the session's channel is in use")?;
        let seen = &self.seen[index];
        let (ended_tx, ended) = watch::channel(false);
        let tools = RefCell::new(Tools::default());
        let settled = std::cell::Cell::new(None);
        let drain = async {
            let waiting = self.consumer_hold();
            tokio::pin!(waiting);
            let mut released = None;
            let mut idle = Idle::new(now, idle_budget(turn), &activity);
            let mut dropped = None;
            // [`Abandon::steer`]: made at the first tool start, held.
            let mut held = None;
            let end = {
                let running = session.driver.run_turn(spec, cx);
                tokio::pin!(running);
                let abandoning = self.abandoning();
                tokio::pin!(abandoning);
                loop {
                    let taking = released.is_some() && !self.knobs.stall_consumer;
                    tokio::select! {
                        result = &mut waiting, if released.is_none() => released = Some(result),
                        Some(admitted) = receiver.recv(), if taking => {
                            idle.note(&admitted.item);
                            tools.borrow_mut().track(&admitted.item);
                            self.observe(&admitted.item, (session, index), seen, &observed);
                            if let Some(abandon) = self.knobs.abandon_at
                                && held.is_none()
                                && matches!(&admitted.item.observation,
                                    Observation::Progress(marks) if !marks.tools_started.is_empty())
                            {
                                let mut steer = Box::pin(session.driver.steer(SteerInput {
                                    turn: number,
                                    token: SteerToken::new(1),
                                    text: abandon.steer.to_owned(),
                                    expected_vendor_turn: None,
                                }));
                                // Admitted at its first poll.
                                let early = poll_now(steer.as_mut());
                                held = Some((steer, early));
                            }
                            if self.knobs.abandon_on_accept.map(usize::try_from) == Some(Ok(index))
                                && matches!(admitted.item.observation, Observation::Accepted(_))
                            {
                                break None;
                            }
                        }
                        () = idle.fired(), if taking => {}
                        abandon = &mut abandoning => {
                            dropped = Some(abandon);
                            break None;
                        }
                        end = &mut running => {
                            settled.set(Some(tokio::time::Instant::now()));
                            break Some(end);
                        }
                    }
                    // Core's idle decision behind its decode fence: the
                    // items queued then are handled first; a deadline they
                    // moved stands.
                    if taking && idle.reconciled(&stop) {
                        while let Ok(admitted) = receiver.try_recv() {
                            idle.note(&admitted.item);
                            tools.borrow_mut().track(&admitted.item);
                            self.observe(&admitted.item, (session, index), seen, &observed);
                        }
                        idle.expire(&stop);
                    }
                }
            };
            // `running` is dropped: the held steer answers, and the fake
            // reads on, before Route runs.
            let at_drop =
                held.ok_or("the held steer was never made")
                    .and_then(|(mut steer, early)| {
                        early
                            .or_else(|| poll_now(steer.as_mut()))
                            .map(|answer| steer_answer_name(&answer))
                            .ok_or("the held steer had no answer at the drop")
                    });
            let fenced = match dropped {
                Some(abandon) => self.after_drop(abandon, at_drop).await,
                None => Ok(()),
            };
            let released = if let Some(result) = released {
                result
            } else {
                waiting.await
            }
            .and(fenced);
            while let Ok(admitted) = receiver.try_recv() {
                tools.borrow_mut().track(&admitted.item);
                self.observe(&admitted.item, (session, index), seen, &observed);
            }
            ended_tx.send_replace(true);
            released.map(|()| end)
        };
        let side = self.side(
            turn,
            (session, number, &activity, now + wall),
            (seen, ended.clone()),
            (&stop, &observed),
        );
        let forcing = self.timed(&force, &stop, ended.clone());
        let (end, (steer, gates), ()) = tokio::join!(drain, side, forcing);
        *session.receiver.borrow_mut() = Some(receiver);
        self.settle_fence(index, &activity);
        let Some(end) = end? else {
            return Ok(abandoned(&observed.borrow(), session, steer, gates?));
        };
        let mut outcome = Self::outcome(&end, session, &observed.borrow());
        // A reported process is the case's own escapee only when it is one
        // the fake recorded, still live under that identity; then every
        // recorded escapee is stopped by that identity, reported or not.
        let escapees = fake_signal::escapees(&self.pure.case_file("progress"));
        mark_escapees(&mut outcome, &escapees);
        for escapee in escapees {
            escapee.stop()?;
        }
        outcome.group_absent = self.group_absent(&session.id, number).await?;
        outcome.steer = steer;
        outcome.gates = gates?;
        outcome.stop_facts = stop_facts(turn, &end);
        outcome.returned = settled.get().map(|at| at - now);
        // Only a stopped turn on a server route settles its cleanup apart
        // from its end (C1 P7); elsewhere the field is null.
        if session.plan.server_key.is_some() && !turn["stop"].is_null() {
            outcome.cleanup_settles = settled.get().map(|settled| {
                settles(&end, &tools.borrow(), settled, (now + wall, tool_grace)).to_owned()
            });
        }
        if self.pure.launches()? > launches_before && session.plan.server_key.is_none() {
            self.judge_launch(launches_before + 1, session, number, &end)?;
        }
        Ok(outcome)
    }

    /// Resolves once the fake logged [`Knobs::abandon_at`]'s line; never
    /// without one.
    async fn abandoning(&self) -> &'static Abandon {
        match self.knobs.abandon_at {
            Some(abandon) if self.until_progress(abandon.at).await.is_ok() => abandon,
            _ => std::future::pending().await,
        }
    }

    /// After [`Knobs::abandon_at`]'s drop: signals the fake at once (no
    /// await before it), checks the held steer's answer `at_drop` (none
    /// made, or not ready, is a failure), waits for `until`, and fails if
    /// `never` was logged.
    async fn after_drop(
        &self,
        abandon: &Abandon,
        at_drop: Result<String, &str>,
    ) -> Result<(), String> {
        self.signal(1)?;
        let answer = at_drop?;
        if answer != abandon.answer {
            return Err(format!(
                "the held steer answered {answer:?} at the drop, not {:?}",
                abandon.answer
            ));
        }
        self.until_progress(abandon.until).await?;
        let log = fs::read_to_string(self.pure.case_file("progress")).unwrap_or_default();
        if log.lines().any(|line| line == abandon.never) {
            return Err(format!(
                "the fake logged {:?} after the turn was dropped",
                abandon.never
            ));
        }
        Ok(())
    }

    /// Records settled turn `index`'s decode fence and keeps its activity.
    fn settle_fence(&self, index: usize, activity: &TurnActivity) {
        let fence = (activity.decoded(), activity.delivered());
        self.pure.fences.borrow_mut().insert(index, fence);
        self.settled.borrow_mut().insert(index, activity.clone());
    }

    /// The turn's stop and force channels: a turn starting at `now` finds
    /// them set with [`Knobs::stop_before`] and [`Knobs::force_before`].
    #[expect(
        clippy::type_complexity,
        reason = "the two channel pairs a turn's controls are made of"
    )]
    fn ordered_before(
        &self,
        now: tokio::time::Instant,
    ) -> (
        (
            watch::Sender<Option<StopOrder>>,
            watch::Receiver<Option<StopOrder>>,
        ),
        (
            watch::Sender<Option<tokio::time::Instant>>,
            watch::Receiver<Option<tokio::time::Instant>>,
        ),
    ) {
        let stop = self.knobs.stop_before.then(|| StopOrder {
            cause: StopCause::Cancel,
            requested_at: "2026-01-01T00:00:00.000Z".to_owned(),
            attached: now,
            force_at: Deadline::at(now + STOP_FORCE),
            close_by: Deadline::at(now + STOP_FORCE + CLOSE_BY),
        });
        (
            watch::channel(stop),
            watch::channel(self.knobs.force_before.then_some(now)),
        )
    }

    /// Sets the daemon force at [`Knobs::force_on`]'s progress line, and
    /// orders a cancel (or the force) at [`Knobs::stop_after`], unless the
    /// turn ended first.
    async fn timed(
        &self,
        force: &watch::Sender<Option<tokio::time::Instant>>,
        stop: &watch::Sender<Option<StopOrder>>,
        mut ended: watch::Receiver<bool>,
    ) {
        let forcing = async {
            let Some(line) = self.knobs.force_on else {
                return;
            };
            if let Some(hit) = line.strip_prefix("scan ") {
                // Without the failpoint controller nothing is held, so
                // nothing is forced.
                #[cfg(feature = "test-failpoints")]
                self.force_in_scan(hit, force).await;
                #[cfg(not(feature = "test-failpoints"))]
                let _ = hit;
            } else if self.until_progress(line).await.is_ok() {
                force.send_replace(Some(tokio::time::Instant::now()));
            }
        };
        let stopping = async {
            if let Some(after) = self.knobs.stop_after {
                tokio::time::sleep(after).await;
                let now = tokio::time::Instant::now();
                if self.knobs.force_not_stop {
                    force.send_replace(Some(now));
                    return;
                }
                stop.send_replace(Some(StopOrder {
                    cause: StopCause::Cancel,
                    requested_at: "2026-01-01T00:00:00.000Z".to_owned(),
                    attached: now,
                    force_at: Deadline::at(now + STOP_FORCE),
                    close_by: Deadline::at(now + STOP_FORCE + CLOSE_BY),
                }));
            }
        };
        tokio::select! {
            ((), ()) = async { tokio::join!(forcing, stopping) } => {}
            _ = ended.wait_for(|ended| *ended) => {}
        }
    }

    /// [`Knobs::force_on`]'s `scan <hit>`: once Route acknowledges holding
    /// the leftover scan's occurrence `hit`, sets the force and releases
    /// the scan.
    #[cfg(feature = "test-failpoints")]
    async fn force_in_scan(&self, hit: &str, force: &watch::Sender<Option<tokio::time::Instant>>) {
        if let Some((points, _)) = via_store::failpoint::activation()
            && until_file(&points.join(format!("routes.leftovers.scan.{hit}.ack"))).await
        {
            force.send_replace(Some(tokio::time::Instant::now()));
            // A release that cannot be written leaves the scan held: the
            // case then fails at its own bound.
            let _ = fs::write(
                points.join(format!("routes.leftovers.scan.{hit}.release")),
                b"",
            );
        }
    }

    /// Resolves once Core may take the turn's observations: at once, or
    /// after [`Knobs::hold_for`], then with [`Knobs::hold_until_read`] once
    /// the fake read that line.
    async fn consumer_hold(&self) -> Result<(), String> {
        if let Some(hold) = self.knobs.hold_for {
            tokio::time::sleep(hold).await;
        }
        if let Some(read) = self.knobs.hold_until_read {
            self.until_progress(&format!("read {read} launch 1"))
                .await?;
        }
        Ok(())
    }

    /// Closes `session` as Core does, draining its channel beside the
    /// close (X0 item 8.2, K1): what its driver delivers once no turn runs
    /// is an earlier turn's late observation, kept in [`Pure::late`]
    /// (x.3.2 X3 fix r3 #3).
    async fn close_draining(
        &self,
        session: &Session,
        mode: CloseMode,
        deadline: Deadline,
    ) -> CloseReport {
        let mut receiver = session.receiver.borrow_mut().take();
        let closing = session.driver.close(mode, deadline);
        tokio::pin!(closing);
        let report = loop {
            let Some(channel) = receiver.as_mut() else {
                break closing.await;
            };
            tokio::select! {
                report = &mut closing => break report,
                Some(admitted) = channel.recv() => self.observe_late(session, &admitted.item),
            }
        };
        if let Some(channel) = receiver.as_mut() {
            while let Ok(admitted) = channel.try_recv() {
                self.observe_late(session, &admitted.item);
            }
        }
        *session.receiver.borrow_mut() = receiver;
        report
    }

    /// An observation delivered while no turn runs: one naming a vendor
    /// turn of the session is that turn's late observation.
    fn observe_late(&self, session: &Session, item: &ObservationItem) {
        let earlier = item.vendor_turn.as_ref().and_then(|named| {
            let turns = session.vendor_turns.borrow();
            turns
                .iter()
                .find(|(known, _)| known.as_str() == named.as_str())
                .map(|(_, at)| *at)
        });
        if let Some(earlier) = earlier {
            let shaped = self.shape(&item.observation);
            self.pure.late.borrow_mut().push((earlier, shaped));
        }
    }

    /// Takes one observation: its checker shape, and the turn's events.
    /// One naming the vendor turn an earlier turn of the session accepted
    /// is that turn's late observation, as Core attributes it (C1 §6.1
    /// AD4): kept in [`Pure::late`], not the turn's.
    fn observe(
        &self,
        item: &ObservationItem,
        (session, index): (&Session, usize),
        seen: &watch::Sender<Seen>,
        observed: &Rc<RefCell<Vec<Value>>>,
    ) {
        let observation = &item.observation;
        let named = item
            .vendor_turn
            .as_ref()
            .map(|turn| turn.as_str().to_owned());
        if let (Observation::Accepted(_), Some(named)) = (observation, &named) {
            session
                .vendor_turns
                .borrow_mut()
                .push((named.clone(), index));
        } else if let Some(earlier) = named
            .and_then(|named| {
                let turns = session.vendor_turns.borrow();
                turns
                    .iter()
                    .find(|(known, _)| *known == named)
                    .map(|(_, at)| *at)
            })
            .filter(|earlier| *earlier != index)
        {
            let shaped = self.shape(observation);
            self.pure.late.borrow_mut().push((earlier, shaped));
            return;
        }
        seen.send_modify(|seen| match observation {
            Observation::Accepted(_) => {
                seen.accepted = true;
                seen.handshake = true;
            }
            Observation::IdentityConfirmed(_) => seen.handshake = true,
            Observation::Progress(marks) => seen.tool_started |= !marks.tools_started.is_empty(),
            Observation::FinalText(_)
            | Observation::ActionDenied(_)
            | Observation::RequestDeclined(_)
            | Observation::SteerDelivered { .. }
            | Observation::Warning(_)
            | Observation::VendorClosed(_)
            | Observation::ResumeMismatch { .. }
            | Observation::LateTerminal(_) => {}
        });
        let shaped = self.shape(observation);
        observed.borrow_mut().push(shaped);
    }

    /// The checker's shape of an observation (its module docs).
    fn shape(&self, observation: &Observation) -> Value {
        let mut ordinals = self.ordinals.borrow_mut();
        match observation {
            Observation::IdentityConfirmed(identity) => {
                let ids = &mut ordinals.0;
                let generation = ordinal(ids, &identity.connection_id);
                json!({"kind": "session.vendor_identity_confirmed",
                    "vendor_session_id": identity.vendor_session_id, "generation": generation,
                    "transcript": identity.transcript.as_ref().map(|path| path.display().to_string())})
            }
            Observation::Accepted(acceptance) => {
                let tokens = &mut ordinals.1;
                let token = acceptance.correlation.get();
                let correlation = if let Some(at) = tokens.iter().position(|seen| *seen == token) {
                    at + 1
                } else {
                    tokens.push(token);
                    tokens.len()
                };
                json!({"kind": "turn.accepted", "correlation": correlation,
                    "vendor_turn_id": acceptance.vendor_turn_id.as_ref().map(VendorTurnId::as_str)})
            }
            Observation::Progress(marks) => json!({"kind": "progress",
                "model": marks.model,
                "tools_started": marks.tools_started.iter()
                    .map(|(id, name)| json!([id, name])).collect::<Vec<_>>(),
                "tools_ended": marks.tools_ended,
                "usage": marks.usage.as_ref().map(usage_sample)}),
            Observation::FinalText(text) => json!({"kind": "final_text", "text": text}),
            Observation::ActionDenied(denial) => json!({"kind": "action.denied",
                "denial_kind": denial_kind(denial.kind), "target": denial.target,
                "reason": denial.reason}),
            Observation::RequestDeclined(decline) => json!({"kind": "vendor.request_declined",
                "vendor_method": decline.vendor_method, "summary": decline.summary,
                "blocking": decline.blocking}),
            Observation::SteerDelivered { delivery, token } => json!({"kind": "steer.delivered",
                "delivery": delivery_name(delivery), "token": token.get()}),
            Observation::Warning(warning) => json!({"kind": "warning", "code": warning.code}),
            Observation::VendorClosed(reason) => {
                json!({"kind": "session.vendor_closed", "reason": reason})
            }
            Observation::ResumeMismatch {
                requested,
                returned,
            } => json!({"kind": "resume.mismatch", "requested": requested, "returned": returned}),
            Observation::LateTerminal(_) => json!({"kind": "turn.late_terminal"}),
        }
    }

    /// A stated cancel (`interrupt`) ordered at `now`, its `force_at`
    /// `grace_ms` later (else [`STOP_FORCE`]); the wall is the turn's own.
    /// A `force_close` then closes the session by force, shortening it.
    async fn cancel(
        &self,
        order: &Value,
        now: tokio::time::Instant,
        (session, stop_order): (&Session, &watch::Sender<Option<StopOrder>>),
    ) {
        let grace = order["grace_ms"]
            .as_u64()
            .map_or(STOP_FORCE, Duration::from_millis);
        let stop = |now| StopOrder {
            cause: StopCause::Cancel,
            requested_at: "2026-01-01T00:00:00.000Z".to_owned(),
            attached: now,
            force_at: Deadline::at(now + grace),
            close_by: Deadline::at(now + grace + CLOSE_BY),
        };
        stop_order.send_replace(Some(stop(now)));
        if self.knobs.repeat_stop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_order.send_replace(Some(stop(tokio::time::Instant::now())));
        }
        if let Some(close) = order.get("force_close").filter(|close| !close.is_null()) {
            let after = close["after_ms"].as_u64().unwrap_or_default();
            tokio::time::sleep(Duration::from_millis(after)).await;
            let ms = close["deadline_ms"].as_u64().unwrap_or(1);
            let deadline = Deadline::at(tokio::time::Instant::now() + Duration::from_millis(ms));
            let _report = session.driver.close(CloseMode::Force, deadline).await;
        }
    }

    /// Makes steer attempt `index` once `after` (a turn event, whose
    /// wait is `event`, or `progress:<line>`) came and Route read the
    /// attempt's `decoded` messages, if it states them, and names its
    /// answer: `never_attempted` if either never came.
    async fn steer_after(
        &self,
        (after, event): (&str, impl Future<Output = bool>),
        activity: &TurnActivity,
        (session, number, index, attempt): (&Session, TurnNumber, usize, &Value),
    ) -> String {
        let seen = match after.strip_prefix("progress:") {
            Some(line) => self.until_progress(line).await.is_ok(),
            None => event.await,
        };
        let decoded = match attempt["decoded"].as_u64() {
            Some(count) if seen => until_decoded(activity, count).await,
            _ => seen,
        };
        if decoded {
            steer_once(session, number, index, attempt).await
        } else {
            "never_attempted".to_owned()
        }
    }

    /// The turn's `stop`, `steer` attempts and `gates`, each at its event;
    /// one whose event never comes before the turn ended does nothing (a
    /// steer's result is then `never_attempted`; a gate takes no snapshot).
    async fn side(
        &self,
        turn: &Value,
        (session, number, activity, wall): (
            &Session,
            TurnNumber,
            &TurnActivity,
            tokio::time::Instant,
        ),
        (seen, ended): (&watch::Sender<Seen>, watch::Receiver<bool>),
        (stop_order, observed): (&watch::Sender<Option<StopOrder>>, &Rc<RefCell<Vec<Value>>>),
    ) -> (Vec<String>, Result<Vec<TurnOutcome>, String>) {
        let at_event = |event: String| {
            let mut seen = seen.subscribe();
            let mut ended = ended.clone();
            async move {
                let found = tokio::select! {
                    biased;
                    found = seen.wait_for(|seen| seen.has(&event)) => found.is_ok(),
                    _ = ended.wait_for(|ended| *ended) => false,
                };
                found || seen.borrow().has(&event)
            }
        };
        let stopping = async {
            if self.knobs.order_noticed_late || self.knobs.order_after_wall.is_some() {
                return self.late_order(wall, stop_order).await;
            }
            let Some(order) = turn.get("stop").filter(|stop| !stop.is_null()) else {
                return Ok(());
            };
            let after = order["after"].as_str().unwrap_or_default().to_owned();
            if let Some(at_ms) = order["at_ms"].as_u64() {
                let start = wall.checked_sub(bounds(turn).0).unwrap_or(wall);
                tokio::time::sleep_until(start + Duration::from_millis(at_ms)).await;
            } else if !at_event(after.clone()).await {
                return Ok(());
            }
            let now = tokio::time::Instant::now();
            if order["kind"].as_str() == Some("wall") {
                return before_wall(now, wall, &after);
            }
            if order["kind"].as_str() == Some("close") {
                let within = order["deadline_ms"]
                    .as_u64()
                    .map_or(CLOSE_DEADLINE, Duration::from_millis);
                let deadline = Deadline::at(now + within);
                let _report = session.driver.close(CloseMode::Graceful, deadline).await;
            } else {
                self.cancel(order, now, (session, stop_order)).await;
            }
            Ok(())
        };
        // Each attempt is made at its event, once the attempt before it
        // was answered; one with `overlap` is made at its event without
        // waiting for that answer, so its request is outstanding with the
        // earlier ones (polled in order, each is admitted in order). Token
        // `n` is the `n`th attempt's.
        let steering = async {
            let attempts: Vec<&Value> = turn["steer"].as_array().into_iter().flatten().collect();
            let results: RefCell<Vec<Option<String>>> = RefCell::new(vec![None; attempts.len()]);
            let mut group: Vec<Pin<Box<dyn Future<Output = ()> + '_>>> = Vec::new();
            for (index, attempt) in attempts.iter().copied().enumerate() {
                if !attempt["overlap"].as_bool().unwrap_or(false) {
                    join_in_order(std::mem::take(&mut group)).await;
                }
                let after = attempt["after"].as_str().unwrap_or_default().to_owned();
                let event = at_event(after.clone());
                let results = &results;
                group.push(Box::pin(async move {
                    let result = self
                        .steer_after((&after, event), activity, (session, number, index, attempt))
                        .await;
                    results.borrow_mut()[index] = Some(result);
                }));
            }
            join_in_order(group).await;
            results
                .into_inner()
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };
        let gating = async {
            let mut snapshots = Vec::new();
            for gate in turn["gates"].as_array().into_iter().flatten() {
                let step = gate["step"].as_u64().unwrap_or_default();
                let launch = gate["lifetime"].as_u64().unwrap_or(1);
                let mut ended = ended.clone();
                let at = format!("at {step} launch {launch}");
                let reached = tokio::select! {
                    reached = self.until_progress(&at) => reached,
                    _ = ended.wait_for(|ended| *ended) => break,
                };
                reached?;
                if let Some(through) = gate["delivered"].as_u64() {
                    until_delivered(activity, through).await?;
                }
                self.quiet(observed).await;
                if let Some(ms) = gate["advance_ms"].as_u64() {
                    tokio::time::sleep(Duration::from_millis(ms)).await;
                }
                let sample = (activity.decoded(), activity.delivered());
                self.pure.gate_fences.borrow_mut().push(sample);
                snapshots.push(snapshot(&observed.borrow(), &session.plan));
                self.change_at_gate(step)?;
                self.signal(launch)?;
                self.until_progress(&format!("signalled {step} launch {launch}"))
                    .await?;
            }
            Ok(snapshots)
        };
        let (stopped, steer, gates) = tokio::join!(stopping, steering, gating);
        (steer, stopped.and(gates))
    }

    /// [`Knobs::order_noticed_late`] and [`Knobs::order_after_wall`]: a
    /// cancel capped at `wall`, as Core publishes it, dated inside its
    /// publication (x.3.2 X4 I11), at the instant the knob orders against
    /// the wall.
    async fn late_order(
        &self,
        wall: tokio::time::Instant,
        stop: &watch::Sender<Option<StopOrder>>,
    ) -> Result<(), String> {
        let after = self.knobs.order_after_wall;
        match after {
            None => paused(ORDERED).await?,
            Some(line) => self.until_progress(line).await?,
        }
        stop.send_modify(|order| {
            let now = tokio::time::Instant::now();
            *order = Some(StopOrder {
                cause: StopCause::Cancel,
                requested_at: "2026-01-01T00:00:00.000Z".to_owned(),
                attached: now,
                force_at: Deadline::at((now + STOP_FORCE).min(wall)),
                close_by: Deadline::at((now + STOP_FORCE).min(wall) + CLOSE_BY),
            });
        });
        let attached = stop
            .borrow()
            .as_ref()
            .map(|order| order.attached)
            .ok_or("no order")?;
        if after.is_none() {
            if attached >= wall {
                return Err("the order was not attached before the wall".to_owned());
            }
            tokio::time::sleep_until(wall).await;
            drop(Release(ORDERED));
            Ok(())
        } else {
            if attached < wall {
                return Err("the order was attached before the wall".to_owned());
            }
            self.signal(1)
        }
    }

    /// Waits until no observation arrived for [`QUIET`], within
    /// [`FIXTURE_WAIT`].
    async fn quiet(&self, observed: &Rc<RefCell<Vec<Value>>>) {
        let started = tokio::time::Instant::now();
        let mut count = observed.borrow().len();
        loop {
            tokio::time::sleep(QUIET).await;
            let now = observed.borrow().len();
            if now == count || started.elapsed() > FIXTURE_WAIT {
                return;
            }
            count = now;
        }
    }

    /// Waits for `line` on the fake's progress log.
    async fn until_progress(&self, line: &str) -> Result<(), String> {
        let path = self.pure.case_file("progress");
        let started = tokio::time::Instant::now();
        loop {
            if fs::read_to_string(&path).is_ok_and(|text| text.lines().any(|seen| seen == line)) {
                return Ok(());
            }
            if started.elapsed() > FIXTURE_WAIT {
                return Err(format!("the fake never logged {line:?}"));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Sends launch `launch`'s fake its gate signal.
    fn signal(&self, launch: u64) -> Result<(), String> {
        let log = fs::read_to_string(self.pure.case_file("launches"))
            .map_err(|e| format!("launch log: {e}"))?;
        let index = usize::try_from(launch).map_err(|e| e.to_string())?;
        let pid = log
            .lines()
            .nth(index.saturating_sub(1))
            .ok_or_else(|| format!("no launch {launch} to signal"))?;
        let pid = pid
            .trim()
            .parse()
            .map_err(|e| format!("launch {launch}'s pid {pid:?}: {e}"))?;
        // Only while that launch runs (`fake_signal::gate`).
        fake_signal::gate(pid, &self.pure.fake_link())
    }

    /// The replay's own verdict on launch `launch`, which turn `turn` of
    /// `session` made: the fixture's (or the lifetime's) end, from the
    /// turn's exit and its `stderr.log`.
    fn judge_launch(
        &self,
        launch: u64,
        session: &Session,
        turn: TurnNumber,
        end: &TurnEnd,
    ) -> Result<(), String> {
        let fixture = match self.replay.get("lifetimes").and_then(Value::as_array) {
            Some(lifetimes) => usize::try_from(launch)
                .ok()
                .and_then(|launch| lifetimes.get(launch.saturating_sub(1)))
                .ok_or_else(|| format!("launch {launch} has no lifetime"))?,
            None => self.replay,
        };
        let evidence = match &end.outcome {
            Ok(evidence) => evidence.clone(),
            Err(error) => error.evidence(),
        };
        let code = evidence.exit.and_then(|exit| exit.code);
        let stderr = fs::read_to_string(
            self.pure
                .evidence_dir()
                .join(session.id.as_str())
                .join(turn.get().to_string())
                .join("stderr.log"),
        )
        .unwrap_or_default();
        replay_exit(fixture, code, &stderr).map_err(|why| format!("launch {launch}: {why}"))
    }

    /// One settled turn's outcome in the checker's vocabulary.
    fn outcome(end: &TurnEnd, session: &Session, observed: &[Value]) -> TurnOutcome {
        let evidence = match &end.outcome {
            Ok(evidence) => evidence.clone(),
            Err(error) => error.evidence(),
        };
        let cleanup = cleanup_name(evidence.cleanup);
        let (rejected, error) = match &end.outcome {
            Ok(_) => (None, None),
            Err(AdapterError::Rejected { reason, .. }) => (Some(rejected_name(reason)), None),
            Err(error) => (None, error_name(error)),
        };
        let mut outcome = snapshot(observed, &session.plan);
        outcome.rejected = rejected;
        outcome.error = error;
        outcome.message = end.outcome.as_ref().err().map(ToString::to_string);
        if let Err(AdapterError::Route(failure)) = &end.outcome {
            outcome.undecoded.clone_from(&failure.undecoded);
            outcome.route_cleanup = failure.cleanup.map(|cleanup| format!("{cleanup:?}"));
        }
        outcome.terminal = end.terminal.as_ref().map(terminal);
        // As Core: the terminal's aggregate, else the end's own (C2 §5).
        outcome.usage = outcome_usage(
            observed,
            end.terminal
                .as_ref()
                .and_then(|terminal| terminal.usage.as_ref())
                .or(end.aggregate.as_ref().filter(|_| end.terminal.is_none())),
            &session.plan.capabilities.usage.tokens,
        );
        outcome.cleanup = Some(cleanup.to_owned());
        outcome.instance = end.instance.as_ref().map(|instance| {
            json!({"vendor_version": instance.vendor_version,
                "version_status": serde_json::to_value(instance.version_status)
                    .unwrap_or(Value::Null)})
        });
        outcome.exit = evidence
            .exit
            .map(|exit| json!({"code": exit.code, "signal": exit.signal}));
        outcome.journal_uncertain = evidence.journal_uncertain;
        outcome.leftovers = end.leftovers.as_ref().map(|report| {
            let processes: Vec<Value> = report
                .processes
                .iter()
                .map(|process| {
                    json!({"pid": process.pid, "comm": process.comm,
                        "started_at": process.started_at})
                })
                .collect();
            let scope = match report.scope {
                via_adapters::observation::LeftoverScope::Turn => "turn",
                via_adapters::observation::LeftoverScope::Server => "server",
            };
            json!({"scope": scope,
                "processes": processes, "total": report.total,
                "incomplete": report.incomplete})
        });
        outcome
    }

    /// Whether Host's journal holds positive group-absence evidence for
    /// the turn's own process group: every anchor the turn owns, and the
    /// one server anchor its `server_turns` link names (x.3.2 X4 K0, Q2
    /// and Q11: that specific server, never every server's), has a
    /// committed absence proof (review r1 #5: never inferred from the
    /// adapter's cleanup claim). A turn with neither (nothing launched, or
    /// a server-route turn that linked nothing) has none.
    async fn group_absent(&self, session: &SessionId, turn: TurnNumber) -> Result<bool, String> {
        let (_, journal) = self.pure.store().runtime_resources().into_wire_parts();
        let linked: Vec<String> = journal
            .server_links(vec![(session.clone(), turn)])
            .await
            .map_err(|e| format!("server links: {e:?}"))?
            .into_iter()
            .map(|link| link.anchor_id)
            .collect();
        let mut owned = Vec::new();
        let mut after = None;
        loop {
            let page = journal
                .list_anchor_records_page(after.clone(), 256)
                .await
                .map_err(|e| format!("anchor records: {e:?}"))?;
            let full = page.len() == 256;
            after = page.last().map(|record| record.intent.anchor_id.clone());
            owned.extend(
                page.into_iter()
                    .filter(|record| match &record.intent.owner {
                        via_store::ProcessOwner::Turn {
                            session_id,
                            turn: owner_turn,
                        } => session_id == session && owner_turn.get() == turn.get(),
                        // A shared server's anchor counts only when the
                        // turn's own link names it.
                        via_store::ProcessOwner::Server { .. } => {
                            linked.contains(&record.intent.anchor_id)
                        }
                    }),
            );
            if !full {
                break;
            }
        }
        Ok(!owned.is_empty()
            && owned.iter().all(|record| {
                record.absence.as_ref().is_some_and(|proof| {
                    record
                        .identity
                        .as_ref()
                        .is_none_or(|identity| identity.pgid == proof.pgid)
                })
            }))
    }

    /// Each session's health after the case.
    /// Waits until no session's driver is `open`, within [`FIXTURE_WAIT`].
    async fn until_failed(&self) {
        let started = tokio::time::Instant::now();
        while started.elapsed() < FIXTURE_WAIT
            && self
                .sessions
                .values()
                .any(|session| *session.driver.health().borrow() == DriverHealth::Open)
        {
            tokio::time::sleep(POLL).await;
        }
    }

    fn health(&self) -> BTreeMap<String, Value> {
        self.sessions
            .iter()
            .map(|(label, session)| {
                let health = session.driver.health().borrow().clone();
                let value = match health {
                    DriverHealth::Open => json!({"state": "open", "first_cause": null}),
                    DriverHealth::Closed => json!({"state": "closed", "first_cause": null}),
                    DriverHealth::Failed { first_cause } => {
                        json!({"state": "failed", "first_cause": failure_name(&first_cause)})
                    }
                };
                (label.clone(), value)
            })
            .collect()
    }

    /// Closes every server-route session whose case states no close, so
    /// its lease goes and the idle server retires (x.3.2 X3), checking each
    /// report; judges each server launch by the replay's own verdict
    /// ([`Self::judge_servers`]); then ends the sessions' owned work and
    /// the adapter set's. The case fails when that work outlives
    /// [`FIXTURE_WAIT`], or the adapter set's shutdown reports a pending,
    /// unjoined or failed task, a failure, or Host uncertainty (x.3.2 X3
    /// fix r2 #12).
    async fn shutdown(self) -> Result<(), String> {
        let mut unclean = Vec::new();
        for (label, session) in &self.sessions {
            if session.plan.server_key.is_some()
                && self.expect["sessions"][label]["close"].is_null()
            {
                let failed = matches!(
                    *session.driver.health().borrow(),
                    DriverHealth::Failed { .. }
                );
                let deadline = Deadline::at(tokio::time::Instant::now() + CLOSE_DEADLINE);
                let report = self
                    .close_draining(session, CloseMode::Graceful, deadline)
                    .await;
                // An unstated close of a healthy session must leave nothing
                // uncertain; a case whose close does states it, and a failed
                // session's uncertainty is its health's (x.3.2 X3 fix r1,
                // ruling 21).
                if !failed && report.cleanup != Cleanup::Quiescent {
                    unclean.push(format!(
                        "session {label}'s shutdown close: cleanup {}",
                        cleanup_name(report.cleanup)
                    ));
                }
            }
        }
        let judged = self.judge_servers().await;
        self.cancel.cancel();
        self.tracker.close();
        if tokio::time::timeout(FIXTURE_WAIT, self.tracker.wait())
            .await
            .is_err()
        {
            unclean.push(format!(
                "the sessions' owned tasks still ran {FIXTURE_WAIT:?} after the run ended"
            ));
        }
        let deadline = Deadline::at(tokio::time::Instant::now() + FIXTURE_WAIT);
        let report = self.pure.set.shutdown(deadline, &[]).await;
        unclean.extend(shutdown_problem(&report, self.knobs.panicked_tasks));
        judged?;
        match unclean.first() {
            Some(first) => Err(first.clone()),
            None => Ok(()),
        }
    }

    /// Each server's vendor pid, by server ID, from the Store's anchor
    /// records.
    async fn server_pids(&self) -> Result<std::collections::HashMap<String, u32>, String> {
        let (_, journal) = self.pure.store().runtime_resources().into_wire_parts();
        let mut pids = std::collections::HashMap::new();
        let mut after = None;
        loop {
            let page = journal
                .list_anchor_records_page(after, via_store::ANCHOR_PAGE_LIMIT)
                .await
                .map_err(|e| format!("anchor records: {e:?}"))?;
            let full = page.len() == via_store::ANCHOR_PAGE_LIMIT as usize;
            after = page.last().map(|record| record.intent.anchor_id.clone());
            for record in page {
                if let (via_store::ProcessOwner::Server { server_id }, Some(pid)) =
                    (&record.intent.owner, record.vendor_pid)
                {
                    pids.insert(server_id.as_str().to_owned(), pid);
                }
            }
            if !full {
                return Ok(pids);
            }
        }
    }

    /// Whether a session of the case runs on a server route.
    fn shared(&self) -> bool {
        self.sessions
            .values()
            .any(|session| session.plan.server_key.is_some())
    }

    /// Once every server launch ended (its last lease went, so its idle
    /// retirement closed stdin), each is judged by the replay's own verdict
    /// ([`replay_exit`]) from its exit and its `stderr.log`, against the
    /// lifetime its own process ran (x.3.2 X3; fix r1, ruling 21 and minor
    /// 24; fix r3 #6), in every build.
    async fn judge_servers(&self) -> Result<(), String> {
        let launches = usize::try_from(self.pure.launches()?).map_err(|e| e.to_string())?;
        if !self.shared() || launches == 0 {
            return Ok(());
        }
        let started = tokio::time::Instant::now();
        let ended = loop {
            let ended = self.pure.set.ended_servers();
            if ended.len() >= launches {
                break ended;
            }
            if started.elapsed() > FIXTURE_WAIT {
                return Err(format!(
                    "{} of {launches} server launches ended",
                    ended.len()
                ));
            }
            tokio::time::sleep(POLL).await;
        };
        let pids = self.server_pids().await?;
        let log = self.pure.launch_pids()?;
        for (server, launch, code) in &ended {
            // The lifetime the server's own process ran: its pid's line in
            // the fake's launch log (x.3.2 X3 fix r3 #6), not the
            // registry's ordinal, which concurrent starts can reorder.
            let pid = pids
                .get(server)
                .ok_or_else(|| format!("server launch {launch}: no anchor pid"))?;
            let index = log.iter().position(|logged| logged == pid).ok_or_else(|| {
                format!("server launch {launch}: pid {pid} not in the launch log")
            })?;
            let fixture = match self.replay.get("lifetimes").and_then(Value::as_array) {
                Some(lifetimes) => lifetimes
                    .get(index)
                    .ok_or_else(|| format!("launch {} has no lifetime", index + 1))?,
                None => self.replay,
            };
            let stderr = fs::read_to_string(
                self.pure
                    .evidence_dir()
                    .join("servers")
                    .join(server)
                    .join("stderr.log"),
            )
            .unwrap_or_default();
            replay_exit(fixture, *code, &stderr)
                .map_err(|why| format!("server launch {launch}: {why}"))?;
        }
        Ok(())
    }
}

/// What the adapter set's final shutdown left unsettled, if anything:
/// pending or unjoined tasks, failed tasks but the `panicked` registry
/// tasks the case injected, a failure but theirs, or an anchor or turn
/// without absence proof.
fn shutdown_problem(report: &AdapterShutdown, panicked: usize) -> Option<String> {
    let uncertain = report
        .recovery
        .iter()
        .filter(|turn| turn.cleanup != Cleanup::Quiescent || turn.forced)
        .count();
    let injected =
        (panicked > 0).then(|| format!("server registry: 0 tasks unjoined, {panicked} failed"));
    let clean = report.pending_tasks == 0
        && report.failed_tasks == panicked
        && report.uncertain_anchors == 0
        && uncertain == 0
        && report.failure == injected;
    (!clean).then(|| {
        format!(
            "adapter shutdown: {} pending and {} failed tasks, {} uncertain anchors, \
             {uncertain} uncertain turns, failure {:?}",
            report.pending_tasks, report.failed_tasks, report.uncertain_anchors, report.failure
        )
    })
}

/// C1 §4 `deadlines.idle_ms` default.
const IDLE: Duration = Duration::from_secs(600);

/// A turn's idle budget: its own, else C1's default.
fn idle_budget(turn: &Value) -> Duration {
    turn["deadlines"]["idle_ms"]
        .as_u64()
        .map_or(IDLE, Duration::from_millis)
}

/// The turn's idle deadline as Core keeps it (Task 4 design §§2.6, 5;
/// runtime §8; review r1 #5): Core's own progress rule moves it to an
/// item's decode stamp plus the budget; when it fires, the decision waits
/// for the Adapter to deliver everything Route had read by then, and the
/// items queued then are handled first. Still passed, it orders the stop
/// Core's idle expiry orders. Any other order disarms it.
struct Idle {
    at: Option<tokio::time::Instant>,
    budget: Duration,
    activity: TurnActivity,
    delivered: watch::Receiver<u64>,
    /// The decode watermark when the deadline fired.
    fence: Option<u64>,
}

impl Idle {
    fn new(origin: tokio::time::Instant, budget: Duration, activity: &TurnActivity) -> Self {
        Self {
            at: Some(origin + budget),
            budget,
            activity: activity.clone(),
            delivered: activity.watch_delivered(),
            fence: None,
        }
    }

    /// Core's `note_progress`: progress decoded before the deadline moves
    /// it.
    fn note(&mut self, item: &ObservationItem) {
        if let Some(at) = self.at.as_mut()
            && item.at < *at
            && via_core::idle_progress(&item.observation)
        {
            *at = (*at).max(item.at + self.budget);
        }
    }

    /// Resolves when the deadline fires (fencing it at the watermark then),
    /// or, once fenced, when delivery advances.
    async fn fired(&mut self) {
        if self.fence.is_some() {
            let _ = self.delivered.changed().await;
            return;
        }
        match self.at {
            Some(at) => {
                tokio::time::sleep_until(at).await;
                self.fence = Some(self.activity.decoded());
            }
            None => std::future::pending().await,
        }
    }

    /// Whether a fired deadline's fence is met; an order disarms it.
    fn reconciled(&mut self, stop: &watch::Sender<Option<StopOrder>>) -> bool {
        if stop.borrow().is_some() {
            self.at = None;
            self.fence = None;
            return false;
        }
        self.fence
            .is_some_and(|watermark| self.activity.delivered() >= watermark)
    }

    /// After the queued items: a deadline still passed orders the stop.
    fn expire(&mut self, stop: &watch::Sender<Option<StopOrder>>) {
        self.fence = None;
        let now = tokio::time::Instant::now();
        if self.at.is_some_and(|at| at <= now) {
            self.at = None;
            stop.send_replace(Some(StopOrder {
                cause: StopCause::IdleDeadline,
                requested_at: "2026-01-01T00:00:00.000Z".to_owned(),
                attached: now,
                force_at: Deadline::at(now + STOP_FORCE),
                close_by: Deadline::at(now + STOP_FORCE + CLOSE_BY),
            }));
        }
    }
}

/// A turn's wall and tool grace: its own, else the defaults.
fn bounds(turn: &Value) -> (Duration, Duration) {
    let wall = turn["deadlines"]["wall_ms"]
        .as_u64()
        .map_or(WALL, Duration::from_millis);
    let tool_grace = turn["tool_grace_ms"]
        .as_u64()
        .map_or(TOOL_GRACE, Duration::from_millis);
    (wall, tool_grace)
}

/// [`Knobs::abandon_at`]'s progress lines.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Abandon {
    /// The line at which `run_turn` is dropped.
    pub(crate) at: &'static str,
    /// The line the fake logs once it read on.
    pub(crate) until: &'static str,
    /// A line the fake must not have logged by then.
    pub(crate) never: &'static str,
    /// A steer of this text is made, and polled once, as Core takes the
    /// turn's first tool start; polled again once `run_turn` was dropped,
    /// before anything yields, it must answer [`Abandon::answer`] (review
    /// r3 #7: the drop itself decides it, not Route's task after).
    pub(crate) steer: &'static str,
    /// The held steer's answer at the drop, a C2 name.
    pub(crate) answer: &'static str,
}

/// Polls `future` once, with a waker that wakes nothing: its output if it
/// is ready now, without yielding to any other task.
fn poll_now<F: Future + ?Sized>(future: Pin<&mut F>) -> Option<F::Output> {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    match future.poll(&mut context) {
        Poll::Ready(output) => Some(output),
        Poll::Pending => None,
    }
}

/// The C2 name of a steer's answer.
fn steer_answer_name(answer: &Result<SteerDelivery, SteerError>) -> String {
    match answer {
        Ok(delivery) => delivery_name(delivery),
        Err(error) => steer_error_name(error).to_owned(),
    }
}

/// An abandoned turn's outcome ([`Knobs::abandon_on_accept`]): what was
/// observed, with no end of its own (its cleanup null).
fn abandoned(
    observed: &[Value],
    session: &Session,
    steer: Vec<String>,
    gates: Vec<TurnOutcome>,
) -> TurnOutcome {
    let mut outcome = snapshot(observed, &session.plan);
    outcome.cleanup = None;
    outcome.steer = steer;
    outcome.gates = gates;
    outcome
}

/// When a turn's reported tools last all ended, from the observations'
/// decode stamps.
#[derive(Default)]
struct Tools {
    open: BTreeSet<String>,
    all_ended: Option<tokio::time::Instant>,
}

impl Tools {
    fn track(&mut self, item: &ObservationItem) {
        let Observation::Progress(marks) = &item.observation else {
            return;
        };
        for (id, _) in &marks.tools_started {
            self.open.insert(id.clone());
        }
        let mut ended = false;
        for id in &marks.tools_ended {
            ended |= self.open.remove(id);
        }
        if ended && self.open.is_empty() {
            self.all_ended = Some(item.at);
        }
    }
}

/// How close two instants must be to count as one moment.
const SETTLE_SLACK: Duration = Duration::from_millis(100);

/// `cleanup_settles` (the checker's module docs): `at_terminal` when the
/// turn settled with its terminal, `when_tools_end` when its last tool
/// ended first, `at_p7_bound` when it settled at `min(ack + tool_grace,
/// wall)` (the acknowledgement is the interrupted terminal), else a name
/// the checker refuses.
fn settles(
    end: &TurnEnd,
    tools: &Tools,
    settled: tokio::time::Instant,
    (wall, tool_grace): (tokio::time::Instant, Duration),
) -> &'static str {
    let near = |at: tokio::time::Instant| {
        settled.saturating_duration_since(at) <= SETTLE_SLACK
            && at.saturating_duration_since(settled) <= SETTLE_SLACK
    };
    let ack = end.terminal.as_ref().map(|terminal| terminal.at);
    if ack.is_some_and(near) {
        return "at_terminal";
    }
    if tools.all_ended.is_some_and(near) {
        return "when_tools_end";
    }
    let bound = ack.map_or(wall, |ack| wall.min(ack + tool_grace));
    if near(bound) {
        "at_p7_bound"
    } else {
        "unclassified"
    }
}

/// One turn's future in the run: its result and the launches after it./// One turn's future in the run: its result and the launches after it.
type Running<'a> = Pin<Box<dyn Future<Output = Result<(Ran, u64), String>> + 'a>>;

/// Polls every future to completion, in place; outputs in input order.
async fn join_all<T>(mut futures: Vec<Pin<Box<dyn Future<Output = T> + '_>>>) -> Vec<T> {
    let mut outputs: Vec<Option<T>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    Poll::Ready(value) => *output = Some(value),
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().flatten().collect()
}

/// The label of the session a turn runs on; `main` when absent.
fn session_of(turn: &Value) -> &str {
    turn["session"].as_str().unwrap_or("main")
}

/// A typed value, or none when null or absent.
/// Core's resume intake: a later turn's `check_turn` of its values against
/// the session's frozen ones, before its receipt (C2 §2, AD18). `Some` is
/// the refusal's C2 name; a session's first turn was checked at its spawn.
fn resume_refusal(set: &AdapterSet, session: &Session, spec: &TurnSpec) -> Option<String> {
    if *session.turns.borrow() == 0 {
        return None;
    }
    let (instructions, cwd) = session.sizes;
    let params = TurnParams {
        effort: spec.effort.clone(),
        bound: spec.bound.clone(),
        output_schema: spec.output_schema.is_some(),
        instructions: instructions.is_some(),
        max_steps: spec.max_steps,
        vendor: spec.vendor.clone(),
        sizes: ParamSizes {
            instructions: instructions.unwrap_or_default(),
            output_schema: spec
                .output_schema
                .as_ref()
                .map_or(0, |schema| schema.get().len()),
            cwd,
            model: session.plan.model.resolved.len(),
            prompt_json: serde_json::to_string(&spec.prompt).map_or(0, |text| text.len()),
            ..ParamSizes::default()
        },
        inherit: Some(session.plan.inherit.requested),
        inherit_effective: Some(session.plan.inherit.effective),
        model: Some(session.plan.model.resolved.clone()),
        vendor_args: via_adapters::VendorArgs::default(),
    };
    let session_ref = SessionRef {
        harness: session.plan.harness.to_owned(),
        route: session.plan.route.to_owned(),
        adapter_version: session.plan.adapter_version.clone(),
    };
    set.check_turn(&session_ref, &params)
        .err()
        .map(|refusal| refusal_name(&refusal))
}

fn optional<T: serde::de::DeserializeOwned>(value: &Value) -> Result<Option<T>, String> {
    if value.is_null() {
        return Ok(None);
    }
    serde_json::from_value(value.clone())
        .map(Some)
        .map_err(|e| e.to_string())
}

/// `id`'s 1-based ordinal among `ids`, added when new.
fn ordinal(ids: &mut Vec<String>, id: &str) -> usize {
    if let Some(at) = ids.iter().position(|seen| seen == id) {
        at + 1
    } else {
        ids.push(id.to_owned());
        ids.len()
    }
}

/// The outcome a running turn shows: its observations, acceptance, final
/// text and warnings so far; cleanup still pending.
fn snapshot(observed: &[Value], plan: &RoutePlan) -> TurnOutcome {
    let pieces: Vec<String> = observed
        .iter()
        .filter(|observation| observation["kind"] == "final_text")
        .filter_map(|observation| observation["text"].as_str().map(str::to_owned))
        .collect();
    let mut warnings: Vec<String> = plan
        .warnings
        .iter()
        .map(|warning| warning.code.to_owned())
        .collect();
    warnings.extend(
        observed
            .iter()
            .filter(|observation| observation["kind"] == "warning")
            .filter_map(|observation| observation["code"].as_str().map(str::to_owned)),
    );
    TurnOutcome {
        accepted: observed
            .iter()
            .any(|observation| observation["kind"] == "turn.accepted"),
        final_text: (!pieces.is_empty()).then_some(pieces),
        cleanup: Some("pending".to_owned()),
        warnings,
        observations: observed.to_vec(),
        ..TurnOutcome::default()
    }
}

/// C2 `RouteFailure`'s stop facts, on a turn with a stop order: Core's
/// acknowledgement (a qualified interrupted terminal, or the route's own),
/// Host's force evidence and the shared-server fact.
fn stop_facts(turn: &Value, end: &TurnEnd) -> Option<Value> {
    turn.get("stop").filter(|stop| !stop.is_null())?;
    let interrupted = end
        .terminal
        .as_ref()
        .is_some_and(|terminal| terminal.status == VendorTerminalStatus::Interrupted);
    Some(match &end.outcome {
        Err(AdapterError::Route(failure)) => json!({
            "acknowledged": failure.acknowledged,
            "forced": failure.forced,
            "shared": failure.shared,
        }),
        Ok(_) | Err(_) => json!({"acknowledged": interrupted, "forced": false, "shared": false}),
    })
}

/// The checker's shape of a vendor terminal.
fn terminal(terminal: &VendorTerminal) -> Value {
    let raw = |raw: Option<&serde_json::value::RawValue>| {
        raw.and_then(|raw| serde_json::from_str::<Value>(raw.get()).ok())
    };
    json!({
        "status": match terminal.status {
            VendorTerminalStatus::Completed => "completed",
            VendorTerminalStatus::Interrupted => "interrupted",
            VendorTerminalStatus::Failed => "failed",
        },
        "stop_reason": stop_reason(terminal.stop_reason),
        "vendor_stop_reason": terminal.vendor_stop_reason,
        "vendor_code": terminal.vendor_code,
        "class_hint": terminal.class_hint.map(class_hint),
        "detail": terminal.detail,
        "structured_output": raw(terminal.structured_output.as_deref()),
        "structured_output_invalid": terminal.structured_output_unparsed.map(UnparsedOutput::reason),
        "steps": terminal.steps,
        "cost": match &terminal.cost {
            Some(cost) => json!({"usd": number(cost.usd), "scope": cost.scope,
                "provenance": match cost.provenance {
                    via_adapters::CostProvenance::Reported => "reported",
                    via_adapters::CostProvenance::Estimated => "estimated",
                }}),
            None => json!({"usd": null, "provenance": "unavailable"}),
        },
        "vendor": raw(terminal.vendor.as_deref()),
    })
}

/// A JSON number as an envelope writes it: a whole value as an integer.
fn number(value: f64) -> Value {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "only a whole value inside i64's exact range is converted"
    )]
    let whole = value as i64;
    #[expect(clippy::cast_precision_loss, reason = "compared back to the original")]
    #[expect(clippy::float_cmp, reason = "an exact round trip is the test")]
    let exact = whole as f64 == value && value.abs() < 9.0e15;
    if exact { json!(whole) } else { json!(value) }
}

/// The turn's usage as Core's envelope reports it, through Core's own
/// ledger (`via_core::turn_usage`, C2 §5 AD6) on every route: the terminal
/// aggregate when there is one, else the progress samples in order; `from`
/// says which. `None` with neither.
fn outcome_usage(
    observed: &[Value],
    aggregate: Option<&via_adapters::UsageSample>,
    scope: &str,
) -> Option<Value> {
    let samples: Vec<via_adapters::UsageSample> = observed
        .iter()
        .filter(|observation| observation["kind"] == "progress")
        .map(|observation| &observation["usage"])
        .filter(|usage| !usage.is_null())
        .map(sample_of)
        .collect();
    let mut usage = via_core::turn_usage(&samples, aggregate, scope)?;
    usage["from"] = json!(if aggregate.is_some() {
        "terminal"
    } else {
        "samples"
    });
    Some(usage)
}

/// The C2 `UsageSample` a progress observation reported, read back from
/// [`usage_sample`]'s form.
fn sample_of(usage: &Value) -> via_adapters::UsageSample {
    via_adapters::UsageSample {
        key: usage["key"].as_str().map(str::to_owned),
        input: usage["input"].as_u64(),
        cached_input: usage["cached_input"].as_u64(),
        output: usage["output"].as_u64(),
        reasoning_output: usage["reasoning_output"].as_u64(),
        total: usage["total"].as_u64(),
        interval_unverified: usage["interval_unverified"] == true,
    }
}

/// A progress sample in C2 `UsageSample`'s names, as the checker states it.
fn usage_sample(sample: &via_adapters::UsageSample) -> Value {
    json!({
        "key": sample.key,
        "input": sample.input,
        "cached_input": sample.cached_input,
        "output": sample.output,
        "reasoning_output": sample.reasoning_output,
        "total": sample.total,
        "interval_unverified": sample.interval_unverified,
    })
}

fn stop_reason(reason: StopReason) -> &'static str {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxSteps => "max_steps",
        StopReason::Budget => "budget",
        StopReason::Refusal => "refusal",
        StopReason::Interrupted => "interrupted",
        StopReason::Error => "error",
        StopReason::Other => "other",
    }
}

fn class_hint(hint: ClassHint) -> &'static str {
    match hint {
        ClassHint::Auth => "auth",
        ClassHint::RateLimit => "rate_limit",
        ClassHint::ContextExceeded => "context_exceeded",
        ClassHint::BudgetExceeded => "budget_exceeded",
        ClassHint::VendorError => "vendor_error",
        ClassHint::Protocol => "protocol",
        ClassHint::ResumeMismatch => "resume_mismatch",
    }
}

fn denial_kind(kind: DenialKind) -> &'static str {
    match kind {
        DenialKind::FileWrite => "file_write",
        DenialKind::Command => "command",
        DenialKind::Network => "network",
        DenialKind::Other => "other",
    }
}

/// Waits until the Adapter delivered every message through decode
/// position `through`, within [`FIXTURE_WAIT`]: Route handled each of them
/// first.
async fn until_delivered(activity: &TurnActivity, through: u64) -> Result<(), String> {
    let by = tokio::time::Instant::now() + FIXTURE_WAIT;
    while activity.delivered() < through {
        if tokio::time::Instant::now() > by {
            return Err(format!("the Adapter never delivered through {through}"));
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(())
}

/// Whether Route read `count` messages of the turn within
/// [`FIXTURE_WAIT`] (its decode watermark, whatever Core took).
async fn until_decoded(activity: &TurnActivity, count: u64) -> bool {
    let by = tokio::time::Instant::now() + FIXTURE_WAIT;
    while activity.decoded() < count {
        if tokio::time::Instant::now() > by {
            return false;
        }
        tokio::time::sleep(POLL).await;
    }
    true
}

/// Makes steer attempt `index` (token `index + 1`) for turn `number`, or
/// the attempt's own `turn` (a steer selected for an earlier turn), and
/// names its answer.
async fn steer_once(
    session: &Session,
    number: TurnNumber,
    index: usize,
    attempt: &Value,
) -> String {
    let input = SteerInput {
        turn: attempt["turn"]
            .as_u64()
            .and_then(|turn| u32::try_from(turn).ok())
            .and_then(|turn| TurnNumber::try_from(turn).ok())
            .unwrap_or(number),
        token: SteerToken::new(u64::try_from(index).unwrap_or(u64::MAX) + 1),
        text: attempt["text"].as_str().unwrap_or_default().to_owned(),
        expected_vendor_turn: attempt["expected_vendor_turn"]
            .as_str()
            .and_then(|id| VendorTurnId::try_from(id.to_owned()).ok()),
    };
    match session.driver.steer(input).await {
        Ok(delivery) => delivery_name(&delivery),
        Err(error) => steer_error_name(&error).to_owned(),
    }
}

/// Polls `futures` in order until every one completed, each first in
/// its order on every wake: steer attempts made together are admitted in
/// their order.
async fn join_in_order<'a>(mut futures: Vec<Pin<Box<dyn Future<Output = ()> + 'a>>>) {
    let mut done = vec![false; futures.len()];
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (future, done) in futures.iter_mut().zip(done.iter_mut()) {
            if !*done {
                *done = future.as_mut().poll(cx).is_ready();
                pending |= !*done;
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(())
        }
    })
    .await;
}

fn delivery_name(delivery: &SteerDelivery) -> String {
    match delivery {
        SteerDelivery::Injected => "injected".to_owned(),
        SteerDelivery::Partial(semantics) => semantics.to_string(),
    }
}

fn steer_error_name(error: &SteerError) -> &'static str {
    match error {
        SteerError::Unsupported => "unsupported_verb",
        SteerError::NoActiveTurn => "no_active_turn",
        SteerError::TurnMismatch => "turn_mismatch",
        SteerError::OverCapacity => "over_capacity",
        SteerError::NotSteerable => "not_steerable",
        SteerError::NotDelivered => "not_delivered",
        SteerError::NotRecorded { .. } => "not_recorded",
    }
}

fn cleanup_name(cleanup: Cleanup) -> &'static str {
    match cleanup {
        Cleanup::Quiescent => "quiescent",
        Cleanup::Uncertain => "uncertain",
        Cleanup::Pending => "pending",
    }
}

/// C2 `StartRejected` as `rejected` states it.
fn rejected_name(reason: &StartRejected) -> String {
    match reason {
        StartRejected::BoundUnsupported(_) => "bound_unsupported".to_owned(),
        StartRejected::InvalidParam { field } => format!("invalid_param:{field}"),
        StartRejected::VendorError(..) => "vendor_error".to_owned(),
        StartRejected::SessionGone => "session_gone".to_owned(),
        StartRejected::Protocol(_) => "protocol".to_owned(),
        StartRejected::UncertainPredecessor => "uncertain_predecessor".to_owned(),
        StartRejected::SettingsMismatch { .. } => "settings_mismatch".to_owned(),
    }
}

/// C2 `AdapterError` as `error` states it; a stop order's honoured stop
/// is no error (its facts are `stop_facts`).
fn error_name(error: &AdapterError) -> Option<String> {
    let name = match error {
        AdapterError::Route(failure) => {
            if matches!(failure.cause, RouteError::Stopped { .. }) {
                return None;
            }
            route_cause(&failure.cause)
        }
        AdapterError::ResumeMismatch { .. } => "resume_mismatch",
        AdapterError::Rejected { .. } => return None,
        // Not C2 kinds a conforming case states: named so a check fails.
        AdapterError::Unavailable => "adapter_unavailable",
        AdapterError::TaskFailed => "adapter_task_failed",
        AdapterError::Open(_) => "adapter_open_failed",
    };
    Some(name.to_owned())
}

fn route_cause(cause: &RouteError) -> &'static str {
    match cause {
        RouteError::Protocol { .. } => "protocol",
        RouteError::HandshakeRefused { .. } => "handshake_refused",
        RouteError::TransportLost { .. } => "transport_lost",
        RouteError::ProcessExited { .. } => "process_exit",
        RouteError::Overflow { .. } => "overflow",
        RouteError::Store { .. } => "store",
        RouteError::Stopped { .. } => "stopped",
        RouteError::Deadline { .. } => "deadline",
        RouteError::ForceStopped { .. } => "force_stop",
        RouteError::ServerLost { .. } => "server_lost",
        RouteError::InvalidParam { .. } => "invalid_param",
        RouteError::ResumeMismatch { .. } => "resume_mismatch",
    }
}

/// C2 `DriverFailure` as `health.first_cause` states it.
fn failure_name(failure: &DriverFailure) -> &'static str {
    match failure {
        DriverFailure::Route(cause) => route_cause(cause),
        DriverFailure::ObservationOverflow => "overflow",
        DriverFailure::OwnedTask => "owned_task",
        DriverFailure::TurnAbandoned => "turn_abandoned",
        DriverFailure::ServerLost => "server_lost",
        DriverFailure::ResumeMismatch => "resume_mismatch",
        DriverFailure::RetirementUncertain => "retirement_uncertain",
    }
}

impl Pure {
    /// `<case dir>/<name>.<suffix>`: the fake's launch or progress log.
    pub(crate) fn case_file(&self, suffix: &str) -> PathBuf {
        self.case_dir.path().join(format!("{}.{suffix}", self.name))
    }

    /// The fake's link, its launches' first argument.
    pub(crate) fn fake_link(&self) -> PathBuf {
        self.case_dir.path().join(&self.name)
    }

    /// The Store's evidence folders (runtime §4).
    fn evidence_dir(&self) -> PathBuf {
        self.state.path().join("state").join("evidence")
    }

    /// The Store the adapter set runs on.
    fn store(&self) -> &via_store::Store {
        &self.store
    }
}

/// The marker failpoint `point`'s first occurrence publishes, of `kind`
/// (`ack` or `release`), in the active controller's folder.
fn marker(point: &str, kind: &str) -> Result<PathBuf, String> {
    let (dir, _) = via_store::failpoint::activation()
        .ok_or_else(|| format!("failpoint {point} is not armed"))?;
    Ok(dir.join(format!("{point}.1.{kind}")))
}

/// Resolves once failpoint `point` paused its first occurrence: its
/// acknowledgement is published before it pauses, within [`FIXTURE_WAIT`].
async fn paused(point: &str) -> Result<(), String> {
    let ack = marker(point, "ack")?;
    let published = async {
        while fs::symlink_metadata(&ack).is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(FIXTURE_WAIT, published)
        .await
        .map_err(|_| format!("failpoint {point} never paused"))
}

/// Releases failpoint `point`'s first occurrence when dropped.
struct Release(&'static str);

impl Drop for Release {
    fn drop(&mut self) {
        if let Ok(release) = marker(self.0, "release") {
            let _ = fs::write(release, b"");
        }
    }
}

/// Slice A critical #3 (C1 §5 `cost.provenance`): the runner reports the
/// adapter's own cost provenance, never a fixed one.
#[test]
fn runner_reports_the_adapters_cost_provenance() {
    for (provenance, word) in [
        (via_adapters::CostProvenance::Reported, "reported"),
        (via_adapters::CostProvenance::Estimated, "estimated"),
    ] {
        let vendor = VendorTerminal {
            at: tokio::time::Instant::now(),
            status: VendorTerminalStatus::Completed,
            stop_reason: StopReason::EndTurn,
            vendor_stop_reason: "stop".to_owned(),
            vendor_code: None,
            class_hint: None,
            detail: None,
            structured_output: None,
            structured_output_unparsed: None,
            steps: None,
            usage: None,
            cost: Some(via_adapters::CostReport {
                usd: 0.5,
                scope: "turn".to_owned(),
                provenance,
            }),
            vendor: None,
        };
        assert_eq!(
            terminal(&vendor)["cost"],
            json!({"usd": 0.5, "scope": "turn", "provenance": word})
        );
    }
}

/// Slice A critical #4 (C2 §5 AD6, as Core's ledger figures it): a keyed
/// sample replaces the key's earlier one, a keyless one adds, and one
/// unverified sample makes the scope `vendor_interval`; so does an
/// unverified terminal aggregate.
#[test]
fn runner_usage_follows_the_ledger_rules() {
    let sample = |key: Option<&str>, total: u64, interval_unverified: bool| {
        json!({"kind": "progress", "usage": usage_sample(&via_adapters::UsageSample {
            key: key.map(str::to_owned),
            input: Some(total),
            total: Some(total),
            interval_unverified,
            ..via_adapters::UsageSample::default()
        })})
    };
    let mut observed = vec![
        sample(Some("a"), 10, false),
        sample(None, 5, false),
        sample(Some("a"), 20, false),
        json!({"kind": "final_text", "text": "t"}),
    ];
    let usage = outcome_usage(&observed, None, "turn").unwrap();
    assert_eq!(
        (
            &usage["total_tokens"],
            &usage["input_tokens"],
            &usage["scope"]
        ),
        (&json!(25), &json!(25), &json!("turn")),
        "{usage}"
    );
    assert!(usage["cached_input_tokens"].is_null(), "{usage}");
    observed.push(sample(Some("b"), 1, true));
    observed.push(sample(Some("b"), 2, false));
    let usage = outcome_usage(&observed, None, "turn").unwrap();
    assert_eq!(
        (&usage["total_tokens"], &usage["scope"]),
        (&json!(27), &json!("vendor_interval")),
        "sticky once seen: {usage}"
    );
    assert_eq!(outcome_usage(&observed[3..4], None, "turn"), None);

    let aggregate = |interval_unverified| via_adapters::UsageSample {
        total: Some(9),
        interval_unverified,
        ..via_adapters::UsageSample::default()
    };
    let usage = outcome_usage(&[], Some(&aggregate(false)), "turn").unwrap();
    assert_eq!(
        (&usage["from"], &usage["scope"], &usage["total_tokens"]),
        (&json!("terminal"), &json!("turn"), &json!(9))
    );
    assert_eq!(
        outcome_usage(&[], Some(&aggregate(true)), "turn").unwrap()["scope"],
        "vendor_interval"
    );
}

/// Slice A critical r2 #4a (C2 §5 AD6): a process route's turn with
/// keyless samples and no terminal usage has the samples' folded usage, as
/// Core's envelope does, whatever the route.
#[test]
fn runner_folds_a_process_routes_samples() {
    let progress = |total: u64| {
        json!({"kind": "progress", "usage": usage_sample(&via_adapters::UsageSample {
            input: Some(total),
            total: Some(total),
            ..via_adapters::UsageSample::default()
        })})
    };
    let observed = [progress(3), progress(4)];
    let usage = outcome_usage(&observed, None, "turn").expect("folded usage");
    assert_eq!(
        (
            &usage["from"],
            &usage["scope"],
            &usage["total_tokens"],
            &usage["input_tokens"]
        ),
        (&json!("samples"), &json!("turn"), &json!(7), &json!(7)),
        "{usage}"
    );
}

/// Slice A critical r2 #4b (C2 §5 AD6): a component whose sum does not fit
/// `u64` is `null`, as Core's checked ledger gives it, never a panic or a
/// wrapped count; the other components keep their sums.
#[test]
fn runner_gives_null_for_an_overflowing_component() {
    let progress = || {
        json!({"kind": "progress", "usage": usage_sample(&via_adapters::UsageSample {
            input: Some(8_000_000_000_000_000_000),
            output: Some(1),
            ..via_adapters::UsageSample::default()
        })})
    };
    let observed = [progress(), progress(), progress()];
    let usage = std::panic::catch_unwind(|| outcome_usage(&observed, None, "turn"))
        .expect("no panic")
        .expect("folded usage");
    assert!(usage["input_tokens"].is_null(), "{usage}");
    assert_eq!(usage["output_tokens"], 3, "{usage}");
    assert!(usage["total_tokens"].is_null(), "{usage}");
}
