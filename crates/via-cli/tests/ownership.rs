//! Ownership O2 through the real `via` binary and daemon (ownership §2,
//! §3.2, §3.3, §3.5, §3.6, §3.11, §6.2): a root and its direct children,
//! one notice per terminal turn in the root's mailbox, the mailbox's paging,
//! acknowledgement and long-poll, fan-out and key replay, and the root
//! handle's authority over its children. Ownership O3 (§3.2, §3.4, §6.1,
//! §8.6): session parents, the ceiling, `children_open`, close results
//! with `mailbox` and `open_children`, a forced stop over open children,
//! and one harness-process slot shared by a parent and its child.
//! Ownership O6 (bead via-haz #3, #4): `mailbox --follow` against a
//! scripted daemon, and the mailbox page's 1 MiB cut.

#[path = "support/daemon.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod daemon;
#[path = "support/outer_cleanup.rs"]
mod outer_cleanup;
#[path = "support/scenario.rs"]
mod scenario;
mod support;

use std::fs;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use daemon::{
    Daemon, Raw, Sandbox, TestResult, cli, collect_available, failure, infra, refused, request,
};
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

/// Every terminal turn of a tree session has exactly one revision-0
/// notice, and no turn that has not ended has one (ownership §5.1, §7.1).
const NOTICE_MISMATCHES: &str = "SELECT
    (SELECT count(*) FROM turns t JOIN sessions s ON s.id=t.session_id
      WHERE s.tree_root IS NOT NULL AND t.state NOT IN ('queued','running')
        AND (SELECT count(*) FROM mail m WHERE m.child=t.session_id
              AND m.turn=t.number AND m.revision=0) != 1)
  + (SELECT count(*) FROM mail m JOIN turns t
      ON t.session_id=m.child AND t.number=m.turn
      WHERE t.state IN ('queued','running'))";

/// A fake script for one turn, selected by its start request's turn and
/// prompt; with `gate`, the agent holds after acceptance until released.
/// `status` is the vendor terminal's.
fn turn_script(turn: u32, prompt: &str, gate: Option<&str>, status: &str) -> Value {
    let vendor_turn = format!("fake-turn-{turn}");
    let mut steps = vec![
        json!({"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor_turn}}),
    ];
    if let Some(name) = gate {
        steps.push(json!({"action":"gate","name":name}));
    }
    let stop_reason = if status == "completed" {
        "end_turn"
    } else {
        "error"
    };
    steps.push(
        json!({"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor_turn,
        "status":status,"final_text":format!("{prompt} reply"),"stop_reason":stop_reason}}),
    );
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":steps})
}

fn completes(turn: u32, prompt: &str) -> Value {
    turn_script(turn, prompt, None, "completed")
}

fn held(turn: u32, prompt: &str) -> Value {
    turn_script(turn, prompt, Some(prompt), "completed")
}

fn fixture(scripts: &[Value]) -> Value {
    json!({ "scripts": scripts })
}

/// Runs `body` against one daemon over a fresh sandbox, then records every
/// ended turn's envelope and every session's events as evidence. `folders`
/// is false for a scenario that launches no vendor.
fn scenario_with(
    name: &str,
    fixture: &Value,
    folders: bool,
    body: impl FnOnce(&Sandbox, &Evidence) -> Result<(), ScenarioError>,
) -> TestResult {
    let sandbox = Sandbox::new(fixture)?;
    let mut evidence = Evidence::new(name, &sandbox.fake, &sandbox.fixture)?;
    evidence.folders_expected = folders;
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

fn scenario(
    name: &str,
    fixture: &Value,
    body: impl FnOnce(&Sandbox, &Evidence) -> Result<(), ScenarioError>,
) -> TestResult {
    scenario_with(name, fixture, true, body)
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

/// Writes `handle` to a private file of the sandbox: the CLI reads a parent
/// handle from a file, never from argv.
fn handle_file(sandbox: &Sandbox, handle: &str) -> Result<String, ScenarioError> {
    let dir = sandbox
        .fixture
        .parent()
        .ok_or_else(|| infra("sandbox has no root"))?;
    let path: PathBuf = dir.join(format!("{handle}.handle"));
    fs::write(&path, handle).map_err(infra)?;
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| infra("handle path is not UTF-8"))
}

/// `via root open` with the root handle; `extra` adds flags.
fn root_open(
    sandbox: &Sandbox,
    evidence: &Evidence,
    extra: &[&str],
) -> Result<Value, ScenarioError> {
    let mut args = vec!["root", "open", "--handle", ROOT_HANDLE, "--json"];
    args.extend_from_slice(extra);
    cli(sandbox, evidence, "root_open", &args)
}

/// `via spawn --background` of a child of `root` under handle `handle`.
fn spawn_child(
    sandbox: &Sandbox,
    evidence: &Evidence,
    (root, prompt, handle): (&str, &str, &str),
) -> Result<Value, ScenarioError> {
    let file = handle_file(sandbox, ROOT_HANDLE)?;
    cli(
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
            root,
            "--parent-handle-file",
            &file,
            "--background",
            "--json",
        ],
    )
}

fn wait(
    sandbox: &Sandbox,
    evidence: &Evidence,
    address: &str,
    state: &str,
) -> Result<Value, ScenarioError> {
    let name = format!("wait_{}", address.replace('/', "_"));
    let envelope = cli(
        sandbox,
        evidence,
        &name,
        &["wait", address, "--timeout-ms", "15000", "--json"],
    )?;
    check(envelope["state"] == state, || {
        format!("{address} is not {state}: {envelope}")
    })?;
    Ok(envelope)
}

/// `via mailbox <parent>` with `extra` flags.
fn mailbox(
    sandbox: &Sandbox,
    evidence: &Evidence,
    name: &str,
    parent: &str,
    extra: &[&str],
) -> Result<Value, ScenarioError> {
    let mut args = vec!["mailbox", parent, "--json"];
    args.extend_from_slice(extra);
    cli(sandbox, evidence, name, &args)
}

fn ack(
    sandbox: &Sandbox,
    evidence: &Evidence,
    name: &str,
    (parent, through, handle): (&str, u64, &str),
) -> Result<Value, ScenarioError> {
    let through = through.to_string();
    cli(
        sandbox,
        evidence,
        name,
        &[
            "mailbox",
            "ack",
            parent,
            "--through",
            &through,
            "--handle",
            handle,
            "--json",
        ],
    )
}

/// The page's notices as `(child, turn number, state, revision)`.
fn notices(page: &Value) -> Result<Vec<(String, u64, String, u64)>, ScenarioError> {
    let list = page["notices"]
        .as_array()
        .ok_or_else(|| failure(format!("no notices in {page}")))?;
    list.iter()
        .map(|notice| {
            let child = text(notice, "child")?;
            let turn = text(notice, "turn")?;
            let number = turn
                .strip_prefix(&format!("{child}/"))
                .and_then(|number| number.parse().ok())
                .ok_or_else(|| failure(format!("turn is not the child's: {notice}")))?;
            Ok((
                child,
                number,
                text(notice, "state")?,
                notice["revision"].as_u64().unwrap_or(u64::MAX),
            ))
        })
        .collect()
}

/// The Store invariant [`NOTICE_MISMATCHES`] holds.
fn notices_match_terminals(sandbox: &Sandbox) -> Result<(), ScenarioError> {
    let mismatches = sandbox.count(NOTICE_MISMATCHES)?;
    check(mismatches == 0, || {
        format!("{mismatches} turns whose notices do not match their terminal")
    })
}

/// Polls a Store count until it reaches `expected`.
fn await_count(sandbox: &Sandbox, sql: &str, expected: i64) -> Result<(), ScenarioError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while sandbox.count(sql)? != expected {
        if Instant::now() >= deadline {
            return Err(failure(format!("{sql} never reached {expected}")));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Roadmap O2, full child lifecycle through C1: open, spawn with the root
/// as parent, completion, notice, ack, resume with the root's handle, a
/// second notice, close; with the `status` and `list` ownership fields.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one lifecycle keeps its steps and checks together"
)]
fn o2_child_lifecycle_through_c1() -> TestResult {
    let scripts = [held(1, "c1"), completes(2, "again")];
    scenario(
        "o2_child_lifecycle",
        &fixture(&scripts),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let opened = root_open(
                sandbox,
                evidence,
                &["--label", "run-1", "--max-children", "4"],
            )?;
            let root = text(&opened, "root_id")?;
            check(
                root.starts_with("r_")
                    && opened["state"] == "open"
                    && opened["label"] == "run-1"
                    && opened["limits"] == json!({"max_children":4,"max_depth":1})
                    && opened["deadline_at"].is_null()
                    && opened["ceiling"].is_null()
                    && opened["handle"] == ROOT_HANDLE,
                || format!("unexpected root receipt: {opened}"),
            )?;
            let receipt = spawn_child(sandbox, evidence, (&root, "c1", A_HANDLE))?;
            let child = text(&receipt, "session_id")?;
            check(
                receipt["parent"] == root.as_str()
                    && receipt["root"] == root.as_str()
                    && receipt["depth"] == 1
                    && receipt["effective"]["tree_deadline_at"].is_null(),
                || format!("unexpected child receipt: {receipt}"),
            )?;
            sandbox.await_gate("c1")?;
            let empty = mailbox(sandbox, evidence, "mailbox_empty", &root, &[])?;
            check(
                empty["notices"] == json!([]) && empty["head"] == 0 && empty["more"] == false,
                || format!("a notice before any terminal: {empty}"),
            )?;
            let status = cli(
                sandbox,
                evidence,
                "status_root",
                &["status", &root, "--json"],
            )?;
            check(
                status["root_id"] == root.as_str()
                    && status["state"] == "open"
                    && status["children"] == json!({"open":1,"active":1})
                    && status["tree"]["open_sessions"] == 1
                    && status["tree"]["running_turns"] == 1
                    && status["operation"].is_null()
                    && status["mailbox"] == json!({"head":0,"acked_through":0}),
                || format!("unexpected root status: {status}"),
            )?;
            sandbox.release_gate("c1").map_err(infra)?;
            wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
            let page = mailbox(sandbox, evidence, "mailbox_first", &root, &[])?;
            let notice = &page["notices"][0];
            check(
                page["parent"] == root.as_str()
                    && page["head"] == 1
                    && page["acked_through"] == 0
                    && page["next_after"] == 1
                    && page["more"] == false
                    && notices(&page)? == [(child.clone(), 1, "completed".to_owned(), 0)]
                    && notice["seq"] == 1
                    && notice["stop_reason"] == "end_turn"
                    && notice["failure_class"].is_null()
                    && notice["ended_at"].is_string(),
                || format!("unexpected first page: {page}"),
            )?;
            let acked = ack(sandbox, evidence, "ack_first", (&root, 1, ROOT_HANDLE))?;
            check(
                acked == json!({"parent":root,"acked_through":1,"head":1,"pending":0}),
                || format!("unexpected ack: {acked}"),
            )?;
            let after = mailbox(sandbox, evidence, "mailbox_acked", &root, &[])?;
            check(after["notices"] == json!([]), || {
                format!("an acknowledged notice came back: {after}")
            })?;
            cli(
                sandbox,
                evidence,
                "resume",
                &[
                    "resume",
                    &child,
                    "--prompt",
                    "again",
                    "--handle",
                    ROOT_HANDLE,
                    "--json",
                ],
            )?;
            wait(sandbox, evidence, &format!("{child}/2"), "completed")?;
            let second = mailbox(sandbox, evidence, "mailbox_second", &root, &[])?;
            check(
                notices(&second)? == [(child.clone(), 2, "completed".to_owned(), 0)]
                    && second["notices"][0]["seq"] == 2,
                || format!("unexpected second page: {second}"),
            )?;
            let session = cli(
                sandbox,
                evidence,
                "status_child",
                &["status", &child, "--json"],
            )?;
            check(
                session["parent"] == root.as_str()
                    && session["root"] == root.as_str()
                    && session["depth"] == 1
                    && session["children"] == json!({"open":0,"active":0})
                    && session["mailbox"] == json!({"head":0,"acked_through":0}),
                || format!("unexpected child status: {session}"),
            )?;
            let listed = cli(
                sandbox,
                evidence,
                "list_root",
                &["list", "--root", &root, "--json"],
            )?;
            check(
                listed["sessions"].as_array().map(Vec::len) == Some(1)
                    && listed["sessions"][0]["session_id"] == child.as_str()
                    && listed["sessions"][0]["parent"] == root.as_str()
                    && listed["sessions"][0]["depth"] == 1,
                || format!("unexpected list --root: {listed}"),
            )?;
            let closed = cli(
                sandbox,
                evidence,
                "close",
                &["close", &child, "--handle", ROOT_HANDLE, "--json"],
            )?;
            check(closed["state"] == "closed", || {
                format!("the root's handle did not close the child: {closed}")
            })?;
            let status = cli(
                sandbox,
                evidence,
                "status_closed",
                &["status", &root, "--json"],
            )?;
            check(
                status["children"] == json!({"open":0,"active":0})
                    && status["mailbox"] == json!({"head":2,"acked_through":1}),
                || format!("unexpected root status after close: {status}"),
            )?;
            ack(sandbox, evidence, "ack_second", (&root, 2, ROOT_HANDLE))?;
            notices_match_terminals(sandbox)
        },
    )
}

/// Roadmap O2, one notice per terminal state: a natural `completed` and
/// `failed`, a dropped queued turn, a running turn cancelled by `close` and
/// the queued turn the close cancels, each exactly once.
#[test]
fn o2_one_notice_per_terminal_state() -> TestResult {
    let scripts = [
        held(1, "a1"),
        turn_script(1, "b1", None, "failed"),
        completes(1, "c1"),
    ];
    scenario(
        "o2_notice_per_terminal",
        &fixture(&scripts),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let root = text(&root_open(sandbox, evidence, &[])?, "root_id")?;
            let a = text(
                &spawn_child(sandbox, evidence, (&root, "a1", A_HANDLE))?,
                "session_id",
            )?;
            let b = text(
                &spawn_child(sandbox, evidence, (&root, "b1", B_HANDLE))?,
                "session_id",
            )?;
            let c = text(
                &spawn_child(sandbox, evidence, (&root, "c1", A_HANDLE))?,
                "session_id",
            )?;
            wait(sandbox, evidence, &format!("{b}/1"), "failed")?;
            wait(sandbox, evidence, &format!("{c}/1"), "completed")?;
            sandbox.await_gate("a1")?;
            for prompt in ["a2", "a3"] {
                cli(
                    sandbox,
                    evidence,
                    &format!("resume_{prompt}"),
                    &[
                        "resume",
                        &a,
                        "--prompt",
                        prompt,
                        "--handle",
                        ROOT_HANDLE,
                        "--json",
                    ],
                )?;
            }
            cli(
                sandbox,
                evidence,
                "cancel_queued",
                &[
                    "cancel",
                    &a,
                    "--turn",
                    "2",
                    "--handle",
                    ROOT_HANDLE,
                    "--json",
                ],
            )?;
            let closed = cli(
                sandbox,
                evidence,
                "close_force",
                &[
                    "close",
                    &a,
                    "--mode",
                    "force",
                    "--handle",
                    ROOT_HANDLE,
                    "--json",
                ],
            )?;
            check(closed["state"] == "closed", || {
                format!("the force close did not complete: {closed}")
            })?;
            let page = mailbox(sandbox, evidence, "mailbox", &root, &[])?;
            let mut got = notices(&page)?;
            got.sort();
            let mut expected = vec![
                (a.clone(), 1, "cancelled".to_owned(), 0),
                (a.clone(), 2, "cancelled".to_owned(), 0),
                (a.clone(), 3, "cancelled".to_owned(), 0),
                (b.clone(), 1, "failed".to_owned(), 0),
                (c.clone(), 1, "completed".to_owned(), 0),
            ];
            expected.sort();
            check(got == expected && page["head"] == 5, || {
                format!("expected one notice per terminal turn, got {page}")
            })?;
            let failed = page["notices"]
                .as_array()
                .and_then(|list| list.iter().find(|notice| notice["child"] == b.as_str()))
                .ok_or_else(|| failure("no notice of the failed turn"))?;
            check(failed["failure_class"].is_string(), || {
                format!("the failed turn's notice has no failure class: {failed}")
            })?;
            notices_match_terminals(sandbox)
        },
    )
}

/// Roadmap O2, mailbox: paging; notices read but not acknowledged come back
/// after a controlled daemon restart (the SIGKILL case is
/// `s1_recovery::o2_read_but_unacked_notices_survive_a_crash`); the ack is
/// monotonic, refuses `through` above the head and survives a restart; a
/// long-poll returns the empty page at its bound.
#[test]
fn o2_mailbox_pages_acks_and_long_polls() -> TestResult {
    let scripts = [completes(1, "m1"), completes(1, "m2")];
    scenario("o2_mailbox", &fixture(&scripts), |sandbox, evidence| {
        let daemon = Daemon::start(sandbox, evidence)?;
        let root = text(&root_open(sandbox, evidence, &[])?, "root_id")?;
        let first = text(
            &spawn_child(sandbox, evidence, (&root, "m1", A_HANDLE))?,
            "session_id",
        )?;
        wait(sandbox, evidence, &format!("{first}/1"), "completed")?;
        let second = text(
            &spawn_child(sandbox, evidence, (&root, "m2", B_HANDLE))?,
            "session_id",
        )?;
        wait(sandbox, evidence, &format!("{second}/1"), "completed")?;
        let page = mailbox(sandbox, evidence, "limit_1", &root, &["--limit", "1"])?;
        check(
            notices(&page)?.len() == 1 && page["next_after"] == 1 && page["more"] == true,
            || format!("unexpected first page: {page}"),
        )?;
        let rest = mailbox(sandbox, evidence, "after_1", &root, &["--after", "1"])?;
        check(
            notices(&rest)?.len() == 1 && rest["next_after"] == 2 && rest["more"] == false,
            || format!("unexpected second page: {rest}"),
        )?;
        // Read, not acknowledged, then a controlled restart: both come back.
        daemon.shutdown()?;
        let daemon = Daemon::start(sandbox, evidence)?;
        let again = mailbox(sandbox, evidence, "after_restart", &root, &[])?;
        check(
            notices(&again)?.len() == 2 && again["acked_through"] == 0,
            || format!("unacknowledged notices were lost: {again}"),
        )?;
        ack(sandbox, evidence, "ack_1", (&root, 1, ROOT_HANDLE))?;
        let lower = ack(sandbox, evidence, "ack_0", (&root, 0, ROOT_HANDLE))?;
        check(lower["acked_through"] == 1 && lower["pending"] == 1, || {
            format!("an ack moved the cursor back: {lower}")
        })?;
        let above = refused(
            sandbox,
            evidence,
            "ack_above_head",
            &[
                "mailbox",
                "ack",
                &root,
                "--through",
                "3",
                "--handle",
                ROOT_HANDLE,
                "--json",
            ],
            "invalid_params",
        )?;
        check(above["data"]["field"] == "through", || {
            format!("unexpected refusal: {above}")
        })?;
        daemon.shutdown()?;
        let _daemon = Daemon::start(sandbox, evidence)?;
        let kept = mailbox(sandbox, evidence, "after_ack_restart", &root, &[])?;
        check(
            kept["acked_through"] == 1
                && notices(&kept)? == [(second.clone(), 1, "completed".to_owned(), 0)],
            || format!("the ack did not survive the restart: {kept}"),
        )?;
        // The empty page at the bound, through the CLI and the daemon's
        // watched long-poll: not before it, and within a process start and
        // a connection's allowance after it. The precise wake and bound
        // latencies, synchronized at the poll's registration, are the
        // Engine's `ownership::long_poll` tests.
        let started = Instant::now();
        let bounded = mailbox(
            sandbox,
            evidence,
            "bounded",
            &root,
            &["--after", "2", "--wait-ms", "400"],
        )?;
        let waited = started.elapsed();
        check(
            bounded["notices"] == json!([])
                && bounded["next_after"] == 2
                && waited >= Duration::from_millis(400)
                && waited < Duration::from_millis(400) + Duration::from_secs(3),
            || format!("unexpected bounded wait ({waited:?}): {bounded}"),
        )?;
        notices_match_terminals(sandbox)
    })
}

/// Roadmap O2, fan-out and replay precedence: N + 1 concurrent spawns for N
/// free places give exactly N receipts and one `tree_limit`; a keyed spawn
/// replays its receipt after the fan-out filled; `root/open` replays its
/// receipt; a resume retried with another valid handle (the child's own
/// where the root's was sent) is `idempotency_conflict`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one root's fan-out, then its replays"
)]
fn o2_fan_out_and_replay_precedence() -> TestResult {
    let scripts = [
        completes(1, "f1"),
        completes(1, "f2"),
        completes(1, "f3"),
        completes(2, "again"),
    ];
    scenario("o2_fan_out", &fixture(&scripts), |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let mut raw = Raw::open(sandbox)?;
        let open = json!({"handle":ROOT_HANDLE,"limits":{"max_children":2},"idempotency_key":"rk"});
        let opened = raw.exchange(&request(1, "root/open", &open))?;
        let root = text(&opened["result"], "root_id")?;
        let replayed = raw.exchange(&request(2, "root/open", &open))?;
        check(replayed["result"] == opened["result"], || {
            format!("root/open did not replay its receipt: {replayed} vs {opened}")
        })?;
        let changed =
            json!({"handle":ROOT_HANDLE,"limits":{"max_children":3},"idempotency_key":"rk"});
        let conflict = raw.exchange(&request(3, "root/open", &changed))?;
        check(
            conflict["error"]["data"]["kind2"] == "idempotency_conflict",
            || format!("a changed root/open under its key: {conflict}"),
        )?;
        let cwd = sandbox
            .sync
            .to_str()
            .ok_or_else(|| infra("sync dir is not UTF-8"))?
            .to_owned();
        let handles = [A_HANDLE, B_HANDLE, A_HANDLE];
        let lines: Vec<String> = ["f1", "f2", "f3"]
            .iter()
            .enumerate()
            .map(|(index, prompt)| {
                request(
                    10,
                    "spawn",
                    &json!({"harness":"fake","model":"fake","prompt":prompt,"cwd":cwd,
                        "handle":handles[index],
                        "idempotency_key":format!("k-{prompt}"),
                        "parent":root,"parent_handle":ROOT_HANDLE}),
                )
            })
            .collect();
        let replies: Vec<Value> = thread::scope(|scope| {
            let calls: Vec<_> = lines
                .iter()
                .map(|line| scope.spawn(|| Raw::open(sandbox)?.exchange(line)))
                .collect();
            calls
                .into_iter()
                .map(|call| call.join().map_err(|_| infra("a spawn thread panicked"))?)
                .collect::<Result<_, ScenarioError>>()
        })?;
        evidence
            .write(
                "spawns.json",
                serde_json::to_vec(&replies).map_err(infra)?.as_slice(),
            )
            .map_err(infra)?;
        let receipts: Vec<usize> = (0..3)
            .filter(|index| replies[*index]["result"].is_object())
            .collect();
        let refusals: Vec<&Value> = replies
            .iter()
            .filter_map(|reply| reply.get("error"))
            .collect();
        check(
            receipts.len() == 2
                && refusals.len() == 1
                && refusals[0]["data"]["kind"] == "tree_limit"
                && refusals[0]["data"]["limit"] == "max_children"
                && refusals[0]["data"]["max"] == 2,
            || format!("expected two receipts and one tree_limit: {replies:?}"),
        )?;
        await_count(sandbox, "SELECT count(*) FROM sessions", 2)?;
        // A keyed spawn replays its receipt although the fan-out is full.
        let first = receipts[0];
        let replay = raw.exchange(&lines[first])?;
        check(replay["result"] == replies[first]["result"], || {
            format!("the keyed spawn did not replay: {replay}")
        })?;
        let child = text(&replay["result"], "session_id")?;
        wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
        let resume = |handle: &str| {
            request(
                20,
                "resume",
                &json!({"session":child,"handle":handle,"prompt":"again","op_key":"rk-1"}),
            )
        };
        let resumed = raw.exchange(&resume(ROOT_HANDLE))?;
        check(resumed["result"]["turn"] == format!("{child}/2"), || {
            format!("the root's handle did not resume: {resumed}")
        })?;
        let own = if first == 1 { B_HANDLE } else { A_HANDLE };
        let other = raw.exchange(&resume(own))?;
        check(
            other["error"]["data"]["kind2"] == "idempotency_conflict",
            || format!("a retry with the child's handle: {other}"),
        )?;
        wait(sandbox, evidence, &format!("{child}/2"), "completed")?;
        check(sandbox.count("SELECT count(*) FROM sessions")? == 2, || {
            "the refused spawn created a session".to_owned()
        })?;
        notices_match_terminals(sandbox)
    })
}

/// The fake's steerable profile.
fn steer_profile() -> Value {
    let unsupported = json!({"support":"unsupported","reason":"no"});
    json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":{"support":"native"},"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": [], "network_control": false, "recover": unsupported,
        "usage": {"tokens":"turn","cost":"unavailable"}
    }})
}

/// Roadmap O2, authority: the root's handle steers, resumes, cancels and
/// closes a child; a child's handle cannot acknowledge the root's mailbox
/// or touch a sibling.
#[test]
#[expect(clippy::too_many_lines, reason = "each verb under each handle")]
fn o2_root_handle_authority() -> TestResult {
    let turn = "fake-turn-1";
    let steered = json!({"expected_request":{"type":"start","turn":1,"prompt":"a1"},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":turn}},
        {"action":"expect_request","expected":{"type":"steer"}},
        {"action":"emit","message":{"type":"steer_delivered","id":3,"vendor_turn_id":turn}},
        {"action":"emit","message":{"type":"terminal","vendor_turn_id":turn,
         "status":"completed","final_text":"done","stop_reason":"end_turn"}}]});
    let fixture =
        json!({"profile":steer_profile(),"scripts":[steered, held(2, "a2"), held(1, "b1")]});
    scenario("o2_authority", &fixture, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = text(&root_open(sandbox, evidence, &[])?, "root_id")?;
        let a = text(
            &spawn_child(sandbox, evidence, (&root, "a1", A_HANDLE))?,
            "session_id",
        )?;
        let b = text(
            &spawn_child(sandbox, evidence, (&root, "b1", B_HANDLE))?,
            "session_id",
        )?;
        sandbox.await_gate("b1")?;
        await_count(
            sandbox,
            &format!(
                "SELECT count(*) FROM turns WHERE session_id='{a}' AND accepted_at IS NOT NULL"
            ),
            1,
        )?;
        let steer = cli(
            sandbox,
            evidence,
            "steer_root",
            &[
                "steer",
                &a,
                "--text",
                "more",
                "--handle",
                ROOT_HANDLE,
                "--json",
            ],
        )?;
        check(steer["delivery"] == "injected", || {
            format!("the root's handle did not steer: {steer}")
        })?;
        wait(sandbox, evidence, &format!("{a}/1"), "completed")?;
        cli(
            sandbox,
            evidence,
            "resume_root",
            &[
                "resume",
                &a,
                "--prompt",
                "a2",
                "--handle",
                ROOT_HANDLE,
                "--json",
            ],
        )?;
        sandbox.await_gate("a2")?;
        // A child's handle: not its sibling's, not the root's mailbox.
        for (name, args) in [
            (
                "b_resumes_a",
                vec![
                    "resume", &a, "--prompt", "x", "--handle", B_HANDLE, "--json",
                ],
            ),
            (
                "b_cancels_a",
                vec!["cancel", &a, "--handle", B_HANDLE, "--json"],
            ),
            (
                "b_closes_a",
                vec!["close", &a, "--handle", B_HANDLE, "--json"],
            ),
            (
                "b_acks_root",
                vec![
                    "mailbox",
                    "ack",
                    &root,
                    "--through",
                    "1",
                    "--handle",
                    B_HANDLE,
                    "--json",
                ],
            ),
        ] {
            refused(sandbox, evidence, name, &args, "invalid_handle")?;
        }
        let cancelled = cli(
            sandbox,
            evidence,
            "cancel_root",
            &["cancel", &a, "--handle", ROOT_HANDLE, "--json"],
        )?;
        check(cancelled["turn"] == format!("{a}/2"), || {
            format!("the root's handle did not cancel: {cancelled}")
        })?;
        wait(sandbox, evidence, &format!("{a}/2"), "cancelled")?;
        let closed = cli(
            sandbox,
            evidence,
            "close_root",
            &["close", &a, "--handle", ROOT_HANDLE, "--json"],
        )?;
        check(closed["state"] == "closed", || {
            format!("the root's handle did not close: {closed}")
        })?;
        // A child's own handle still works on itself.
        sandbox.release_gate("b1").map_err(infra)?;
        wait(sandbox, evidence, &format!("{b}/1"), "completed")?;
        cli(
            sandbox,
            evidence,
            "close_own",
            &["close", &b, "--handle", B_HANDLE, "--json"],
        )?;
        notices_match_terminals(sandbox)
    })
}

/// Ownership O2 scope, narrowed by O3 and O5: nothing is refused until a
/// later slice any more; a `deadline_ms` that is not a positive integer, or
/// ends after year 9999, a `ceiling` that is no bound and `max_depth` above
/// 4 are invalid; a parent is checked before anything is written or read
/// (§2 order: parse, parent exists, handle, then the instructions file).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one table of refusals, each checked against the same root"
)]
fn o2_refusals_until_their_slice() -> TestResult {
    scenario_with("o2_refusals", &fixture(&[]), false, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let mut raw = Raw::open(sandbox)?;
        let root = text(
            &raw.exchange(&request(1, "root/open", &json!({"handle":ROOT_HANDLE})))?["result"],
            "root_id",
        )?;
        let spawn = |parent: &str, handle: Option<&str>| {
            let mut params = json!({"harness":"fake","model":"fake","prompt":"p",
                "handle":A_HANDLE,"parent":parent});
            if let Some(handle) = handle {
                params["parent_handle"] = json!(handle);
            }
            params
        };
        let cases = [
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":0}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":-1}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":1.5}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":"10"}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":null}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"deadline_ms":253_402_300_799_999_u64}),
                "invalid_params",
                "deadline_ms",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"ceiling":{"usd":1}}),
                "invalid_params",
                "ceiling",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"limits":{"max_depth":5}}),
                "invalid_params",
                "limits.max_depth",
            ),
            (
                "root/open",
                json!({"handle":ROOT_HANDLE,"limits":{"max_children":33}}),
                "invalid_params",
                "limits.max_children",
            ),
            (
                "spawn",
                spawn("s_000000000000", Some(ROOT_HANDLE)),
                "session_not_found",
                "",
            ),
            (
                "spawn",
                spawn(&root, None),
                "invalid_params",
                "parent_handle",
            ),
            (
                "spawn",
                spawn("r_000000000000", Some(ROOT_HANDLE)),
                "root_not_found",
                "",
            ),
            (
                "spawn",
                spawn(&root, Some(B_HANDLE)),
                "invalid_handle",
                "parent_handle",
            ),
            // Fix round 1 #7: the root's existence is checked before its
            // handle, even a malformed one.
            (
                "spawn",
                spawn("r_000000000000", Some("h_short")),
                "root_not_found",
                "",
            ),
            (
                "spawn",
                spawn(&root, Some("h_short")),
                "invalid_handle",
                "parent_handle",
            ),
            // Fix round 1 #2: the parent's authentication comes before the
            // instructions file is read; an unreadable one does not win.
            (
                "spawn",
                {
                    let mut params = spawn(&root, Some(B_HANDLE));
                    params["instructions"] = json!({"path":"/nonexistent/via-o2/instructions.txt"});
                    params
                },
                "invalid_handle",
                "parent_handle",
            ),
        ];
        for (index, (method, params, kind, field)) in cases.iter().enumerate() {
            let reply = raw.exchange(&request(10 + index as u64, method, params))?;
            check(
                reply["error"]["data"]["kind"] == *kind
                    && (field.is_empty() || reply["error"]["data"]["field"] == *field),
                || format!("{method} {params}: expected {kind} {field}, got {reply}"),
            )?;
        }
        check(
            sandbox.count("SELECT count(*) FROM sessions")? == 0
                && sandbox.count("SELECT count(*) FROM roots")? == 1,
            || "a refused request wrote".to_owned(),
        )
    })
}

/// `via spawn --background` of a fake child of `parent` (a root or a
/// session), authorized by `parent_handle` read from a file.
fn spawn_under(
    sandbox: &Sandbox,
    evidence: &Evidence,
    (parent, parent_handle): (&str, &str),
    (prompt, handle): (&str, &str),
) -> Result<Value, ScenarioError> {
    let file = handle_file(sandbox, parent_handle)?;
    cli(
        sandbox,
        evidence,
        &format!("spawn_{prompt}"),
        &spawn_args(parent, &file, (prompt, handle)),
    )
}

fn spawn_args<'a>(
    parent: &'a str,
    file: &'a str,
    (prompt, handle): (&'a str, &'a str),
) -> Vec<&'a str> {
    vec![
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
        file,
        "--background",
        "--json",
    ]
}

/// `via close <session>` under `handle`.
fn close(
    sandbox: &Sandbox,
    evidence: &Evidence,
    name: &str,
    (session, handle): (&str, &str),
) -> Result<Value, ScenarioError> {
    cli(
        sandbox,
        evidence,
        name,
        &["close", session, "--handle", handle, "--json"],
    )
}

/// Roadmap O3 through C1: `via root open` with `--max-depth` and a
/// `--ceiling`; the ceiling refuses an unbounded child in the root's name;
/// a depth-2 child spawned with `--parent s_…`; plain `close` of a parent
/// with an open child is `children_open`; the parent's own mailbox and ack;
/// close results with `mailbox` and `open_children`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one tree's lifecycle keeps its steps and checks together"
)]
fn o3_session_parents_through_c1() -> TestResult {
    let scripts = [held(1, "p1"), completes(1, "c1")];
    scenario(
        "o3_session_parents",
        &fixture(&scripts),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let capped = cli(
                sandbox,
                evidence,
                "root_open_ceiling",
                &[
                    "root",
                    "open",
                    "--handle",
                    ROOT_HANDLE,
                    "--ceiling-bound",
                    "workspace_write",
                    "--ceiling-allow-dir",
                    "/via-o3/allowed",
                    "--json",
                ],
            )?;
            check(
                capped["ceiling"]
                    == json!({"mode":"workspace_write","extra_write_dirs":["/via-o3/allowed"],
                          "network":false}),
                || format!("unexpected ceiling: {capped}"),
            )?;
            let capped = text(&capped, "root_id")?;
            let file = handle_file(sandbox, ROOT_HANDLE)?;
            let error = refused(
                sandbox,
                evidence,
                "spawn_unbounded",
                &spawn_args(&capped, &file, ("x1", A_HANDLE)),
                "bound_exceeds_parent",
            )?;
            check(
                error["code"] == -32023
                    && error["data"]["field"] == "bound"
                    && error["data"]["dimension"] == "unstated"
                    && error["data"]["ancestor"] == capped.as_str(),
                || format!("unexpected bound refusal: {error}"),
            )?;
            let opened = root_open(sandbox, evidence, &["--max-depth", "2"])?;
            check(
                opened["limits"] == json!({"max_children":32,"max_depth":2})
                    && opened["ceiling"].is_null(),
                || format!("unexpected root receipt: {opened}"),
            )?;
            let root = text(&opened, "root_id")?;
            let parent = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("p1", A_HANDLE))?;
            let parent = text(&parent, "session_id")?;
            sandbox.await_gate("p1")?;
            let child = spawn_under(sandbox, evidence, (&parent, A_HANDLE), ("c1", B_HANDLE))?;
            check(
                child["parent"] == parent.as_str()
                    && child["root"] == root.as_str()
                    && child["depth"] == 2,
                || format!("unexpected depth-2 receipt: {child}"),
            )?;
            let child = text(&child, "session_id")?;
            // Depth 3 exceeds the root's `max_depth`.
            let file = handle_file(sandbox, B_HANDLE)?;
            let error = refused(
                sandbox,
                evidence,
                "spawn_too_deep",
                &spawn_args(&child, &file, ("g1", G_HANDLE)),
                "tree_limit",
            )?;
            check(
                error["data"]["limit"] == "max_depth" && error["data"]["max"] == 2,
                || format!("unexpected tree_limit: {error}"),
            )?;
            wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
            let error = refused(
                sandbox,
                evidence,
                "close_parent_open",
                &["close", &parent, "--handle", A_HANDLE, "--json"],
                "children_open",
            )?;
            check(
                error["code"] == -32026 && error["data"]["open_children"] == 1,
                || format!("unexpected children_open: {error}"),
            )?;
            let page = mailbox(sandbox, evidence, "mailbox_parent", &parent, &[])?;
            check(
                page["parent"] == parent.as_str()
                    && page["head"] == 1
                    && notices(&page)? == [(child.clone(), 1, "completed".to_owned(), 0)],
                || format!("unexpected parent mailbox: {page}"),
            )?;
            let acked = ack(sandbox, evidence, "ack_parent", (&parent, 1, A_HANDLE))?;
            check(acked["pending"] == 0, || format!("unexpected ack: {acked}"))?;
            // The root's handle authorizes its grandchild.
            let closed = close(sandbox, evidence, "close_child", (&child, ROOT_HANDLE))?;
            check(
                closed["state"] == "closed"
                    && closed["mailbox"] == json!({"head":0,"acked_through":0,"pending":0})
                    && closed["open_children"] == 0,
                || format!("unexpected child close result: {closed}"),
            )?;
            sandbox.release_gate("p1").map_err(infra)?;
            wait(sandbox, evidence, &format!("{parent}/1"), "completed")?;
            let closed = close(sandbox, evidence, "close_parent", (&parent, A_HANDLE))?;
            check(
                closed["state"] == "closed"
                    && closed["mailbox"] == json!({"head":1,"acked_through":1,"pending":0})
                    && closed["open_children"] == 0,
                || format!("unexpected parent close result: {closed}"),
            )?;
            let status = cli(
                sandbox,
                evidence,
                "status_child",
                &["status", &child, "--json"],
            )?;
            check(
                status["parent"] == parent.as_str()
                    && status["root"] == root.as_str()
                    && status["depth"] == 2,
                || format!("unexpected grandchild status: {status}"),
            )?;
            notices_match_terminals(sandbox)
        },
    )
}

/// Ownership §8.6, roadmap O3: `daemon stop --force` closes a parent with
/// unfinished work although it has an open child. After a restart the
/// child stays controllable through the closed parent's handle, its
/// notices still append to the parent's mailbox, no child can be spawned
/// under the parent, and the parent's close result reports its open child.
#[test]
fn o3_a_forced_stop_closes_a_parent_over_its_open_child() -> TestResult {
    let scripts = [held(1, "p1"), completes(1, "c1"), completes(2, "c2")];
    scenario("o3_forced_stop", &fixture(&scripts), |sandbox, evidence| {
        let daemon = Daemon::start(sandbox, evidence)?;
        let root = text(
            &root_open(sandbox, evidence, &["--max-depth", "2"])?,
            "root_id",
        )?;
        let parent = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("p1", A_HANDLE))?;
        let parent = text(&parent, "session_id")?;
        sandbox.await_gate("p1")?;
        let child = spawn_under(sandbox, evidence, (&parent, A_HANDLE), ("c1", B_HANDLE))?;
        let child = text(&child, "session_id")?;
        wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
        daemon.shutdown()?;
        let _daemon = Daemon::start(sandbox, evidence)?;
        let states = |name: &str| -> Result<(Value, Value), ScenarioError> {
            let parent = cli(
                sandbox,
                evidence,
                &format!("{name}_parent"),
                &["status", &parent, "--json"],
            )?;
            let child = cli(
                sandbox,
                evidence,
                &format!("{name}_child"),
                &["status", &child, "--json"],
            )?;
            Ok((parent["state"].clone(), child["state"].clone()))
        };
        let (parent_state, child_state) = states("status_restarted")?;
        check(parent_state == "closed" && child_state == "idle", || {
            format!("after the forced stop: parent {parent_state}, child {child_state}")
        })?;
        let closed = close(sandbox, evidence, "close_result_open", (&parent, A_HANDLE))?;
        check(
            closed["state"] == "closed" && closed["open_children"] == 1,
            || format!("the forced close result hides its open child: {closed}"),
        )?;
        cli(
            sandbox,
            evidence,
            "resume_child",
            &[
                "resume", &child, "--prompt", "c2", "--handle", A_HANDLE, "--json",
            ],
        )?;
        wait(sandbox, evidence, &format!("{child}/2"), "completed")?;
        let page = mailbox(sandbox, evidence, "mailbox_parent", &parent, &[])?;
        check(
            notices(&page)?
                == [
                    (child.clone(), 1, "completed".to_owned(), 0),
                    (child.clone(), 2, "completed".to_owned(), 0),
                ],
            || format!("a notice missing after the parent closed: {page}"),
        )?;
        let file = handle_file(sandbox, A_HANDLE)?;
        let error = refused(
            sandbox,
            evidence,
            "spawn_under_closed",
            &spawn_args(&parent, &file, ("g1", G_HANDLE)),
            "session_closed",
        )?;
        check(error["data"]["field"] == "parent", || {
            format!("unexpected session_closed: {error}")
        })?;
        close(sandbox, evidence, "close_child", (&child, A_HANDLE))?;
        let closed = close(sandbox, evidence, "close_result_none", (&parent, A_HANDLE))?;
        check(closed["open_children"] == 0, || {
            format!("the close result's open_children is stale: {closed}")
        })?;
        notices_match_terminals(sandbox)
    })
}

/// Ownership §6.1, roadmap O3: at `harness_processes.limit` 1 a parent's
/// running turn holds the only slot; a `wait` on its queued child, and a
/// tree `wait` of the parent (O4, §3.7), time out, and the child runs once
/// the parent's turn ends, which settles the parent's subtree.
#[test]
fn o3_one_harness_process_slot_runs_the_child_after_the_parent() -> TestResult {
    let scripts = [held(1, "p1"), completes(1, "c1")];
    scenario("o3_one_slot", &fixture(&scripts), |sandbox, evidence| {
        let config = sandbox.state.join("daemon.json");
        fs::write(&config, r#"{"harness_processes":{"limit":1}}"#).map_err(infra)?;
        fs::set_permissions(&config, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .map_err(infra)?;
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = text(
            &root_open(sandbox, evidence, &["--max-depth", "2"])?,
            "root_id",
        )?;
        let parent = spawn_under(sandbox, evidence, (&root, ROOT_HANDLE), ("p1", A_HANDLE))?;
        let parent = text(&parent, "session_id")?;
        sandbox.await_gate("p1")?;
        let child = spawn_under(sandbox, evidence, (&parent, A_HANDLE), ("c1", B_HANDLE))?;
        let child = text(&child, "session_id")?;
        let status = cli(
            sandbox,
            evidence,
            "daemon_status",
            &["daemon", "status", "--json"],
        )?;
        check(status["harness_processes"]["limit"] == 1, || {
            format!("the slot limit was not applied: {status}")
        })?;
        refused(
            sandbox,
            evidence,
            "wait_child_starved",
            &[
                "wait",
                &format!("{child}/1"),
                "--timeout-ms",
                "1000",
                "--json",
            ],
            "wait_timeout",
        )?;
        // The tree-settled form (O4): the parent's subtree is its queued
        // child; its own running turn is not in it.
        let error = refused(
            sandbox,
            evidence,
            "wait_tree_starved",
            &["wait", &parent, "--tree", "--timeout-ms", "1000", "--json"],
            "wait_timeout",
        )?;
        check(
            error["data"]["queued"] == 1 && error["data"]["running"] == 0,
            || format!("unexpected tree wait_timeout: {error}"),
        )?;
        let queued = cli(
            sandbox,
            evidence,
            "status_child_queued",
            &["status", &child, "--json"],
        )?;
        check(queued["turns"][0]["state"] == "queued", || {
            format!("the child ran without a slot: {queued}")
        })?;
        sandbox.release_gate("p1").map_err(infra)?;
        wait(sandbox, evidence, &format!("{parent}/1"), "completed")?;
        let settled = cli(
            sandbox,
            evidence,
            "wait_tree_settled",
            &["wait", &parent, "--tree", "--timeout-ms", "15000", "--json"],
        )?;
        check(
            settled["settled"] == true && settled["latest"]["completed"] == 1,
            || format!("unexpected settled tree wait: {settled}"),
        )?;
        wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
        notices_match_terminals(sandbox)
    })
}

/// The fake's profile with every bound mode and network control.
fn bounded_profile() -> Value {
    let unsupported = json!({"support":"unsupported","reason":"no"});
    json!({"capabilities": {
        "verbs": {"spawn":{"support":"native"},"resume":{"support":"native"},
                  "steer":unsupported,"cancel":{"support":"native"},
                  "close":{"support":"native"}},
        "params": {"instructions":unsupported,"output_schema":unsupported,
                   "effort":unsupported,"max_steps":unsupported},
        "bounds": ["read_only","workspace_write","full"], "network_control": true,
        "recover": unsupported, "usage": {"tokens":"turn","cost":"unavailable"}
    }})
}

/// `script` matched only by a start request that carries `bound`: a turn
/// started with any other bound finds no script and fails.
fn with_bound(mut script: Value, bound: &Value) -> Value {
    script["expected_request"]["bound"] = bound.clone();
    script
}

/// Roadmap O3, transitivity (ownership §4, "accepted turns are not
/// re-checked"): child C has turn 1 running and turn 2 queued, both
/// frozen at `full`, when its parent P narrows to `read_only`. New wider
/// receipts under P are refused in P's name, while C's two turns keep
/// their `full` bound: each starts with exactly that bound (the fake has
/// no script for any other) and completes. A bound clamped at dispatch,
/// or a turn refused at dispatch, fails this test.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one narrowing keeps its running and queued turns together"
)]
fn o3_accepted_turns_keep_their_frozen_bound_across_a_narrowing() -> TestResult {
    let full = json!({"mode":"full","extra_write_dirs":[],"network":true});
    let read_only = json!({"mode":"read_only","extra_write_dirs":[],"network":false});
    let scripts = [
        with_bound(completes(1, "p1"), &full),
        with_bound(completes(2, "p2"), &read_only),
        with_bound(held(1, "c1"), &full),
        with_bound(completes(2, "c2"), &full),
    ];
    let fixture = json!({"profile": bounded_profile(), "scripts": scripts});
    scenario("o3_frozen_bounds", &fixture, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = text(
            &root_open(sandbox, evidence, &["--max-depth", "3"])?,
            "root_id",
        )?;
        let wide = ["--bound", "full", "--network"];
        let root_file = handle_file(sandbox, ROOT_HANDLE)?;
        let mut args = spawn_args(&root, &root_file, ("p1", A_HANDLE));
        args.extend(wide);
        let parent = text(&cli(sandbox, evidence, "spawn_p1", &args)?, "session_id")?;
        wait(sandbox, evidence, &format!("{parent}/1"), "completed")?;
        let parent_file = handle_file(sandbox, A_HANDLE)?;
        let mut args = spawn_args(&parent, &parent_file, ("c1", B_HANDLE));
        args.extend(wide);
        let child = text(&cli(sandbox, evidence, "spawn_c1", &args)?, "session_id")?;
        sandbox.await_gate("c1")?;
        let queued = cli(
            sandbox,
            evidence,
            "resume_c2",
            &[
                "resume", &child, "--prompt", "c2", "--handle", B_HANDLE, "--json",
            ],
        )?;
        check(
            queued["state"] == "queued" && queued["effective"]["bound"] == full,
            || format!("unexpected queued receipt: {queued}"),
        )?;
        // P narrows while C/1 runs and C/2 waits.
        cli(
            sandbox,
            evidence,
            "narrow_p",
            &[
                "resume",
                &parent,
                "--prompt",
                "p2",
                "--bound",
                "read_only",
                "--handle",
                A_HANDLE,
                "--json",
            ],
        )?;
        wait(sandbox, evidence, &format!("{parent}/2"), "completed")?;
        let error = refused(
            sandbox,
            evidence,
            "resume_c3_refused",
            &[
                "resume", &child, "--prompt", "c3", "--handle", B_HANDLE, "--json",
            ],
            "bound_exceeds_parent",
        )?;
        check(
            error["data"]["dimension"] == "mode" && error["data"]["ancestor"] == parent.as_str(),
            || format!("unexpected resume refusal: {error}"),
        )?;
        let child_file = handle_file(sandbox, B_HANDLE)?;
        let mut args = spawn_args(&child, &child_file, ("g1", G_HANDLE));
        args.extend(wide);
        let error = refused(
            sandbox,
            evidence,
            "spawn_g1_refused",
            &args,
            "bound_exceeds_parent",
        )?;
        check(
            error["data"]["dimension"] == "mode" && error["data"]["ancestor"] == parent.as_str(),
            || format!("unexpected spawn refusal: {error}"),
        )?;
        let status = cli(
            sandbox,
            evidence,
            "status_child",
            &["status", &child, "--json"],
        )?;
        check(
            status["active_turn"]["n"] == 1
                && status["active_turn"]["state"] == "running"
                && status["queue"][0]["n"] == 2
                && status["queue"][0]["effective"]["bound"] == full,
            || format!("the accepted turns changed: {status}"),
        )?;
        sandbox.release_gate("c1").map_err(infra)?;
        for n in [1, 2] {
            let envelope = wait(sandbox, evidence, &format!("{child}/{n}"), "completed")?;
            check(envelope["bound"]["effective"] == full, || {
                format!("turn {n} did not keep its frozen bound: {envelope}")
            })?;
        }
        notices_match_terminals(sandbox)
    })
}

/// A fake turn `turn` with prompt `prompt` that takes one steer before it
/// completes.
fn steered(turn: u32, prompt: &str) -> Value {
    let vendor_turn = format!("fake-turn-{turn}");
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor_turn}},
        {"action":"expect_request","expected":{"type":"steer"}},
        {"action":"emit","message":{"type":"steer_delivered","id":3,"vendor_turn_id":vendor_turn}},
        {"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor_turn,
         "status":"completed","final_text":"done","stop_reason":"end_turn"}}]})
}

/// A fake turn `turn` with prompt `prompt` that runs until it is
/// interrupted.
fn interruptible(turn: u32, prompt: &str) -> Value {
    let vendor_turn = format!("fake-turn-{turn}");
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor_turn}},
        {"action":"expect_request","expected":{"type":"interrupt"}},
        {"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor_turn,
         "status":"interrupted","final_text":"","stop_reason":"interrupted"}}]})
}

/// Ownership §2, §6.2, roadmap O3: a depth-4 lifecycle. A chain root → S1
/// → S2 → S3 → S4 at `max_depth` 4. Each ancestor's handle (S3, S2, S1,
/// then the root) resumes S4, steers its running turn (delivered) and
/// cancels another running turn; S1's handle closes it, and S3's, S2's
/// and the root's return the same close result. A sibling branch's handle and S4's own
/// handle on its parent are `invalid_handle`; a spawn at depth 5 is
/// `tree_limit`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one chain's authority matrix keeps its steps together"
)]
fn o3_a_depth_four_chain_under_every_ancestor_handle() -> TestResult {
    const H1: &str = "h_111111111111111111111111111111111111111111A";
    const H2: &str = "h_222222222222222222222222222222222222222222A";
    const H3: &str = "h_333333333333333333333333333333333333333333A";
    const H4: &str = "h_444444444444444444444444444444444444444444A";
    const HX: &str = "h_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXA";
    let ancestors = [H3, H2, H1, ROOT_HANDLE];
    let mut scripts = vec![
        completes(1, "s1"),
        completes(1, "s2"),
        completes(1, "s3"),
        completes(1, "d0"),
        completes(1, "x1"),
    ];
    for (index, turn) in (0..ancestors.len()).zip((2_u32..).step_by(2)) {
        scripts.push(steered(turn, &format!("steer{index}")));
        scripts.push(interruptible(turn + 1, &format!("hold{index}")));
    }
    let fixture = json!({"profile": steer_profile(), "scripts": scripts});
    scenario("o3_depth_four", &fixture, |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let root = text(
            &root_open(sandbox, evidence, &["--max-depth", "4"])?,
            "root_id",
        )?;
        let mut parent = (root.clone(), ROOT_HANDLE);
        let mut chain = Vec::new();
        for (prompt, handle) in [("s1", H1), ("s2", H2), ("s3", H3), ("d0", H4)] {
            let receipt = spawn_under(sandbox, evidence, (&parent.0, parent.1), (prompt, handle))?;
            let session = text(&receipt, "session_id")?;
            wait(sandbox, evidence, &format!("{session}/1"), "completed")?;
            chain.push((session.clone(), receipt["depth"].clone()));
            parent = (session, handle);
        }
        check(
            chain
                .iter()
                .map(|(_, depth)| depth.clone())
                .collect::<Vec<_>>()
                == [json!(1), json!(2), json!(3), json!(4)],
            || format!("unexpected depths: {chain:?}"),
        )?;
        let s1 = chain[0].0.clone();
        let s3 = chain[2].0.clone();
        let s4 = chain[3].0.clone();
        for (index, (handle, turn)) in ancestors.iter().zip((2_u32..).step_by(2)).enumerate() {
            let prompt = format!("steer{index}");
            cli(
                sandbox,
                evidence,
                &format!("resume_{prompt}"),
                &[
                    "resume", &s4, "--prompt", &prompt, "--handle", handle, "--json",
                ],
            )?;
            await_count(
                sandbox,
                &format!(
                    "SELECT count(*) FROM turns WHERE session_id='{s4}' AND number={turn} \
                     AND accepted_at IS NOT NULL"
                ),
                1,
            )?;
            let steer = cli(
                sandbox,
                evidence,
                &format!("steer_{index}"),
                &["steer", &s4, "--text", "more", "--handle", handle, "--json"],
            )?;
            check(steer["delivery"] == "injected", || {
                format!("ancestor {index} did not steer: {steer}")
            })?;
            wait(sandbox, evidence, &format!("{s4}/{turn}"), "completed")?;
            let prompt = format!("hold{index}");
            cli(
                sandbox,
                evidence,
                &format!("resume_{prompt}"),
                &[
                    "resume", &s4, "--prompt", &prompt, "--handle", handle, "--json",
                ],
            )?;
            await_count(
                sandbox,
                &format!(
                    "SELECT count(*) FROM turns WHERE session_id='{s4}' AND number={} \
                     AND accepted_at IS NOT NULL",
                    turn + 1
                ),
                1,
            )?;
            let cancelled = cli(
                sandbox,
                evidence,
                &format!("cancel_{index}"),
                &["cancel", &s4, "--handle", handle, "--json"],
            )?;
            check(cancelled["turn"] == format!("{s4}/{}", turn + 1), || {
                format!("ancestor {index} did not cancel: {cancelled}")
            })?;
            wait(
                sandbox,
                evidence,
                &format!("{s4}/{}", turn + 1),
                "cancelled",
            )?;
        }
        // Outside the subtree: a sibling branch under S1, and S4 on its
        // own parent.
        let x = spawn_under(sandbox, evidence, (&s1, H1), ("x1", HX))?;
        wait(
            sandbox,
            evidence,
            &format!("{}/1", text(&x, "session_id")?),
            "completed",
        )?;
        for (name, target, handle) in [("x", &s4, HX), ("own_on_parent", &s3, H4)] {
            for (verb, args) in [
                (
                    "resume",
                    vec![
                        "resume", target, "--prompt", "z", "--handle", handle, "--json",
                    ],
                ),
                (
                    "steer",
                    vec!["steer", target, "--text", "z", "--handle", handle, "--json"],
                ),
                (
                    "cancel",
                    vec!["cancel", target, "--handle", handle, "--json"],
                ),
                ("close", vec!["close", target, "--handle", handle, "--json"]),
            ] {
                refused(
                    sandbox,
                    evidence,
                    &format!("{name}_{verb}"),
                    &args,
                    "invalid_handle",
                )?;
            }
        }
        let file = handle_file(sandbox, H4)?;
        let error = refused(
            sandbox,
            evidence,
            "spawn_depth_five",
            &spawn_args(&s4, &file, ("d5", HX)),
            "tree_limit",
        )?;
        check(
            error["data"]["limit"] == "max_depth" && error["data"]["max"] == 4,
            || format!("unexpected depth-5 refusal: {error}"),
        )?;
        let closed = close(sandbox, evidence, "close_s1", (&s4, H1))?;
        check(
            closed["state"] == "closed" && closed["open_children"] == 0,
            || format!("S1's handle did not close S4: {closed}"),
        )?;
        // Every other ancestor's close returns the same result.
        for (name, handle) in [
            ("close_s3", H3),
            ("close_s2", H2),
            ("close_root", ROOT_HANDLE),
        ] {
            let again = close(sandbox, evidence, name, (&s4, handle))?;
            check(again == closed, || format!("{name} returned {again}"))?;
        }
        notices_match_terminals(sandbox)
    })
}

/// A fake script for turn 1 of `prompt`: accepted, then the agent hangs
/// until Core's deadline ends the turn.
fn hangs(prompt: &str) -> Value {
    json!({"expected_request":{"type":"start","turn":1,"prompt":prompt},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":"fake-turn-1"}},
        {"action":"hang"}]})
}

/// Roadmap O5 (ownership §6.3): a running child ends `failed(deadline_tree)`
/// with `cancel` filled when its tree's deadline is earlier than its own
/// wall deadline, and `deadline_wall` when its own is earlier; the root's
/// receipt gives its `deadline_at` and the child's receipt the same
/// `effective.tree_deadline_at`; the notice carries the class. A smoke test
/// on real time, with margins for a slow host: the deterministic coverage
/// is the Engine's paused-clock test.
#[test]
fn o5_a_running_child_is_clamped_to_its_tree_deadline() -> TestResult {
    let scripts = [hangs("tree"), hangs("wall")];
    scenario("o5_clamp", &fixture(&scripts), |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let file = handle_file(sandbox, ROOT_HANDLE)?;
        let mut children = Vec::new();
        for (prompt, tree_ms, handle, wall) in [
            ("tree", "8000", A_HANDLE, None),
            ("wall", "600000", B_HANDLE, Some("1500")),
        ] {
            let root = cli(
                sandbox,
                evidence,
                &format!("root_open_{prompt}"),
                &[
                    "root",
                    "open",
                    "--handle",
                    ROOT_HANDLE,
                    "--deadline-ms",
                    tree_ms,
                    "--json",
                ],
            )?;
            let root_id = text(&root, "root_id")?;
            let deadline_at = text(&root, "deadline_at")?;
            let mut args = vec![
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
                &root_id,
                "--parent-handle-file",
                &file,
                "--background",
                "--json",
            ];
            if let Some(wall) = wall {
                args.extend(["--wall-ms", wall]);
            }
            let receipt = cli(sandbox, evidence, &format!("spawn_{prompt}"), &args)?;
            check(
                receipt["effective"]["tree_deadline_at"] == deadline_at.as_str(),
                || format!("{prompt}: tree_deadline_at is not {deadline_at}: {receipt}"),
            )?;
            children.push((prompt, root_id, text(&receipt, "turn")?));
        }
        for (prompt, root_id, address) in &children {
            let envelope = wait(sandbox, evidence, address, "failed")?;
            let class = if *prompt == "tree" {
                "deadline_tree"
            } else {
                "deadline_wall"
            };
            check(
                envelope["failure"]["class"] == class && envelope["cancel"].is_object(),
                || format!("{prompt}: expected {class} with cancel: {envelope}"),
            )?;
            let page = mailbox(
                sandbox,
                evidence,
                &format!("mailbox_{prompt}"),
                root_id,
                &[],
            )?;
            check(
                page["notices"].as_array().map(Vec::len) == Some(1)
                    && page["notices"][0]["failure_class"] == class,
                || format!("{prompt}: expected one {class} notice: {page}"),
            )?;
        }
        notices_match_terminals(sandbox)
    })
}

/// One scripted reply of [`fake_daemon`]: the page a `mailbox` request
/// gets, or `None` to hold that request without a reply.
type Reply = Option<Value>;

/// A stand-in daemon on the sandbox's socket that serves one `mailbox`
/// request per connection, as the CLI sends them: it answers `hello` and
/// `daemon/status` (the sandbox's Store path) and then the request with the
/// next scripted page. Each request's params go to the returned channel. A
/// `None` reply holds that request open until the CLI goes away.
fn fake_daemon(
    sandbox: &Sandbox,
    replies: Vec<Reply>,
) -> Result<std::sync::mpsc::Receiver<Value>, ScenarioError> {
    use std::io::{BufRead as _, Write as _};
    let listener =
        std::os::unix::net::UnixListener::bind(sandbox.runtime.join("via.sock")).map_err(infra)?;
    listener.set_nonblocking(true).map_err(infra)?;
    let store_path = sandbox.state.join("store.sqlite3");
    let (sent, received) = std::sync::mpsc::channel();
    thread::spawn(move || -> Result<(), String> {
        let text = |error: std::io::Error| error.to_string();
        for reply in replies {
            let deadline = Instant::now() + Duration::from_secs(10);
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return Err("the CLI never connected".to_owned());
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error.to_string()),
                }
            };
            stream.set_nonblocking(false).map_err(text)?;
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .map_err(text)?;
            let mut reader = std::io::BufReader::new(stream.try_clone().map_err(text)?);
            let mut writer = stream;
            let mut request = |line: &mut String| -> Result<Value, String> {
                line.clear();
                reader.read_line(line).map_err(text)?;
                serde_json::from_str(line).map_err(|error| error.to_string())
            };
            let mut line = String::new();
            let mut answer = |id: &Value, result: &Value| {
                let reply = json!({"jsonrpc":"2.0","id":id,"result":result});
                writer
                    .write_all(format!("{reply}\n").as_bytes())
                    .map_err(text)
            };
            // The CLI's handshake, in order, answered as the real
            // server answers it (`server/dispatch.rs`).
            let hello = request(&mut line)?;
            if hello["method"] != "hello" {
                return Err(format!("not a hello request: {hello}"));
            }
            let pid = std::process::id();
            answer(
                &hello["id"],
                &json!({"api_version":1,"daemon_version":env!("CARGO_PKG_VERSION"),
                    "daemon_pid":pid,"deprecations":[]}),
            )?;
            let status = request(&mut line)?;
            if status["method"] != "daemon/status" {
                return Err(format!("not a daemon/status request: {status}"));
            }
            answer(&status["id"], &json!({"store_path":store_path}))?;
            let mailbox = request(&mut line)?;
            if mailbox["method"] != "mailbox" {
                return Err(format!("not a mailbox request: {mailbox}"));
            }
            sent.send(mailbox["params"].clone())
                .map_err(|error| error.to_string())?;
            if let Some(page) = reply {
                answer(&mailbox["id"], &page)?;
            } else {
                // Held: the CLI's exit closes the connection. Safe to
                // ignore: its end is all this waits for.
                line.clear();
                let _ = reader.read_line(&mut line);
            }
        }
        Ok(())
    });
    Ok(received)
}

/// Bead via-haz #3 (ownership §3.5, C1 §3.16): `via mailbox --follow`
/// long-polls from each page's `next_after` and writes only the pages that
/// have notices. Against a scripted daemon that answers as Core does: the
/// first poll, sent without `after`, is cut at its bound before its Store
/// read (`next_after` null, which Core returns only for an omitted
/// `after`), so the next poll reads from the default again; then two pages
/// of one notice each (`--limit 1`), a poll that ends empty at its bound,
/// a delivery, and Ctrl-C while a poll is pending, which exits 130 with
/// every written page whole. An explicit `"after": null` reads the default
/// as an omitted `after` does (`MailboxParams`), so the two are compared
/// as equal.
#[test]
fn o6_mailbox_follow_pages_waits_restarts_from_the_default_and_exits_on_ctrl_c() -> TestResult {
    // No daemon runs, so there is no scenario evidence to collect: the
    // follow's output goes to the sandbox.
    let sandbox = Sandbox::new(&fixture(&[]))?;
    let dir = sandbox
        .fixture
        .parent()
        .ok_or("sandbox has no root")?
        .to_owned();
    let root = "r_9c2kq7m1zt4a";
    let child = "s_7f3k9q2mzr4c";
    let notice = |seq: u64| {
        json!({"seq":seq,"child":child,"turn":format!("{child}/{seq}"),"label":null,
               "state":"completed","revision":0,"failure_class":null,"stop_reason":"end_turn",
               "cleanup":null,"ended_at":"2026-11-13T00:00:00.000Z",
               "auto_declined_requests_total":0,"warnings":[]})
    };
    let page = |notices: Vec<Value>, next_after: Value, head: Value, acked: Value, more: bool| {
        json!({"parent":root,"notices":notices,"next_after":next_after,"head":head,
               "acked_through":acked,"more":more})
    };
    let pages = [
        // The first read, from the default, was still pending at the
        // bound: no cursor.
        page(vec![], Value::Null, Value::Null, Value::Null, true),
        // From the default (`acked_through` 1).
        page(vec![notice(2)], json!(2), json!(3), json!(1), true),
        page(vec![notice(3)], json!(3), json!(3), json!(1), false),
        // The bound passed with nothing new.
        page(vec![], json!(3), json!(3), json!(1), false),
        page(vec![notice(4)], json!(4), json!(4), json!(1), false),
    ];
    let run = || -> Result<(), ScenarioError> {
        let mut replies: Vec<Reply> = pages.iter().cloned().map(Some).collect();
        replies.push(None);
        let requests = fake_daemon(&sandbox, replies)?;
        let out = dir.join("follow.stdout");
        let mut command = sandbox.command();
        command
            .args([
                "mailbox",
                root,
                "--follow",
                "--limit",
                "1",
                "--wait-ms",
                "300",
                "--json",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(fs::File::create(&out).map_err(infra)?)
            .stderr(fs::File::create(dir.join("follow.stderr")).map_err(infra)?);
        let mut follow = Reaped(command.spawn().map_err(infra)?);
        let mut sent = Vec::new();
        while sent.len() < pages.len() + 1 {
            sent.push(
                requests
                    .recv_timeout(Duration::from_secs(10))
                    .map_err(|_| failure(format!("the follow sent only {sent:?}")))?,
            );
        }
        let status = interrupt(&mut follow)?;
        let base = json!({"parent":root,"limit":1,"wait_ms":300});
        let after = |seq: u64| {
            let mut params = base.clone();
            params["after"] = json!(seq);
            params
        };
        let expected = vec![
            base.clone(),
            base.clone(),
            after(2),
            after(3),
            after(3),
            after(4),
        ];
        let sent: Vec<Value> = sent
            .into_iter()
            .map(|mut params| {
                if params["after"].is_null()
                    && let Some(members) = params.as_object_mut()
                {
                    members.remove("after");
                }
                params
            })
            .collect();
        check(sent == expected, || {
            format!("the follow sent {sent:#?}, expected {expected:#?}")
        })?;
        let written: Vec<Value> = fs::read_to_string(&out)
            .map_err(infra)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()
            .map_err(infra)?;
        let with_notices = vec![pages[1].clone(), pages[2].clone(), pages[4].clone()];
        check(
            status.code() == Some(130) && written == with_notices,
            || format!("follow ended {status} after writing {written:#?}"),
        )
    };
    run().map_err(|error| error.to_string().into())
}

/// Sends Ctrl-C (SIGINT) to `child` and waits up to 10 s for its exit.
fn interrupt(child: &mut Reaped) -> Result<std::process::ExitStatus, ScenarioError> {
    let pid = rustix::process::Pid::from_raw(i32::try_from(child.0.id()).map_err(infra)?)
        .ok_or_else(|| infra("the CLI has no pid"))?;
    rustix::process::kill_process(pid, rustix::process::Signal::INT).map_err(infra)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.0.try_wait().map_err(infra)? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            return Err(ScenarioError::Timeout(
                "the CLI kept running after Ctrl-C".to_owned(),
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Kills and reaps a CLI child left running by a failed scenario.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        // Safe to ignore: the child may have exited already.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Bead via-haz #4 (ownership §3.5, C1 §3.16): a mailbox page stops at
/// 1 MiB encoded before it reaches `limit`, and paging on from each
/// `next_after` returns every notice once, in `seq` order. The Store gets
/// 300 notices of 4,090 bytes (4 KiB is a notice's bound) beside the one
/// real notice, written while the daemon is stopped, so `--limit 1000`
/// would be over 1 MiB without the cut.
#[test]
fn o6_a_mailbox_page_stops_at_one_mebibyte_and_pages_on() -> TestResult {
    const PAGE_MAX: usize = 1024 * 1024;
    const EXTRA: i64 = 300;
    scenario(
        "o6_mailbox_page_cut",
        &fixture(&[completes(1, "big")]),
        |sandbox, evidence| {
            let daemon = Daemon::start(sandbox, evidence)?;
            let root = text(&root_open(sandbox, evidence, &[])?, "root_id")?;
            let child = text(
                &spawn_child(sandbox, evidence, (&root, "big", A_HANDLE))?,
                "session_id",
            )?;
            wait(sandbox, evidence, &format!("{child}/1"), "completed")?;
            daemon.shutdown()?;
            // Revisions 1..=300 of the child's turn 1, each its own notice.
            let mut store =
                rusqlite::Connection::open(sandbox.state.join("store.sqlite3")).map_err(infra)?;
            let batch = store.transaction().map_err(infra)?;
            for revision in 1..=EXTRA {
                let shaped = |pad: String| {
                    json!({"child":child,"turn":format!("{child}/1"),
                        "state":"unknown","revision":revision,"pad":pad})
                    .to_string()
                };
                let notice = shaped("x".repeat(4090 - shaped(String::new()).len()));
                batch
                    .execute(
                        "INSERT INTO mail(owner,seq,child,turn,revision,notice,at_ms)
                         VALUES (?1,?2,?3,1,?4,?5,0)",
                        rusqlite::params![root, revision + 1, child, revision, notice],
                    )
                    .map_err(infra)?;
            }
            batch
                .execute(
                    "UPDATE roots SET mail_head=?2 WHERE id=?1",
                    rusqlite::params![root, EXTRA + 1],
                )
                .map_err(infra)?;
            batch.commit().map_err(infra)?;
            drop(store);
            let _daemon = Daemon::start(sandbox, evidence)?;
            let mut seqs = Vec::new();
            let mut after = 0_u64;
            let mut sizes = Vec::new();
            loop {
                let page = mailbox(
                    sandbox,
                    evidence,
                    &format!("page_after_{after}"),
                    &root,
                    &["--after", &after.to_string(), "--limit", "1000"],
                )?;
                let size = serde_json::to_vec(&page).map_err(infra)?.len();
                let got: Vec<u64> = page["notices"]
                    .as_array()
                    .ok_or_else(|| failure(format!("no notices in page after {after}")))?
                    .iter()
                    .filter_map(|notice| notice["seq"].as_u64())
                    .collect();
                check(size <= PAGE_MAX && !got.is_empty(), || {
                    format!("page after {after}: {size} bytes, {} notices", got.len())
                })?;
                check(page["next_after"] == got[got.len() - 1], || {
                    format!("page after {after}: next_after is not its last seq")
                })?;
                sizes.push((got.len(), size));
                seqs.extend(got);
                after = page["next_after"].as_u64().unwrap_or(u64::MAX);
                if page["more"] != true {
                    break;
                }
                check(sizes.len() < 10, || format!("too many pages: {sizes:?}"))?;
            }
            check(
                sizes.len() >= 2 && seqs == (1..=EXTRA.unsigned_abs() + 1).collect::<Vec<_>>(),
                || format!("pages {sizes:?} returned seqs {seqs:?}"),
            )
        },
    )
}
