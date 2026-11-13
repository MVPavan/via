//! Ownership O4 tree operations through the real `via` binary and daemon
//! (ownership §3.8–§3.10, §8.2–§8.5): a tree cancel's early reply and its
//! `--wait` form, a blocking tree close that outlives its requester, the
//! idle exit and `--drain` waiting for an open operation, `--force` leaving
//! it for replay, a crash half-way through a tree close, and the one
//! deadline a close's targets share. Waits are bounded waits on Store rows,
//! fake gates, failpoint acknowledgements or process exit.
#![cfg(feature = "test-failpoints")]

#[path = "support/daemon.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod daemon;
#[path = "support/failpoints.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod failpoints;
#[path = "support/outer_cleanup.rs"]
mod outer_cleanup;
#[path = "support/process.rs"]
mod process;
#[path = "support/scenario.rs"]
mod scenario;
mod support;

use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use daemon::{
    Daemon, Raw, Sandbox, TestResult, cli, collect_available, failure, infra, request, serving_pid,
};
use failpoints::Failpoints;
use scenario::{ScenarioError, run_scenario};
use serde_json::{Value, json};
use support::evidence::Evidence;

/// The root's handle.
const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
/// Child A's own handle.
const A_HANDLE: &str = "h_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
/// Child B's own handle.
const B_HANDLE: &str = "h_BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBA";
/// A grandchild's own handle.
const G_HANDLE: &str = "h_GGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGGA";

/// The owner's seam between close targets, holding no lock.
const BEFORE_TARGET: &str = "core.tree_op.before_target";

const OPEN_OPS: &str = "SELECT count(*) FROM tree_ops WHERE done_ms IS NULL";
const DONE_OPS: &str = "SELECT count(*) FROM tree_ops WHERE done_ms IS NOT NULL";

fn accepted(turn: u32) -> Value {
    json!({"action":"emit","message":{"type":"accepted","id":1,
        "vendor_turn_id":format!("fake-turn-{turn}")}})
}

fn terminal(turn: u32, status: &str) -> Value {
    let stop_reason = if status == "completed" {
        "end_turn"
    } else {
        "interrupted"
    };
    json!({"action":"emit","message":{"type":"terminal","vendor_turn_id":format!("fake-turn-{turn}"),
        "status":status,"final_text":"","stop_reason":stop_reason}})
}

fn script(turn: u32, prompt: &str, steps: &[Value]) -> Value {
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":steps})
}

fn completes(turn: u32, prompt: &str) -> Value {
    script(turn, prompt, &[accepted(turn), terminal(turn, "completed")])
}

/// Holds after acceptance until gate `prompt` is released, an interrupt
/// left unread meanwhile, then completes.
fn held(turn: u32, prompt: &str) -> Value {
    script(
        turn,
        prompt,
        &[
            accepted(turn),
            json!({"action":"gate","name":prompt}),
            terminal(turn, "completed"),
        ],
    )
}

/// Runs until interrupted.
fn interruptible(turn: u32, prompt: &str) -> Value {
    script(
        turn,
        prompt,
        &[
            accepted(turn),
            json!({"action":"expect_request","expected":{"type":"interrupt"}}),
            terminal(turn, "interrupted"),
        ],
    )
}

/// Takes the interrupt, holds on gate `prompt`, then completes on its own:
/// a target that ends naturally after the operation's acceptance.
fn natural(turn: u32, prompt: &str) -> Value {
    script(
        turn,
        prompt,
        &[
            accepted(turn),
            json!({"action":"expect_request","expected":{"type":"interrupt"}}),
            json!({"action":"gate","name":prompt}),
            terminal(turn, "completed"),
        ],
    )
}

/// Ignores every interrupt until it is killed.
fn hangs(turn: u32, prompt: &str) -> Value {
    script(turn, prompt, &[accepted(turn), json!({"action":"hang"})])
}

/// Runs `body` against a fresh sandbox, then collects its evidence.
fn scenario(
    name: &str,
    scripts: &[Value],
    body: impl FnOnce(&Sandbox, &Evidence) -> Result<(), ScenarioError>,
) -> TestResult {
    let sandbox = Sandbox::new(&json!({ "scripts": scripts }))?;
    let evidence = Evidence::new(name, &sandbox.fake, &sandbox.fixture)?;
    run_scenario(
        evidence,
        |evidence| {
            body(&sandbox, evidence)?;
            record(&sandbox, evidence)
        },
        |evidence| collect_available(evidence, &sandbox.state, &sandbox.teardown),
    )
    .require_pass()
}

/// Writes `envelopes.ndjson` (every ended turn's `via result`) and
/// `events.ndjson` (every session's `via events`).
fn record(sandbox: &Sandbox, evidence: &Evidence) -> Result<(), ScenarioError> {
    let store = rusqlite::Connection::open_with_flags(
        sandbox.state.join("store.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(infra)?;
    let rows = |sql: &str| -> Result<Vec<String>, ScenarioError> {
        let mut statement = store.prepare(sql).map_err(infra)?;
        let rows = statement
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(infra)?;
        rows.collect::<Result<_, _>>().map_err(infra)
    };
    let mut envelopes = String::new();
    for address in rows(
        "SELECT session_id || '/' || number FROM turns
          WHERE state NOT IN ('queued','running') ORDER BY session_id, number",
    )? {
        let name = format!("result_{}", address.replace('/', "_"));
        let envelope = cli(sandbox, evidence, &name, &["result", &address, "--json"])?;
        envelopes.push_str(&envelope.to_string());
        envelopes.push('\n');
    }
    let mut events = String::new();
    for session in rows("SELECT id FROM sessions ORDER BY id")? {
        let page = cli(
            sandbox,
            evidence,
            &format!("events_{session}"),
            &["events", &session, "--json"],
        )?;
        for event in page["events"].as_array().into_iter().flatten() {
            events.push_str(&event.to_string());
            events.push('\n');
        }
    }
    evidence
        .write("envelopes.ndjson", envelopes.as_bytes())
        .and_then(|()| evidence.write("events.ndjson", events.as_bytes()))
        .map_err(infra)
}

fn check(condition: bool, detail: impl FnOnce() -> String) -> Result<(), ScenarioError> {
    if condition {
        Ok(())
    } else {
        Err(failure(detail()))
    }
}

fn text(value: &Value, member: &str) -> Result<String, ScenarioError> {
    value[member]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| failure(format!("no {member} in {value}")))
}

fn sandbox_root(sandbox: &Sandbox) -> Result<PathBuf, ScenarioError> {
    sandbox
        .fixture
        .parent()
        .map(PathBuf::from)
        .ok_or_else(|| infra("sandbox has no root"))
}

/// Writes `handle` to a private file: the CLI reads a parent handle from a
/// file, never from argv.
fn handle_file(sandbox: &Sandbox, handle: &str) -> Result<String, ScenarioError> {
    let path = sandbox_root(sandbox)?.join(format!("{handle}.handle"));
    fs::write(&path, handle).map_err(infra)?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| infra("handle path is not UTF-8"))
}

fn root_open(sandbox: &Sandbox, evidence: &Evidence) -> Result<String, ScenarioError> {
    let opened = cli(
        sandbox,
        evidence,
        "root_open",
        &[
            "root",
            "open",
            "--handle",
            ROOT_HANDLE,
            "--max-depth",
            "2",
            "--json",
        ],
    )?;
    text(&opened, "root_id")
}

/// `via spawn --background` of a child of `parent` under `parent_handle`.
fn spawn_under(
    sandbox: &Sandbox,
    evidence: &Evidence,
    (parent, parent_handle): (&str, &str),
    (prompt, handle): (&str, &str),
) -> Result<String, ScenarioError> {
    let file = handle_file(sandbox, parent_handle)?;
    let receipt = cli(
        sandbox,
        evidence,
        &format!("spawn_{prompt}"),
        &[
            "spawn",
            "--harness",
            "fake",
            "--model",
            "fake",
            "--prompt",
            prompt,
            "--handle",
            handle,
            "--parent",
            parent,
            "--parent-handle-file",
            &file,
            "--background",
            "--json",
        ],
    )?;
    text(&receipt, "session_id")
}

fn resume(
    sandbox: &Sandbox,
    evidence: &Evidence,
    (session, prompt, handle): (&str, &str, &str),
) -> Result<(), ScenarioError> {
    cli(
        sandbox,
        evidence,
        &format!("resume_{prompt}"),
        &[
            "resume", session, "--prompt", prompt, "--handle", handle, "--json",
        ],
    )
    .map(drop)
}

/// Polls a Store count until it reaches `expected`.
fn await_count(sandbox: &Sandbox, sql: &str, expected: i64) -> Result<(), ScenarioError> {
    let deadline = Instant::now() + Duration::from_secs(15);
    while sandbox.count(sql)? != expected {
        if Instant::now() >= deadline {
            return Err(failure(format!(
                "{sql} never reached {expected}: {}",
                sandbox.count(sql)?
            )));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Waits until `session`'s turn `n` is accepted by the agent.
fn await_accepted(sandbox: &Sandbox, session: &str, n: u32) -> Result<(), ScenarioError> {
    await_count(
        sandbox,
        &format!(
            "SELECT count(*) FROM turns WHERE session_id='{session}' AND number={n} \
             AND accepted_at IS NOT NULL"
        ),
        1,
    )
}

/// One text column of one Store row.
fn store_text(sandbox: &Sandbox, sql: &str) -> Result<Option<String>, ScenarioError> {
    let store = rusqlite::Connection::open_with_flags(
        sandbox.state.join("store.sqlite3"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(infra)?;
    store.query_row(sql, [], |row| row.get(0)).map_err(infra)
}

/// The stored result of operation `id`.
fn op_result(sandbox: &Sandbox, id: i64) -> Result<Value, ScenarioError> {
    let stored = store_text(
        sandbox,
        &format!("SELECT result FROM tree_ops WHERE id={id}"),
    )?
    .ok_or_else(|| failure(format!("operation {id} has no result")))?;
    serde_json::from_str(&stored).map_err(infra)
}

/// The rowid of `session`'s `session.closed` event: the global order in
/// which sessions closed.
fn closed_order(sandbox: &Sandbox, session: &str) -> Result<i64, ScenarioError> {
    sandbox.count(&format!(
        "SELECT rowid FROM events WHERE session_id='{session}' AND type='session.closed'"
    ))
}

/// Waits for a process to exit.
fn await_exit(pid: u32) -> Result<(), ScenarioError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !process::exited(pid).map_err(infra)? {
        if Instant::now() > deadline {
            return Err(ScenarioError::Timeout(format!("process {pid} still runs")));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// A CLI call running in the background: a blocking request observed
/// while it blocks. Dropping it kills and reaps the process.
struct Pending {
    child: Option<Child>,
    name: String,
}

impl Pending {
    fn start(sandbox: &Sandbox, name: &str, args: &[&str]) -> Result<Self, ScenarioError> {
        let child = sandbox
            .command()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(infra)?;
        Ok(Self {
            child: Some(child),
            name: name.to_owned(),
        })
    }

    /// Whether the call still waits for its reply.
    fn waiting(&mut self) -> Result<bool, ScenarioError> {
        let child = self.child.as_mut().ok_or_else(|| infra("already ended"))?;
        Ok(child.try_wait().map_err(infra)?.is_none())
    }

    /// The call's exit success and its decoded stdout (or stderr), within a
    /// bound; both written as evidence.
    fn finish(mut self, evidence: &Evidence) -> Result<(bool, Value), ScenarioError> {
        let mut child = self.child.take().ok_or_else(|| infra("already ended"))?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.try_wait().map_err(infra)? {
                break status;
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ScenarioError::Timeout(format!(
                    "{} never replied",
                    self.name
                )));
            }
            thread::sleep(Duration::from_millis(10));
        };
        let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
        if let Some(mut pipe) = child.stdout.take() {
            pipe.read_to_end(&mut stdout).map_err(infra)?;
        }
        if let Some(mut pipe) = child.stderr.take() {
            pipe.read_to_end(&mut stderr).map_err(infra)?;
        }
        evidence
            .write(&format!("{}.stdout", self.name), &stdout)
            .and_then(|()| evidence.write(&format!("{}.stderr", self.name), &stderr))
            .map_err(infra)?;
        let body = if status.success() { &stdout } else { &stderr };
        let value = serde_json::from_slice(body).unwrap_or(Value::Null);
        Ok((status.success(), value))
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Ownership §3.9, roadmap O4 "cancel without `wait` replies once its
/// orders are sent, with `wait` when it ends" and the snapshot: A's turn,
/// submitted before the acceptance, is a running target that gets a cancel
/// order and ends `cancelled`; B's takes the order but completes on its
/// own, and counts under `completed`. The early reply comes while B still
/// runs; the keyed repeat returns the stored result. A second cancel with
/// `--wait` blocks until its operation ends.
#[test]
fn o4_tree_cancel_replies_once_its_orders_are_sent() -> TestResult {
    let scripts = [
        interruptible(1, "a1"),
        natural(1, "b1"),
        interruptible(2, "a2"),
        natural(2, "b2"),
    ];
    scenario("o4_tree_cancel_replies", &scripts, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = root_open(sandbox, evidence)?;
        let a = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("a1", A_HANDLE))?;
        let b = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("b1", B_HANDLE))?;
        await_accepted(sandbox, &a, 1)?;
        await_accepted(sandbox, &b, 1)?;
        let keyed = [
            "cancel",
            &root,
            "--tree",
            "--op-key",
            "k1",
            "--handle",
            ROOT_HANDLE,
            "--json",
        ];
        let early = cli(sandbox, evidence, "cancel_early", &keyed)?;
        check(
            early["state"] == "running"
                && early["cleanup"] == "pending"
                && early["targets"] == json!({"queued":0,"running":2})
                && early["node"] == root.as_str(),
            || format!("unexpected early reply: {early}"),
        )?;
        // B took its order and holds: the operation is still open.
        sandbox.await_gate("b1")?;
        check(sandbox.count(OPEN_OPS)? == 1, || {
            "the operation ended before B".to_owned()
        })?;
        sandbox.release_gate("b1").map_err(infra)?;
        await_count(sandbox, DONE_OPS, 1)?;
        let done = cli(sandbox, evidence, "cancel_repeat", &keyed)?;
        check(
            done["operation"] == early["operation"]
                && done["state"] == "done"
                && done["outcomes"] == json!({"cancelled":1,"completed":1,"failed":0,"unknown":0})
                && done["total"] == 2
                && done["recovered"] == false,
            || format!("unexpected cancel result: {done}"),
        )?;
        // The `--wait` form replies only once its operation ends.
        resume(sandbox, evidence, (&a, "a2", A_HANDLE))?;
        resume(sandbox, evidence, (&b, "b2", B_HANDLE))?;
        await_accepted(sandbox, &a, 2)?;
        await_accepted(sandbox, &b, 2)?;
        let mut waiting = Pending::start(
            sandbox,
            "cancel_wait",
            &[
                "cancel",
                &root,
                "--tree",
                "--wait",
                "--handle",
                ROOT_HANDLE,
                "--json",
            ],
        )?;
        sandbox.await_gate("b2")?;
        await_count(sandbox, OPEN_OPS, 1)?;
        check(waiting.waiting()?, || {
            "cancel --wait replied while its operation was open".to_owned()
        })?;
        sandbox.release_gate("b2").map_err(infra)?;
        let (ok, waited) = waiting.finish(evidence)?;
        check(
            ok && waited["state"] == "done"
                && waited["operation"] != early["operation"]
                && waited["outcomes"]
                    == json!({"cancelled":1,"completed":1,"failed":0,"unknown":0}),
            || format!("unexpected cancel --wait result: {waited}"),
        )
    })
}

/// Ownership §3.8, §3.10, roadmap O4 "requester disconnect, the operation
/// still completes" and "close blocks until the operation ends": a tree
/// close of session P whose requester disconnects at once still closes P
/// once P's turn ends; a root close blocks while Q's turn runs and replies
/// with the root's closure once it ends.
#[test]
fn o4_tree_close_blocks_and_outlives_its_requester() -> TestResult {
    let scripts = [held(1, "p1"), held(1, "q1")];
    scenario("o4_tree_close_blocks", &scripts, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = root_open(sandbox, evidence)?;
        let p = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("p1", A_HANDLE))?;
        spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("q1", B_HANDLE))?;
        sandbox.await_gate("p1")?;
        sandbox.await_gate("q1")?;
        Raw::open(sandbox)?.send_and_drop(&request(
            1,
            "close",
            &json!({"session":p,"tree":true,"handle":ROOT_HANDLE}),
        ))?;
        await_count(sandbox, OPEN_OPS, 1)?;
        sandbox.release_gate("p1").map_err(infra)?;
        await_count(sandbox, DONE_OPS, 1)?;
        await_count(
            sandbox,
            &format!("SELECT count(*) FROM sessions WHERE id='{p}' AND state='closed'"),
            1,
        )?;
        let mut closing = Pending::start(
            sandbox,
            "close_root",
            &["close", &root, "--handle", ROOT_HANDLE, "--json"],
        )?;
        await_count(sandbox, OPEN_OPS, 1)?;
        check(closing.waiting()?, || {
            "the root close replied while Q ran".to_owned()
        })?;
        sandbox.release_gate("q1").map_err(infra)?;
        let (ok, closed) = closing.finish(evidence)?;
        check(
            ok && closed["state"] == "closed"
                && closed["node"] == root.as_str()
                && closed["closed_sessions"] == 1
                && closed["cleanup"] == "quiescent",
            || format!("unexpected root close result: {closed}"),
        )?;
        let status = cli(
            sandbox,
            evidence,
            "status_root",
            &["status", &root, "--json"],
        )?;
        check(
            status["state"] == "closed" && status["operation"].is_null(),
            || format!("unexpected root status: {status}"),
        )?;
        Ok(())
    })
}

/// Ownership §8.3, §8.5, roadmap O4 "idle exit waits for it" and
/// "`--drain` waits for it": the tree close's owner is held between targets
/// with no turn running anywhere. The daemon outlives several idle-exit
/// intervals, and a drain accepted meanwhile keeps it serving; once the
/// owner continues, the root closes and the drained daemon exits.
#[test]
fn o4_idle_exit_and_drain_wait_for_an_open_operation() -> TestResult {
    const IDLE_EXIT_MS: u64 = 300;
    let scripts = [completes(1, "a1")];
    scenario("o4_idle_and_drain", &scripts, |sandbox, evidence| {
        let failpoints = Failpoints::new(&sandbox_root(sandbox)?).map_err(infra)?;
        let daemon = Daemon::start_with(sandbox, evidence, |command| {
            failpoints.activate(command);
            command.env("VIA_TEST_IDLE_EXIT_MS", IDLE_EXIT_MS.to_string());
        })?;
        let pid = daemon.pid();
        let root = root_open(sandbox, evidence)?;
        let a = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("a1", A_HANDLE))?;
        await_count(
            sandbox,
            &format!("SELECT count(*) FROM turns WHERE session_id='{a}' AND state='completed'"),
            1,
        )?;
        failpoints.arm(BEFORE_TARGET, 1, "pause").map_err(infra)?;
        let closing = Pending::start(
            sandbox,
            "close_root",
            &["close", &root, "--handle", ROOT_HANDLE, "--json"],
        )?;
        failpoints
            .wait_ack(BEFORE_TARGET, 1, "pause", pid, Duration::from_secs(10))
            .map_err(infra)?;
        // Several idle-exit intervals with nothing running but the owner.
        thread::sleep(Duration::from_millis(IDLE_EXIT_MS * 4));
        check(serving_pid(&sandbox.runtime) == Some(pid), || {
            "the daemon idled out under an open operation".to_owned()
        })?;
        let stop = cli(
            sandbox,
            evidence,
            "stop_drain",
            &["daemon", "stop", "--drain", "--json"],
        )?;
        check(stop["stopping"] == true, || {
            format!("unexpected stop: {stop}")
        })?;
        thread::sleep(Duration::from_millis(IDLE_EXIT_MS * 2));
        check(!process::exited(pid).map_err(infra)?, || {
            "the drain did not wait for the operation".to_owned()
        })?;
        failpoints.release(BEFORE_TARGET, 1).map_err(infra)?;
        let (ok, closed) = closing.finish(evidence)?;
        check(ok && closed["state"] == "closed", || {
            format!("unexpected root close result: {closed}")
        })?;
        await_exit(pid)?;
        check(
            sandbox.count(&format!(
                "SELECT count(*) FROM roots WHERE id='{root}' AND state='closed'"
            ))? == 1,
            || "the root is not closed".to_owned(),
        )?;
        drop(daemon);
        Ok(())
    })
}

/// Ownership §8.2, §8.5, roadmap O4 "`--force` leaves it for replay" and
/// "a restart keeps the stored absolute deadline": a forced stop while a
/// root close's owner is held leaves the operation open; the next start
/// completes it, `recovered: true`, under the same stored deadline.
#[test]
fn o4_a_forced_stop_leaves_the_operation_for_replay() -> TestResult {
    let scripts = [completes(1, "a1")];
    scenario("o4_force_replay", &scripts, |sandbox, evidence| {
        let failpoints = Failpoints::new(&sandbox_root(sandbox)?).map_err(infra)?;
        let daemon = Daemon::start_with(sandbox, evidence, |command| {
            failpoints.activate(command);
        })?;
        let pid = daemon.pid();
        let root = root_open(sandbox, evidence)?;
        let a = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("a1", A_HANDLE))?;
        await_count(
            sandbox,
            &format!("SELECT count(*) FROM turns WHERE session_id='{a}' AND state='completed'"),
            1,
        )?;
        failpoints.arm(BEFORE_TARGET, 1, "pause").map_err(infra)?;
        let closing = Pending::start(
            sandbox,
            "close_root",
            &["close", &root, "--handle", ROOT_HANDLE, "--json"],
        )?;
        failpoints
            .wait_ack(BEFORE_TARGET, 1, "pause", pid, Duration::from_secs(10))
            .map_err(infra)?;
        let deadline = sandbox.count("SELECT deadline_ms FROM tree_ops")?;
        cli(
            sandbox,
            evidence,
            "stop_force",
            &["daemon", "stop", "--force", "--json"],
        )?;
        await_exit(pid)?;
        let (ok, refused) = closing.finish(evidence)?;
        check(!ok, || {
            format!("the close replied across the stop: {refused}")
        })?;
        check(sandbox.count(OPEN_OPS)? == 1, || {
            "the forced stop ended the operation".to_owned()
        })?;
        daemon.shutdown()?;
        failpoints.disarm(BEFORE_TARGET).map_err(infra)?;
        let _daemon = Daemon::start(sandbox, evidence)?;
        await_count(sandbox, DONE_OPS, 1)?;
        let id = sandbox.count("SELECT id FROM tree_ops")?;
        let result = op_result(sandbox, id)?;
        check(
            result["state"] == "closed" && result["recovered"] == true,
            || format!("unexpected replayed result: {result}"),
        )?;
        check(
            sandbox.count("SELECT deadline_ms FROM tree_ops")? == deadline,
            || "the restart moved the operation's deadline".to_owned(),
        )?;
        let status = cli(
            sandbox,
            evidence,
            "status_root",
            &["status", &root, "--json"],
        )?;
        check(status["state"] == "closed", || {
            format!("the root is not closed: {status}")
        })
    })
}

/// Ownership §8.2 step 2, roadmap O4 restart: a crash at the second
/// session closure of a root close (C, the deepest, closed first) leaves
/// the operation open. After the restart every target is closed deepest
/// first, the root is `closed` with the result `recovered: true`, and Q's
/// queued turn is cancelled with cause `close`, never dispatched.
#[test]
fn o4_restart_completes_a_tree_close_after_a_crash_halfway() -> TestResult {
    let scripts = [
        completes(1, "p1"),
        completes(1, "c1"),
        interruptible(1, "q1"),
    ];
    scenario("o4_crash_halfway", &scripts, |sandbox, evidence| {
        let failpoints = Failpoints::new(&sandbox_root(sandbox)?).map_err(infra)?;
        let crashed = Daemon::start_with(sandbox, evidence, |command| {
            failpoints.activate(command);
        })?;
        let pid = crashed.pid();
        let root = root_open(sandbox, evidence)?;
        let p = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("p1", A_HANDLE))?;
        let completed = |session: &str, n: u32| {
            await_count(
                sandbox,
                &format!(
                    "SELECT count(*) FROM turns WHERE session_id='{session}' AND number={n} \
                     AND state='completed'"
                ),
                1,
            )
        };
        completed(&p, 1)?;
        let c = spawn_under(sandbox, evidence, (&p, A_HANDLE), ("c1", G_HANDLE))?;
        completed(&c, 1)?;
        let q = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("q1", B_HANDLE))?;
        await_accepted(sandbox, &q, 1)?;
        resume(sandbox, evidence, (&q, "q2", B_HANDLE))?;
        let point = "store.commit.closed";
        failpoints.arm(point, 2, "crash").map_err(infra)?;
        let closing = Pending::start(
            sandbox,
            "close_root",
            &["close", &root, "--handle", ROOT_HANDLE, "--json"],
        )?;
        failpoints
            .wait_ack(point, 2, "crash", pid, Duration::from_secs(15))
            .map_err(infra)?;
        await_exit(pid)?;
        let (ok, _) = closing.finish(evidence)?;
        check(!ok, || "the close replied across the crash".to_owned())?;
        check(sandbox.count(OPEN_OPS)? == 1, || {
            "the crash ended the operation".to_owned()
        })?;
        crashed.shutdown()?;
        failpoints.disarm(point).map_err(infra)?;
        let _daemon = Daemon::start(sandbox, evidence)?;
        await_count(sandbox, DONE_OPS, 1)?;
        let (c_at, p_at, q_at) = (
            closed_order(sandbox, &c)?,
            closed_order(sandbox, &p)?,
            closed_order(sandbox, &q)?,
        );
        check(c_at < p_at && c_at < q_at, || {
            format!("not deepest first: C {c_at}, P {p_at}, Q {q_at}")
        })?;
        let id = sandbox.count("SELECT id FROM tree_ops")?;
        let result = op_result(sandbox, id)?;
        check(
            result["state"] == "closed"
                && result["recovered"] == true
                && result["closed_sessions"] == 3,
            || format!("unexpected replayed result: {result}"),
        )?;
        let cause = store_text(
            sandbox,
            &format!(
                "SELECT cancel_cause FROM turns WHERE session_id='{q}' AND number=2 \
                 AND state='cancelled' AND submitted_at IS NULL"
            ),
        )?;
        check(cause.as_deref() == Some("close"), || {
            format!("Q's queued turn: {cause:?}")
        })?;
        let status = cli(
            sandbox,
            evidence,
            "status_root",
            &["status", &root, "--json"],
        )?;
        check(status["state"] == "closed", || {
            format!("the root is not closed: {status}")
        })
    })
}

/// Ownership §3.8, roadmap O4 deadline "slow siblings share one budget; an
/// expired budget gives the expired-close behaviour": two siblings whose
/// turns ignore every interrupt. A graceful close forces a running turn
/// the close allowance (3 s) before its deadline: with a 5 s deadline the
/// first target is forced after 2 s and the second at once after it, its
/// share of the budget already spent, so the whole close takes about 2 s,
/// not 4 s.
#[test]
fn o4_a_tree_close_spends_one_deadline_across_its_targets() -> TestResult {
    const DEADLINE_MS: u64 = 5000;
    const FORCED_AFTER_MS: u64 = 2000;
    let scripts = [hangs(1, "a1"), hangs(1, "b1")];
    scenario("o4_one_deadline", &scripts, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = root_open(sandbox, evidence)?;
        let a = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("a1", A_HANDLE))?;
        let b = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("b1", B_HANDLE))?;
        await_accepted(sandbox, &a, 1)?;
        await_accepted(sandbox, &b, 1)?;
        let deadline = DEADLINE_MS.to_string();
        let started = Instant::now();
        let closed = cli(
            sandbox,
            evidence,
            "close_root",
            &[
                "close",
                &root,
                "--deadline-ms",
                &deadline,
                "--handle",
                ROOT_HANDLE,
                "--json",
            ],
        )?;
        let took = started.elapsed();
        check(
            closed["state"] == "closed" && closed["cancelled_turns"] == 2,
            || format!("unexpected close result: {closed}"),
        )?;
        check(
            took >= Duration::from_millis(FORCED_AFTER_MS)
                && took < Duration::from_millis(2 * FORCED_AFTER_MS),
            || format!("the close took {took:?} for one {DEADLINE_MS} ms deadline"),
        )?;
        for session in [&a, &b] {
            let state = store_text(
                sandbox,
                &format!("SELECT state FROM turns WHERE session_id='{session}' AND number=1"),
            )?;
            check(state.as_deref() == Some("cancelled"), || {
                format!("{session}/1 ended {state:?}")
            })?;
        }
        Ok(())
    })
}
