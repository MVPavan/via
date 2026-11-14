//! `via mcp` (roadmap `docs/workstreams/mcp/roadmap.md` §M1) through the
//! real binary, a real daemon and Store, and the fake vendor: each read
//! tool's result against its C1 method's, the scope rule and node
//! validation, the standalone guard's process shapes (spec
//! `docs/specs/mcp.md` §2.4), socket contention and its counter, a held
//! stdout and stderr, a cancellation while stdout is a full pipe, and a
//! secrecy scan. In test builds, with the daemon's failpoints: a cancelled
//! wait releasing its registered waiter, a long wait's steps on fresh
//! connections, a drained unwatched read, and auto-started daemons reaped
//! after their idle exits.
//! The protocol, admission, deadline and drain cases also run in-process
//! with paused time (`src/mcp/tests.rs`).

#[path = "support/daemon.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod daemon;
#[cfg(feature = "test-failpoints")]
#[path = "support/failpoints.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod failpoints;
#[cfg(feature = "test-failpoints")]
#[path = "support/hits.rs"]
mod hits;
#[path = "support/outer_cleanup.rs"]
mod outer_cleanup;
#[path = "support/scenario.rs"]
mod scenario;
mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use daemon::{Daemon, Raw, Sandbox, TestResult, cli, collect_available, failure, infra, request};
use scenario::{ScenarioError, run_scenario};
use serde_json::{Value, json};
use support::evidence::Evidence;

const ROOT_HANDLE: &str = "h_RRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRRA";
const OTHER_HANDLE: &str = "h_OOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOOA";

/// Bound on one MCP reply.
const REPLY: Duration = Duration::from_secs(20);

// ----------------------------------------------------------------- support

fn turn_script(prompt: &str, extra: &[Value], gate: Option<&str>) -> Value {
    let vendor_turn = "fake-turn-1";
    let mut steps = vec![
        json!({"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor_turn}}),
    ];
    steps.extend_from_slice(extra);
    if let Some(name) = gate {
        steps.push(json!({"action":"gate","name":name}));
    }
    steps.push(
        json!({"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor_turn,
        "status":"completed","final_text":format!("{prompt} reply"),"stop_reason":"end_turn"}}),
    );
    json!({"expected_request":{"type":"start","turn":1,"prompt":prompt},"steps":steps})
}

/// Runs `body` against a sandbox whose fixture `fixture` builds from the
/// sandbox's own paths.
fn scenario(
    name: &str,
    fixture: impl FnOnce(&Sandbox) -> Value,
    body: impl FnOnce(&Sandbox, &Evidence) -> Result<(), ScenarioError>,
) -> TestResult {
    let sandbox = Sandbox::new(&json!({}))?;
    fs::write(&sandbox.fixture, serde_json::to_vec(&fixture(&sandbox))?)?;
    let evidence = Evidence::new(name, &sandbox.fake, &sandbox.fixture)?;
    run_scenario(
        evidence,
        // Each body records while its daemon runs: the CLI would start
        // another one after it.
        |evidence| body(&sandbox, evidence),
        |evidence| collect_available(evidence, &sandbox.state, &sandbox.teardown),
    )
    .require_pass()
}

/// [`scenario`] for a body that runs no turn, so no per-turn evidence
/// folder exists: the daemon, its Store and the records are still kept.
fn turnless(
    name: &str,
    body: impl FnOnce(&Sandbox, &Evidence) -> Result<(), ScenarioError>,
) -> TestResult {
    let sandbox = Sandbox::new(&json!({"scripts":[]}))?;
    let mut evidence = Evidence::new(name, &sandbox.fake, &sandbox.fixture)?;
    evidence.folders_expected = false;
    run_scenario(
        evidence,
        |evidence| body(&sandbox, evidence),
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
        let name = format!("events_{session}");
        let page = cli(sandbox, evidence, &name, &["events", &session, "--json"])?;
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

fn handle_file(sandbox: &Sandbox, handle: &str) -> Result<PathBuf, ScenarioError> {
    let path = sandbox
        .fixture
        .parent()
        .ok_or_else(|| infra("sandbox has no root"))?
        .join(format!("{handle}.handle"));
    fs::write(&path, handle).map_err(infra)?;
    Ok(path)
}

fn path_text(path: &Path) -> Result<String, ScenarioError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| infra("path is not UTF-8"))
}

fn root_open(
    sandbox: &Sandbox,
    evidence: &Evidence,
    name: &str,
    handle: &str,
) -> Result<String, ScenarioError> {
    let root = cli(
        sandbox,
        evidence,
        name,
        &[
            "root",
            "open",
            "--handle",
            handle,
            "--max-depth",
            "2",
            "--json",
        ],
    )?;
    text(&root, "root_id")
}

/// `via spawn --background`: under `parent` (with the root handle) when given.
fn spawn(
    sandbox: &Sandbox,
    evidence: &Evidence,
    prompt: &str,
    parent: Option<(&str, &Path)>,
    label: &str,
) -> Result<String, ScenarioError> {
    let mut args = vec![
        "spawn",
        "--harness",
        "fake",
        "--model",
        "fake",
        "--prompt",
        prompt,
        "--label",
        label,
        "--background",
        "--json",
    ];
    let file;
    if let Some((parent, handle)) = parent {
        file = path_text(handle)?;
        args.extend_from_slice(&["--parent", parent, "--parent-handle-file", &file]);
    }
    let receipt = cli(sandbox, evidence, &format!("spawn_{prompt}"), &args)?;
    text(&receipt, "session_id")
}

fn wait_done(
    sandbox: &Sandbox,
    evidence: &Evidence,
    session: &str,
) -> Result<Value, ScenarioError> {
    let envelope = cli(
        sandbox,
        evidence,
        &format!("wait_{session}"),
        &[
            "wait",
            &format!("{session}/1"),
            "--timeout-ms",
            "20000",
            "--json",
        ],
    )?;
    check(envelope["state"] == "completed", || {
        format!("{session} did not complete: {envelope}")
    })?;
    Ok(envelope)
}

/// One `via mcp` process with a scripted client on its stdio.
struct Mcp {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    /// Every stdout line and the stderr bytes, for the secrecy scan.
    transcript: Arc<Mutex<Vec<u8>>>,
    stderr: Option<thread::JoinHandle<Vec<u8>>>,
}

impl Mcp {
    fn spawn(mut command: Command) -> Result<Self, ScenarioError> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(infra)?;
        let stdout = child.stdout.take().ok_or_else(|| infra("no stdout"))?;
        let mut stderr = child.stderr.take().ok_or_else(|| infra("no stderr"))?;
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let (sender, lines) = mpsc::sync_channel(64);
        let kept = Arc::clone(&transcript);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if let Ok(mut kept) = kept.lock() {
                    kept.extend_from_slice(line.as_bytes());
                    kept.push(b'\n');
                }
                if sender.send(line).is_err() {
                    return;
                }
            }
        });
        let stderr = thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stderr, &mut bytes);
            bytes
        });
        Ok(Self {
            stdin: child.stdin.take(),
            child,
            lines,
            transcript,
            stderr: Some(stderr),
        })
    }

    /// `via mcp --node <node> --handle-file <file>` in `sandbox`.
    fn standalone(sandbox: &Sandbox, node: &str, handle: &Path) -> Result<Self, ScenarioError> {
        let mut command = sandbox.command();
        command
            .args(["mcp", "--node", node, "--handle-file"])
            .arg(handle);
        Self::spawn(command)
    }

    fn send(&mut self, message: &Value) -> Result<(), ScenarioError> {
        let stdin = self.stdin.as_mut().ok_or_else(|| infra("stdin closed"))?;
        writeln!(stdin, "{message}").map_err(infra)
    }

    fn recv(&mut self) -> Result<Value, ScenarioError> {
        let line = self
            .lines
            .recv_timeout(REPLY)
            .map_err(|_| ScenarioError::Timeout("no MCP reply in time".to_owned()))?;
        serde_json::from_str(&line).map_err(infra)
    }

    fn init(&mut self) -> Result<(), ScenarioError> {
        self.send(&json!({"jsonrpc":"2.0","id":0,"method":"initialize",
            "params":{"protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}}))?;
        let reply = self.recv()?;
        check(reply["result"]["protocolVersion"] == "2025-06-18", || {
            format!("initialize: {reply}")
        })?;
        self.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
    }

    /// A `tools/call` and its reply's `result`.
    fn call(&mut self, id: u64, name: &str, arguments: &Value) -> Result<Value, ScenarioError> {
        self.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}}))?;
        let reply = self.recv()?;
        check(reply["id"] == id, || format!("reply to {id}: {reply}"))?;
        Ok(reply["result"].clone())
    }

    /// A call's `structuredContent`, which must not be an error.
    fn read(&mut self, id: u64, name: &str, arguments: &Value) -> Result<Value, ScenarioError> {
        let result = self.call(id, name, arguments)?;
        check(result["isError"] == false, || {
            format!("{name} {arguments}: {result}")
        })?;
        let text = result["content"][0]["text"].as_str().unwrap_or_default();
        let structured = result["structuredContent"].clone();
        check(
            serde_json::from_str::<Value>(text).ok() == Some(structured.clone()),
            || format!("{name}: text block differs from structuredContent"),
        )?;
        Ok(structured)
    }

    /// A call's tool error `{kind, data}`.
    fn refused(&mut self, id: u64, name: &str, arguments: &Value) -> Result<Value, ScenarioError> {
        let result = self.call(id, name, arguments)?;
        check(result["isError"] == true, || {
            format!("{name} {arguments} succeeded: {result}")
        })?;
        Ok(result["structuredContent"]["error"].clone())
    }

    /// Closes stdin and returns the exit status and stderr.
    fn close(mut self) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), ScenarioError> {
        drop(self.stdin.take());
        let deadline = Instant::now() + REPLY;
        let status = loop {
            if let Some(status) = self.child.try_wait().map_err(infra)? {
                break status;
            }
            if Instant::now() >= deadline {
                return Err(ScenarioError::Timeout("via mcp did not exit".to_owned()));
            }
            thread::sleep(Duration::from_millis(5));
        };
        let stderr = self
            .stderr
            .take()
            .and_then(|stderr| stderr.join().ok())
            .unwrap_or_default();
        let transcript = self
            .transcript
            .lock()
            .map(|kept| kept.clone())
            .unwrap_or_default();
        Ok((status, transcript, stderr))
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// `daemon/status.sockets` over an open connection.
fn sockets(probe: &mut Raw) -> Result<Value, ScenarioError> {
    let status = probe.exchange(&request(1, "daemon/status", &json!({})))?;
    Ok(status["result"]["sockets"].clone())
}

/// Polls `sockets` until `done` holds.
fn await_sockets(probe: &mut Raw, done: impl Fn(&Value) -> bool) -> Result<Value, ScenarioError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let sockets = sockets(probe)?;
        if done(&sockets) {
            return Ok(sockets);
        }
        if Instant::now() >= deadline {
            return Err(failure(format!(
                "sockets never reached the state: {sockets}"
            )));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

// ------------------------------------------------------------------ reads

/// A root (`max_depth` 2) with children A and B and A's child G; another
/// root R2 with a child C; a session L outside every tree.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "each read tool against its C1 method, in order"
)]
fn mcp_e2e_reads_equal_their_c1_methods_within_scope() -> TestResult {
    let prompts = ["a", "b", "g", "c", "l"];
    scenario(
        "mcp_e2e_reads",
        |_| json!({"scripts": prompts.iter().map(|p| turn_script(p, &[], None)).collect::<Vec<_>>()}),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let root_file = handle_file(sandbox, ROOT_HANDLE)?;
            let other_file = handle_file(sandbox, OTHER_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let other = root_open(sandbox, evidence, "root_open_other", OTHER_HANDLE)?;
            let child_a = spawn(sandbox, evidence, "a", Some((&root, &root_file)), "alpha")?;
            let child_b = spawn(sandbox, evidence, "b", Some((&root, &root_file)), "beta")?;
            let grandchild = spawn(
                sandbox,
                evidence,
                "g",
                Some((&child_a, &root_file)),
                "gamma",
            )?;
            let other_child = spawn(sandbox, evidence, "c", Some((&other, &other_file)), "gamma")?;
            let loner = spawn(sandbox, evidence, "l", None, "lone")?;
            for session in [&child_a, &child_b, &grandchild, &other_child, &loner] {
                wait_done(sandbox, evidence, session)?;
            }
            let mut server = Mcp::standalone(sandbox, &root, &root_file)?;
            server.init()?;
            let c1 = |name: &str, args: &[&str]| {
                let mut args = args.to_vec();
                args.push("--json");
                cli(sandbox, evidence, name, &args)
            };
            let same = |what: &str, mcp: &Value, cli: &Value| {
                check(mcp == cli, || {
                    format!("{what}: MCP {mcp} differs from C1 {cli}")
                })
            };
            same(
                "status of the root",
                &server.read(1, "status", &json!({}))?,
                &c1("status_root", &["status", &root])?,
            )?;
            same(
                "status of A",
                &server.read(2, "status", &json!({"target": child_a}))?,
                &c1("status_a", &["status", &child_a])?,
            )?;
            same(
                "status of G/1",
                &server.read(3, "status", &json!({"target": format!("{grandchild}/1")}))?,
                &c1("status_g1", &["status", &grandchild, "--turn", "1"])?,
            )?;
            same(
                "children",
                &server.read(4, "children", &json!({}))?,
                &c1("list_root", &["list", "--parent", &root])?,
            )?;
            let alpha = server.read(5, "children", &json!({"label": "alpha"}))?;
            same(
                "children by label",
                &alpha,
                &c1(
                    "list_alpha",
                    &["list", "--parent", &root, "--label", "alpha"],
                )?,
            )?;
            check(
                alpha["sessions"].as_array().map(Vec::len) == Some(1)
                    && alpha["sessions"][0]["session_id"] == child_a.as_str(),
                || format!("label filter: {alpha}"),
            )?;
            let envelope = c1("result_a", &["result", &format!("{child_a}/1")])?;
            same(
                "result",
                &server.read(6, "result", &json!({"turn": format!("{child_a}/1")}))?,
                &envelope,
            )?;
            let waited = server.read(7, "wait", &json!({"target": child_a, "timeout_ms": 5000}))?;
            check(
                waited
                    == json!({"turn": format!("{child_a}/1"), "terminal": true, "envelope_summary": {
                    "state": envelope["state"], "revision": envelope["revision"],
                    "failure_class": envelope["failure"]["class"], "stop_reason": envelope["stop_reason"]}}),
                || format!("wait: {waited}"),
            )?;
            let settled = server.read(
                8,
                "wait",
                &json!({"target": root, "tree": true, "timeout_ms": 5000}),
            )?;
            same(
                "tree wait",
                &settled,
                &c1(
                    "wait_tree",
                    &["wait", &root, "--tree", "--timeout-ms", "5000"],
                )?,
            )?;
            same(
                "events",
                &server.read(9, "events", &json!({"target": child_a}))?,
                &c1("events_a", &["events", &child_a])?,
            )?;
            same(
                "events by type",
                &server.read(
                    10,
                    "events",
                    &json!({"target": child_a, "types": ["turn.ended"]}),
                )?,
                &c1(
                    "events_a_ended",
                    &["events", &child_a, "--types", "turn.ended"],
                )?,
            )?;
            let mailbox = server.read(11, "mailbox", &json!({}))?;
            same(
                "mailbox",
                &mailbox,
                &c1("mailbox_root", &["mailbox", &root])?,
            )?;
            let head = mailbox["head"]
                .as_u64()
                .ok_or_else(|| failure(format!("no head: {mailbox}")))?;
            let acked = server.read(12, "mailbox", &json!({"ack_through": head}))?;
            let after = c1("mailbox_after_ack", &["mailbox", &root])?;
            check(
                after["acked_through"] == head && acked["acked_through"] == head,
                || format!("ack: {acked} then {after}"),
            )?;
            // One harness: discovering the others may take their 20 s bound.
            let capabilities = server.read(13, "capabilities", &json!({"harness": "fake"}))?;
            let root_status = c1("status_root_again", &["status", &root])?;
            let daemon = c1("daemon_status", &["daemon", "status"])?;
            check(
                capabilities["node"] == root.as_str()
                    && capabilities["root"] == root.as_str()
                    && capabilities["depth"] == 0
                    && capabilities["max_depth"] == 2
                    && capabilities["can_delegate"] == true
                    && capabilities["limits"] == root_status["limits"]
                    && capabilities["ceiling"] == root_status["ceiling"]
                    && capabilities["deadline_at"] == root_status["deadline_at"]
                    && capabilities["children"] == root_status["children"]
                    && capabilities["capacity"]["harness_processes"]["limit"]
                        == daemon["harness_processes"]["limit"]
                    && capabilities["models"].is_array()
                    && capabilities["harnesses"].is_array(),
                || format!("capabilities: {capabilities}"),
            )?;
            check(
                daemon["sockets"]["limit"] == 32 && daemon["sockets"]["refused"].is_u64(),
                || format!("daemon/status.sockets: {daemon}"),
            )?;
            for (id, target) in [(14, other.clone()), (15, other_child.clone())] {
                let error = server.refused(id, "status", &json!({"target": target}))?;
                check(
                    error["kind"] == "out_of_scope"
                        && error["data"] == json!({"target": target, "node": root}),
                    || format!("{target}: {error}"),
                )?;
            }
            let (status, transcript, stderr) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            // A session node with an ancestor's handle: its own subtree only.
            let mut node_a = Mcp::standalone(sandbox, &child_a, &root_file)?;
            node_a.init()?;
            same(
                "status of G under A",
                &node_a.read(1, "status", &json!({"target": grandchild}))?,
                &c1("status_g", &["status", &grandchild])?,
            )?;
            same(
                "children of A",
                &node_a.read(2, "children", &json!({}))?,
                &c1("list_a", &["list", "--parent", &child_a])?,
            )?;
            for (id, target) in [
                (3, child_b.clone()),
                (4, root.clone()),
                (5, other_child.clone()),
            ] {
                let error = node_a.refused(id, "status", &json!({"target": target}))?;
                check(error["kind"] == "out_of_scope", || {
                    format!("{target} under A: {error}")
                })?;
            }
            let caps = node_a.read(6, "capabilities", &json!({"harness": "fake"}))?;
            check(
                caps["depth"] == 1
                    && caps["root"] == root.as_str()
                    && caps["can_delegate"] == true
                    && caps["limits"] == root_status["limits"],
                || format!("capabilities of A: {caps}"),
            )?;
            let (_, transcript_a, stderr_a) = node_a.close()?;
            // A session outside every tree.
            let mut lone = Mcp::standalone(sandbox, &loner, &root_file)?;
            lone.init()?;
            let error = lone.refused(1, "status", &json!({}))?;
            check(
                error["kind"] == "not_authorized" && error["data"]["reason"] == "not_in_tree",
                || format!("lone: {error}"),
            )?;
            let (_, transcript_l, stderr_l) = lone.close()?;
            // Secrecy: no handle byte in any output.
            for bytes in [
                &transcript,
                &stderr,
                &transcript_a,
                &stderr_a,
                &transcript_l,
                &stderr_l,
            ] {
                for secret in [ROOT_HANDLE, OTHER_HANDLE] {
                    check(!contains(bytes, secret.as_bytes()), || {
                        "a handle reached the output".to_owned()
                    })?;
                }
            }
            evidence
                .write("mcp_transcript.ndjson", &transcript)
                .map_err(infra)?;
            record(sandbox, evidence)
        },
    )
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

// ------------------------------------------------------------------ guard

/// The client lines every guarded server gets: one `status` of the node.
fn guard_lines() -> Value {
    json!([
        {"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}},
        {"jsonrpc":"2.0","method":"notifications/initialized"},
        {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"status","arguments":{}}},
    ])
}

/// A fake-vendor `mcp_client` step running `via mcp` for `node` in the
/// daemon of `target`, shaped by `chain`.
fn client_step(
    name: &str,
    via: &Path,
    target: &Sandbox,
    node: &str,
    handle: &Path,
    chain: &Value,
    keep_marker: bool,
) -> Value {
    json!({"action":"mcp_client","name":name,
        "argv":[via, "mcp", "--node", node, "--handle-file", handle],
        "env":{"VIA_RUNTIME_DIR":target.runtime,"VIA_STATE_DIR":target.state},
        "keep_marker":keep_marker,"chain":chain,"lines":guard_lines(),"replies":2})
}

/// The `status` reply a client step recorded: `Ok(result)` when served,
/// `Err(reason)` when refused `not_authorized`.
fn guarded(sandbox: &Sandbox, name: &str) -> Result<Result<Value, String>, ScenarioError> {
    let replies =
        fs::read_to_string(sandbox.sync.join(format!("{name}.replies"))).map_err(infra)?;
    let reply: Value = replies
        .lines()
        .nth(1)
        .ok_or_else(|| failure(format!("{name}: no reply to the call: {replies:?}")))
        .and_then(|line| serde_json::from_str(line).map_err(infra))?;
    let result = &reply["result"];
    if result["isError"] == true {
        let error = &result["structuredContent"]["error"];
        check(error["kind"] == "not_authorized", || {
            format!("{name}: {error}")
        })?;
        return Ok(Err(error["data"]["reason"]
            .as_str()
            .unwrap_or_default()
            .to_owned()));
    }
    Ok(Ok(result["structuredContent"].clone()))
}

/// The guard's process shapes under one fake-vendor turn, the same server
/// outside VIA, and the marker rule. The fixture names the root as a
/// placeholder that the body replaces once the root is open, before the
/// turn's launch reads it.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "each guard case, then the secrecy scan"
)]
fn mcp_e2e_guard_refuses_under_a_via_agent_and_serves_outside() -> TestResult {
    const ROOT_FILE: &str = "guard-root";
    scenario(
        "mcp_e2e_guard",
        |sandbox| {
            let handle = sandbox
                .fixture
                .with_file_name(format!("{ROOT_HANDLE}.handle"));
            let node = format!("@{ROOT_FILE}");
            let step = |name: &str, chain: Value, keep_marker: bool| {
                client_step(
                    name,
                    &sandbox.via,
                    sandbox,
                    &node,
                    &handle,
                    &chain,
                    keep_marker,
                )
            };
            json!({"scripts":[turn_script("guard", &[
                json!({"action":"dump_environment"}),
                step("direct", json!({}), false),
                step("wrapped", json!({"wrappers": 40}), false),
                step("orphan", json!({"orphan": true}), false),
                step("orphan_marked", json!({"orphan": true}), true),
                step("nondumpable", json!({"nondumpable": true}), false),
            ], None)]})
        },
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            // The fixture's `@guard-root` node becomes the root's id.
            let fixture = fs::read_to_string(&sandbox.fixture).map_err(infra)?;
            fs::write(
                &sandbox.fixture,
                fixture.replace(&format!("@{ROOT_FILE}"), &root),
            )
            .map_err(infra)?;
            let session = spawn(sandbox, evidence, "guard", None, "guard")?;
            wait_done(sandbox, evidence, &session)?;
            for name in ["direct", "wrapped", "orphan_marked", "nondumpable"] {
                check(
                    guarded(sandbox, name)? == Err("under_via_agent".to_owned()),
                    || format!("{name} was not refused under_via_agent"),
                )?;
            }
            // The recorded gap (§2.4): reparented away from VIA's processes
            // and without the marker, the server is served.
            let orphan = guarded(sandbox, "orphan")?;
            check(
                orphan
                    .as_ref()
                    .is_ok_and(|status| status["root_id"] == root.as_str()),
                || format!("the reparented server without the marker: {orphan:?}"),
            )?;
            evidence
                .write(
                    "guard_gap.txt",
                    b"reparented, marker absent: served (spec 2.4 gap)\n",
                )
                .map_err(infra)?;
            // Outside VIA: a plain server and one below a non-dumpable helper.
            let mut plain = Mcp::standalone(sandbox, &root, &handle)?;
            plain.init()?;
            plain.read(1, "status", &json!({}))?;
            let (_, plain_out, plain_err) = plain.close()?;
            let mut helper = Command::new(&sandbox.fake);
            helper
                .env_clear()
                .env("VIA_RUNTIME_DIR", &sandbox.runtime)
                .env("VIA_STATE_DIR", &sandbox.state)
                .arg("--chain")
                .arg(json!({"nondumpable": true, "argv": [sandbox.via, "mcp", "--node", root, "--handle-file", handle]}).to_string());
            let mut below = Mcp::spawn(helper)?;
            below.init()?;
            below.read(1, "status", &json!({}))?;
            let (_, below_out, below_err) = below.close()?;
            // The marker in a server's own environment refuses.
            let mut with_marker = sandbox.command();
            with_marker
                .env("VIA_PROCESS_MARKER", "test-marker")
                .args(["mcp", "--node", &root, "--handle-file"])
                .arg(&handle);
            let mut with_marker = Mcp::spawn(with_marker)?;
            with_marker.init()?;
            let error = with_marker.refused(1, "status", &json!({}))?;
            check(error["data"]["reason"] == "under_via_agent", || {
                format!("marker: {error}")
            })?;
            let (_, marked_out, marked_err) = with_marker.close()?;
            // Secrecy: neither the handle nor the vendor's marker value
            // reaches any output.
            let environment: Value = serde_json::from_slice(
                &fs::read(sandbox.sync.join("environment.json")).map_err(infra)?,
            )
            .map_err(infra)?;
            let marker = text(&environment, "VIA_PROCESS_MARKER")?;
            let mut outputs = vec![
                plain_out, plain_err, below_out, below_err, marked_out, marked_err,
            ];
            for name in [
                "direct",
                "wrapped",
                "orphan",
                "orphan_marked",
                "nondumpable",
            ] {
                for suffix in ["replies", "stderr"] {
                    outputs.push(
                        fs::read(sandbox.sync.join(format!("{name}.{suffix}"))).map_err(infra)?,
                    );
                }
            }
            for bytes in &outputs {
                for secret in [ROOT_HANDLE, marker.as_str(), "test-marker"] {
                    check(!contains(bytes, secret.as_bytes()), || {
                        "a secret reached the output".to_owned()
                    })?;
                }
            }
            record(sandbox, evidence)
        },
    )
}

/// A worker of a second daemon with another runtime directory, whose
/// server connects to the first daemon: no ancestor is that daemon, and
/// the anchor-executable rule refuses.
#[test]
fn mcp_e2e_guard_refuses_a_second_daemons_worker_by_its_anchor() -> TestResult {
    let first = Sandbox::new(&json!({"scripts": [turn_script("unused", &[], None)]}))?;
    let handle = handle_file(&first, ROOT_HANDLE).map_err(|error| format!("{error:?}"))?;
    scenario(
        "mcp_e2e_guard_second_daemon",
        |sandbox| {
            let step = client_step(
                "second",
                &sandbox.via,
                &first,
                "@root",
                &handle,
                &json!({}),
                false,
            );
            json!({"scripts":[turn_script("second", &[step], None)]})
        },
        |sandbox, evidence| {
            let first_daemon = Daemon::start(&first, evidence)?;
            let root = root_open(&first, evidence, "root_open_first", ROOT_HANDLE)?;
            let _daemon = Daemon::start(sandbox, evidence)?;
            let fixture = fs::read_to_string(&sandbox.fixture).map_err(infra)?;
            fs::write(&sandbox.fixture, fixture.replace("@root", &root)).map_err(infra)?;
            let session = spawn(sandbox, evidence, "second", None, "second")?;
            wait_done(sandbox, evidence, &session)?;
            check(
                guarded(sandbox, "second")? == Err("under_via_agent".to_owned()),
                || "the second daemon's worker was served".to_owned(),
            )?;
            record(sandbox, evidence)?;
            first_daemon.shutdown()
        },
    )
}

// ---------------------------------------------------------------- sockets

/// 31 blocking reads and a probe hold all 32 slots: a call retries, is
/// counted as refused, and succeeds once a slot is released.
#[test]
fn mcp_e2e_a_call_retries_for_a_socket_slot_and_the_refusals_are_counted() -> TestResult {
    scenario(
        "mcp_e2e_sockets",
        |_| json!({"scripts":[turn_script("held", &[], Some("held"))]}),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let session = spawn(sandbox, evidence, "held", Some((&root, &handle)), "held")?;
            sandbox.await_gate("held")?;
            let wait = request(
                5,
                "wait",
                &json!({"address": format!("{session}/1"), "timeout_ms": 120_000}),
            );
            let mut probe = Raw::open(sandbox)?;
            let mut waiters = Vec::new();
            for _ in 0..31 {
                let mut waiter = Raw::open(sandbox)?;
                waiter.send(&wait)?;
                waiters.push(waiter);
            }
            let before = await_sockets(&mut probe, |sockets| sockets["in_use"] == 32)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            server.send(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"status","arguments":{}}}))?;
            let refused_before = before["refused"].as_u64().unwrap_or(0);
            await_sockets(&mut probe, |sockets| {
                sockets["refused"].as_u64().unwrap_or(0) > refused_before
            })?;
            drop(waiters.pop());
            let reply = server.recv()?;
            check(
                reply["id"] == 1 && reply["result"]["isError"] == false,
                || format!("status: {reply}"),
            )?;
            let after = sockets(&mut probe)?;
            check(
                after["refused"].as_u64().unwrap_or(0) > refused_before && after["limit"] == 32,
                || format!("sockets after: {after}"),
            )?;
            server.close()?;
            drop(waiters);
            sandbox.release_gate("held")?;
            wait_done(sandbox, evidence, &session)?;
            record(sandbox, evidence)
        },
    )
}

// --------------------------------------------------------- held output

/// `via mcp` for a root with no handle, in `sandbox`: every call is
/// refused `not_authorized` before any daemon request, with one stderr line.
fn unauthorized(sandbox: &Sandbox, stdout: Stdio, stderr: Stdio) -> Result<Child, ScenarioError> {
    let mut command = sandbox.command();
    command
        .args(["mcp", "--node", "r_9c2kq7m1zt4a"])
        .env("VIA_TEST_MCP_FRAME_MS", "500")
        .stdin(Stdio::piped())
        .stdout(stdout)
        .stderr(stderr);
    command.spawn().map_err(infra)
}

/// A child killed and reaped when dropped, also on a failed check.
struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Waits up to `within` for `child` to exit.
fn exit_within(child: &mut Child, within: Duration) -> Result<ExitStatus, ScenarioError> {
    let deadline = Instant::now() + within;
    loop {
        if let Some(status) = child.try_wait().map_err(infra)? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(failure("via mcp did not exit in time"));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn initialize() -> String {
    json!({"jsonrpc":"2.0","id":0,"method":"initialize",
        "params":{"protocolVersion":"2025-11-25","capabilities":{},
            "clientInfo":{"name":"test","version":"0"}}})
    .to_string()
}

/// Writes `lines` to `stdin` on a thread of its own, within `within`: a
/// server that stopped reading stdin fails the test instead of hanging it.
/// The handle is given back, still open.
fn drive(
    mut stdin: ChildStdin,
    lines: Vec<String>,
    within: Duration,
) -> Result<ChildStdin, ScenarioError> {
    let (done, written) = mpsc::channel();
    thread::spawn(move || {
        let wrote = lines
            .iter()
            .try_for_each(|line| stdin.write_all(line.as_bytes()))
            .and_then(|()| stdin.flush());
        let _ = done.send(wrote.map(|()| stdin));
    });
    match written.recv_timeout(within) {
        Ok(Ok(stdin)) => Ok(stdin),
        Ok(Err(error)) => Err(infra(error)),
        Err(_) => Err(failure("via mcp did not take its input in time")),
    }
}

fn tools_lists(count: u64) -> Vec<String> {
    (1..=count)
        .map(|id| format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/list\"}}\n"))
        .collect()
}

/// Review rv-mcp-m1 rows 1 and 15: a client that never reads stdout. 300
/// `tools/list` replies are far more than the pipe holds, and all 300 are
/// still taken; at EOF the server exits 0 at once, and after a stalled
/// line it exits 1.
#[test]
fn mcp_e2e_a_held_stdout_holds_back_no_eof_or_framing_failure() -> TestResult {
    turnless("mcp_e2e_held_stdout", |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        for stall in [false, true] {
            let mut child = Reaped(unauthorized(sandbox, Stdio::piped(), Stdio::null())?);
            let held = child.0.stdout.take();
            let stdin = child.0.stdin.take().ok_or_else(|| infra("no stdin"))?;
            let mut lines = vec![format!("{}\n", initialize())];
            lines.extend(tools_lists(300));
            if stall {
                // Lowered to 500 ms in test builds; 10 s otherwise.
                lines.push(r#"{"jsonrpc":"2.0","#.to_owned());
            }
            let stdin = drive(stdin, lines, Duration::from_secs(10))?;
            let status = if stall {
                let status = exit_within(&mut child.0, Duration::from_secs(15))?;
                drop(stdin);
                status
            } else {
                drop(stdin);
                exit_within(&mut child.0, Duration::from_secs(5))?
            };
            let expected = i32::from(stall);
            check(status.code() == Some(expected), || {
                format!("stall {stall}: exit {status}")
            })?;
            drop(held);
        }
        record(sandbox, evidence)
    })
}

/// N2 of round 2: a stdout whose reader is gone ends the server, exit 1,
/// while stdin stays open.
#[test]
fn mcp_e2e_a_closed_stdout_ends_the_server_with_exit_1() -> TestResult {
    turnless("mcp_e2e_closed_stdout", |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let mut child = Reaped(unauthorized(sandbox, Stdio::piped(), Stdio::null())?);
        drop(child.0.stdout.take());
        let stdin = child.0.stdin.take().ok_or_else(|| infra("no stdin"))?;
        let stdin = drive(
            stdin,
            vec![format!("{}\n", initialize())],
            Duration::from_secs(5),
        )?;
        let status = exit_within(&mut child.0, Duration::from_secs(5))?;
        check(status.code() == Some(1), || format!("exit {status}"))?;
        drop(stdin);
        record(sandbox, evidence)
    })
}

/// Review crit-mcp-m1 row 1, through the binary: the server's stdout is
/// a pipe the test filled to the brim, so a refused call's answer waits
/// for its first byte. Cancelled then, it is never written; the next
/// call's answer is. Its stderr line orders the cancellation before it.
#[test]
fn mcp_e2e_a_call_cancelled_while_stdout_is_full_writes_nothing() -> TestResult {
    turnless("mcp_e2e_full_stdout", |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let (read, write) = rustix::pipe::pipe().map_err(infra)?;
        let filler = write.try_clone().map_err(infra)?;
        let mut child = Reaped(unauthorized(sandbox, Stdio::from(write), Stdio::piped())?);
        let stderr = child.0.stderr.take().ok_or_else(|| infra("no stderr"))?;
        let (lines, diagnostics) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        let refused = |diagnostics: &mpsc::Receiver<String>| -> Result<(), ScenarioError> {
            let line = diagnostics
                .recv_timeout(REPLY)
                .map_err(|_| failure("no diagnostic in time"))?;
            check(line.ends_with("status: -: not_authorized"), || line)
        };
        let mut stdout = BufReader::new(fs::File::from(read));
        let stdin = child.0.stdin.take().ok_or_else(|| infra("no stdin"))?;
        let mut stdin = drive(stdin, vec![format!("{}\n", initialize())], REPLY)?;
        let mut line = String::new();
        stdout.read_line(&mut line).map_err(infra)?;
        // Whole pages: the empty pipe then holds exactly its size.
        let size = rustix::pipe::fcntl_getpipe_size(&filler).map_err(infra)?;
        let page = vec![b'x'; 4096];
        for _ in 0..size / page.len() {
            rustix::io::write(&filler, &page).map_err(infra)?;
        }
        let call = |id: u64| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"status\",\"arguments\":{{}}}}}}\n"
            )
        };
        stdin = drive(stdin, vec![call(7)], REPLY)?;
        refused(&diagnostics)?;
        // Time for the writer to take the answer and wait on the full pipe;
        // the in-process test (`mcp_output_a_call_cancelled_before_a_full_pipe_…`)
        // has the exact milestone.
        thread::sleep(Duration::from_millis(300));
        let cancel = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7,"reason":"test"}}"#;
        stdin = drive(stdin, vec![format!("{cancel}\n"), call(8)], REPLY)?;
        refused(&diagnostics)?;
        let mut head = vec![0; size];
        std::io::Read::read_exact(&mut stdout, &mut head).map_err(infra)?;
        line.clear();
        stdout.read_line(&mut line).map_err(infra)?;
        let answer: Value = serde_json::from_str(&line).map_err(infra)?;
        check(answer["id"] == 8, || format!("after the filler: {answer}"))?;
        drop(stdin);
        let status = exit_within(&mut child.0, Duration::from_secs(5))?;
        check(status.code() == Some(0), || format!("exit {status}"))?;
        drop(filler);
        record(sandbox, evidence)
    })
}

/// Row 2: a client that never reads stderr. 3,000 refused calls each write
/// a diagnostic line, far more than the pipe holds: every reply still
/// comes, and EOF still exits 0.
#[test]
fn mcp_e2e_a_held_stderr_holds_back_no_reply_or_eof() -> TestResult {
    turnless("mcp_e2e_held_stderr", |sandbox, evidence| {
        let _daemon = Daemon::start(sandbox, evidence)?;
        let mut child = Reaped(unauthorized(sandbox, Stdio::piped(), Stdio::piped())?);
        let held = child.0.stderr.take();
        let stdout = child.0.stdout.take().ok_or_else(|| infra("no stdout"))?;
        let mut stdin = child.0.stdin.take().ok_or_else(|| infra("no stdin"))?;
        let (lines, replies) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if lines.send(line).is_err() {
                    return;
                }
            }
        });
        let reply = |replies: &mpsc::Receiver<String>| -> Result<Value, ScenarioError> {
            let line = replies
                .recv_timeout(REPLY)
                .map_err(|_| failure("no reply in time"))?;
            serde_json::from_str(&line).map_err(infra)
        };
        stdin = drive(stdin, vec![format!("{}\n", initialize())], REPLY)?;
        reply(&replies)?;
        for id in 1..=3000 {
            let call = format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"status\",\"arguments\":{{}}}}}}\n"
            );
            stdin = drive(stdin, vec![call], REPLY)?;
            let answer = reply(&replies)?;
            check(
                answer["id"] == id
                    && answer["result"]["structuredContent"]["error"]["kind"] == "not_authorized",
                || format!("call {id}: {answer}"),
            )?;
        }
        drop(stdin);
        let status = exit_within(&mut child.0, Duration::from_secs(5))?;
        check(status.code() == Some(0), || format!("exit {status}"))?;
        drop(held);
        record(sandbox, evidence)
    })
}

// --------------------------------------------- with the daemon's failpoints

/// A sandbox's failpoint controller and directory.
#[cfg(feature = "test-failpoints")]
fn failpoints(sandbox: &Sandbox) -> Result<(failpoints::Failpoints, PathBuf), ScenarioError> {
    let root = sandbox
        .state
        .parent()
        .ok_or_else(|| infra("sandbox state has no parent"))?;
    let controller = failpoints::Failpoints::new(root).map_err(infra)?;
    Ok((controller, root.join("failpoints")))
}

/// The Unix sockets `pid` holds open, as `socket:[inode]` links, less
/// those in `baseline` (the runtime's own, such as tokio's signal pair).
#[cfg(feature = "test-failpoints")]
fn sockets_of(pid: u32, baseline: &[String]) -> Result<Vec<String>, ScenarioError> {
    let mut sockets = Vec::new();
    for entry in fs::read_dir(format!("/proc/{pid}/fd")).map_err(infra)? {
        let Ok(link) = fs::read_link(entry.map_err(infra)?.path()) else {
            continue;
        };
        let link = link.display().to_string();
        if link.starts_with("socket:") && !baseline.contains(&link) {
            sockets.push(link);
        }
    }
    Ok(sockets)
}

/// `pid`'s children, each with its state letter (`Z`: a zombie).
#[cfg(feature = "test-failpoints")]
fn children_of(pid: u32) -> Result<Vec<(u32, char)>, ScenarioError> {
    let mut children = Vec::new();
    for entry in fs::read_dir("/proc").map_err(infra)? {
        let entry = entry.map_err(infra)?;
        let Some(child) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // Gone since the listing: not a child any more.
        let Ok(stat) = fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid …`; comm may hold anything but the last `)`.
        let mut fields = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace())
            .ok_or_else(|| infra("unreadable stat"))?;
        let state = fields.next().and_then(|state| state.chars().next());
        let parent = fields.next().and_then(|parent| parent.parse::<u32>().ok());
        if let (Some(state), Some(parent)) = (state, parent)
            && parent == pid
        {
            children.push((child, state));
        }
    }
    Ok(children)
}

/// Polls `hits` of `point` until it reaches `count`.
#[cfg(feature = "test-failpoints")]
fn await_hits(dir: &Path, point: &str, count: u64) -> Result<(), ScenarioError> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while hits::hits(dir, point).map_err(infra)? < count {
        if Instant::now() >= deadline {
            return Err(failure(format!("{point} never reached {count} hits")));
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

/// Row 9: an MCP cancellation of a `wait` whose waiter the daemon has
/// registered (`core.wait.registered`, counted) closes its connection:
/// the daemon releases the slot, no other waiter registers, and the call
/// gets no reply.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_cancelled_wait_releases_its_registered_daemon_waiter() -> TestResult {
    const REGISTERED: &str = "core.wait.registered";
    scenario(
        "mcp_e2e_cancel_wait",
        |_| json!({"scripts":[turn_script("held", &[], Some("held"))]}),
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, REGISTERED).map_err(infra)?;
            let _daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let session = spawn(sandbox, evidence, "held", Some((&root, &handle)), "held")?;
            sandbox.await_gate("held")?;
            let mut probe = Raw::open(sandbox)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            server.read(1, "status", &json!({}))?;
            let before = hits::hits(&dir, REGISTERED).map_err(infra)?;
            server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"wait","arguments":{"target": format!("{session}/1"), "timeout_ms": 60_000}}}))?;
            // The daemon's waiter exists before the cancellation.
            await_hits(&dir, REGISTERED, before + 1)?;
            check(sockets(&mut probe)?["in_use"] == 2, || {
                "the wait's connection and the probe".to_owned()
            })?;
            server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}))?;
            await_sockets(&mut probe, |sockets| sockets["in_use"] == 1)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))?;
            let pong = server.recv()?;
            check(pong["id"] == 2, || {
                format!("the cancelled call was answered: {pong}")
            })?;
            check(
                hits::hits(&dir, REGISTERED).map_err(infra)? == before + 1,
                || "a second waiter registered".to_owned(),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            sandbox.release_gate("held")?;
            wait_done(sandbox, evidence, &session)?;
            record(sandbox, evidence)
        },
    )
}

/// Review crit-mcp-m1 row 2: each daemon `via mcp` auto-starts, which
/// exits idle (lowered to 300 ms) after the call, is reaped: three
/// start/exit cycles leave the server without a child, not even a zombie.
/// The daemon is not stopped by the server; it exits on its own. No
/// scenario harness: its daemon would be the one the server finds, and
/// every daemon here is the server's own, gone by the end.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_auto_started_daemons_that_exit_idle_are_reaped() -> TestResult {
    let sandbox = Sandbox::new(&json!({"scripts":[]}))?;
    let sandbox = &sandbox;
    {
        let handle = handle_file(sandbox, ROOT_HANDLE)?;
        let mut command = sandbox.command();
        command
            .args(["mcp", "--node", "r_9c2kq7m1zt4a", "--handle-file"])
            .arg(&handle)
            .env("VIA_TEST_IDLE_EXIT_MS", "300");
        let mut server = Mcp::spawn(command)?;
        server.init()?;
        let pid = server.child.id();
        for id in 1..=3 {
            // Answered by a daemon, which the server started (the sandbox
            // has no other): the node does not exist there. It may already
            // have exited and been reaped.
            let refused = server.refused(id, "status", &json!({}))?;
            check(refused["kind"] == "root_not_found", || {
                format!("cycle {id}: not the daemon's answer: {refused}")
            })?;
            let bound = Instant::now() + Duration::from_secs(20);
            loop {
                let children = children_of(pid)?;
                if children.is_empty() {
                    break;
                }
                // A zombie never leaves; a live daemon exits idle well
                // within the bound.
                if Instant::now() >= bound {
                    return Err(failure(format!(
                        "cycle {id}: children left (Z: an unreaped daemon): {children:?}"
                    ))
                    .into());
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
        let (status, _, _) = server.close()?;
        check(status.code() == Some(0), || format!("exit {status}"))?;
    }
    Ok(())
}

/// Row 10: a `wait` past one step's bound (lowered to 1 s by
/// `VIA_TEST_MCP_STEP_MS`) sends each step on a fresh connection: each
/// step's waiter, held at registration, sees the server with exactly one
/// socket, a different one each time. Progress comes once per step, only
/// with a token, increasing.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_long_wait_steps_on_fresh_connections() -> TestResult {
    const REGISTERED: &str = "core.wait.registered";
    scenario(
        "mcp_e2e_long_wait",
        |_| json!({"scripts":[turn_script("held", &[], Some("held"))]}),
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, REGISTERED).map_err(infra)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let session = spawn(sandbox, evidence, "held", Some((&root, &handle)), "held")?;
            sandbox.await_gate("held")?;
            let mut next = hits::hits(&dir, REGISTERED).map_err(infra)? + 1;
            controller.arm(REGISTERED, next, "pause").map_err(infra)?;
            for token in [Some("p1"), None] {
                let mut command = sandbox.command();
                command
                    .env("VIA_TEST_MCP_STEP_MS", "1000")
                    .args(["mcp", "--node", &root, "--handle-file"])
                    .arg(&handle);
                let mut server = Mcp::spawn(command)?;
                server.init()?;
                // Idle: no connection is held between calls.
                server.read(9, "status", &json!({}))?;
                let baseline = sockets_of(server.child.id(), &[])?;
                let mut params = json!({"name":"wait",
                    "arguments":{"target": format!("{session}/1"), "timeout_ms": 4000}});
                if let Some(token) = token {
                    params["_meta"] = json!({"progressToken": token});
                }
                server
                    .send(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":params}))?;
                let mut seen = Vec::new();
                for _ in 0..2 {
                    controller
                        .wait_ack(REGISTERED, next, "pause", daemon.pid(), REPLY)
                        .map_err(infra)?;
                    seen.push(sockets_of(server.child.id(), &baseline)?);
                    // Arming clears the point's markers: the next step's
                    // pause is armed before this one is released.
                    controller
                        .arm(REGISTERED, next + 1, "pause")
                        .map_err(infra)?;
                    controller.release(REGISTERED, next).map_err(infra)?;
                    next += 1;
                }
                let mut progress = Vec::new();
                let answer = loop {
                    let line = server.recv()?;
                    if line["method"] == "notifications/progress" {
                        progress.push(line["params"]["progress"].as_u64().unwrap_or(0));
                    } else {
                        break line;
                    }
                };
                check(
                    seen.iter().all(|sockets| sockets.len() == 1) && seen[0] != seen[1],
                    || format!("each step on one fresh connection: {seen:?}"),
                )?;
                check(
                    answer["result"]["structuredContent"]["timed_out"] == true,
                    || format!("wait: {answer}"),
                )?;
                let expected = if token.is_some() { 2 } else { 0 };
                check(
                    progress.len() == expected && progress.windows(2).all(|pair| pair[0] < pair[1]),
                    || format!("progress {progress:?}, token {token:?}"),
                )?;
                server.close()?;
            }
            controller.disarm(REGISTERED).map_err(infra)?;
            sandbox.release_gate("held")?;
            wait_done(sandbox, evidence, &session)?;
            record(sandbox, evidence)
        },
    )
}

/// After a held read's cancellations and a queued call: a `ping` answered
/// first (the barrier: the server has taken both), then the daemon counts
/// the drained connection and the probe only, and the server holds one
/// connection.
#[cfg(feature = "test-failpoints")]
fn drained_on_one_connection(
    server: &mut Mcp,
    probe: &mut Raw,
    baseline: &[String],
) -> Result<(), ScenarioError> {
    server.send(&json!({"jsonrpc":"2.0","id":4,"method":"ping"}))?;
    let pong = server.recv()?;
    check(pong["id"] == 4, || {
        format!("the cancelled call was answered: {pong}")
    })?;
    let sockets = sockets(probe)?;
    check(sockets["in_use"] == 2, || {
        format!("the drained read and the probe only: {sockets}")
    })?;
    let held = sockets_of(server.child.id(), baseline)?;
    check(held.len() == 1, || {
        format!("the server holds one connection: {held:?}")
    })
}

/// Row 10: an unwatched `events` page read (`wait_ms` 0) held in its Store
/// read (`store.read.stall`), cancelled three times with a call queued
/// behind it: no response for it, the server keeps its one connection
/// until the read's reply (`daemon/status.sockets.in_use` counts no
/// second), and the queued call starts only then.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_cancelled_unwatched_read_drains_on_one_connection() -> TestResult {
    const STALL: &str = "store.read.stall";
    scenario(
        "mcp_e2e_drain",
        |_| json!({"scripts":[turn_script("child", &[], None)]}),
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, STALL).map_err(infra)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let child = spawn(sandbox, evidence, "child", Some((&root, &handle)), "child")?;
            wait_done(sandbox, evidence, &child)?;
            let mut probe = Raw::open(sandbox)?;
            // A session node: its own events need no scope read.
            let mut server = Mcp::standalone(sandbox, &child, &handle)?;
            server.init()?;
            server.read(1, "status", &json!({}))?;
            let baseline = sockets_of(server.child.id(), &[])?;
            let next = hits::hits(&dir, STALL).map_err(infra)? + 1;
            controller.arm(STALL, next, "pause").map_err(infra)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"events","arguments":{"target": child}}}))?;
            controller
                .wait_ack(STALL, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            for _ in 0..3 {
                server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}))?;
            }
            server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"status","arguments":{}}}))?;
            drained_on_one_connection(&mut server, &mut probe, &baseline)?;
            controller.disarm(STALL).map_err(infra)?;
            controller.release(STALL, next).map_err(infra)?;
            let reply = server.recv()?;
            check(
                reply["id"] == 3 && reply["result"]["isError"] == false,
                || format!("the queued call, after the drain: {reply}"),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

/// `pi` in the sandbox: the fake vendor replaying a Pi models probe that
/// never answers, VIA's private Pi agent directory, and the daemon config
/// naming the binary. Returns the program's path.
#[cfg(feature = "test-failpoints")]
fn silent_pi(sandbox: &Sandbox) -> Result<PathBuf, ScenarioError> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = sandbox
        .state
        .parent()
        .ok_or_else(|| infra("sandbox state has no parent"))?;
    let vendor = root.join("vendor");
    daemon::private_dir(&vendor).map_err(infra)?;
    let program = vendor.join("pi");
    std::os::unix::fs::symlink(&sandbox.fake, &program).map_err(infra)?;
    let probe = json!({
        "source": "synthetic (via-o7k.1): a Pi models probe that never answers",
        "argv": ["--mode","rpc","--no-session","--no-approve","-ne","-np","--offline"],
        "deadline_ms": 20000,
        "steps": [{"expect":{"line":{"type":"get_available_models"}}}, {"await_eof":{}}],
    });
    fs::write(
        vendor.join("pi.replay.json"),
        serde_json::to_vec(&probe).map_err(infra)?,
    )
    .map_err(infra)?;
    let agent = sandbox.state.join("vendor/pi/agent");
    for dir in [
        sandbox.state.join("vendor"),
        sandbox.state.join("vendor/pi"),
        agent.clone(),
    ] {
        daemon::private_dir(&dir).map_err(infra)?;
    }
    let settings = agent.join("settings.json");
    fs::write(&settings, br#"{"cacheWarming":"off"}"#).map_err(infra)?;
    let config = sandbox.state.join("daemon.json");
    fs::write(
        &config,
        json!({"harnesses":{"pi":{"binary":program}}}).to_string(),
    )
    .map_err(infra)?;
    for file in [&settings, &config] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o600)).map_err(infra)?;
    }
    Ok(program)
}

/// Row 10 (round 2): `capabilities` whose `models` read is held in a real
/// harness discovery (a Pi probe that never answers, bounded at 4 s by
/// `VIA_TEST_MODELS_DISCOVERY_MS`), cancelled three times with a call
/// queued behind it: no response, one connection until the discovery's
/// reply, and the queued call answered only then.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_cancelled_capabilities_drains_its_blocked_models_discovery() -> TestResult {
    scenario(
        "mcp_e2e_drain_models",
        |_| json!({"scripts":[]}),
        |sandbox, evidence| {
            let pi = silent_pi(sandbox)?;
            let _daemon = Daemon::start_with(sandbox, evidence, |command| {
                command.env("VIA_TEST_MODELS_DISCOVERY_MS", "4000");
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut probe = Raw::open(sandbox)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            server.read(1, "status", &json!({}))?;
            let baseline = sockets_of(server.child.id(), &[])?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"capabilities","arguments":{"harness":"pi"}}}))?;
            // The discovery started: `models` is in flight.
            let launches = pi.with_extension("launches");
            let deadline = Instant::now() + REPLY;
            while fs::read_to_string(&launches).map_or(true, |text| text.trim().is_empty()) {
                if Instant::now() >= deadline {
                    return Err(failure("the Pi probe never started"));
                }
                thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..3 {
                server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}}))?;
            }
            server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"status","arguments":{}}}))?;
            drained_on_one_connection(&mut server, &mut probe, &baseline)?;
            let reply = server.recv()?;
            check(
                reply["id"] == 3 && reply["result"]["isError"] == false,
                || format!("the queued call, after the discovery: {reply}"),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

// ------------------------------------------------------ mutations (M2)

/// Fake turn `turn` of `prompt`: accepted, then `steps`, then completed.
fn turn_of(turn: u32, prompt: &str, steps: &[Value]) -> Value {
    let vendor = format!("fake-turn-{turn}");
    let mut all =
        vec![json!({"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor}})];
    all.extend_from_slice(steps);
    all.push(
        json!({"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor,
        "status":"completed","final_text":format!("{prompt} reply"),"stop_reason":"end_turn"}}),
    );
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":all})
}

/// Fake turn `turn` of `prompt` that runs until interrupted.
#[cfg(feature = "test-failpoints")]
fn interrupted(turn: u32, prompt: &str) -> Value {
    let vendor = format!("fake-turn-{turn}");
    json!({"expected_request":{"type":"start","turn":turn,"prompt":prompt},"steps":[
        {"action":"emit","message":{"type":"accepted","id":1,"vendor_turn_id":vendor}},
        {"action":"expect_request","expected":{"type":"interrupt"}},
        {"action":"emit","message":{"type":"terminal","vendor_turn_id":vendor,
            "status":"interrupted","final_text":"","stop_reason":"interrupted"}}]})
}

/// One steer the fake turn `turn` takes, delivered; `gate` holds it
/// before the delivery when given.
fn steer_steps(turn: u32, gate: Option<&str>) -> Vec<Value> {
    let mut steps = vec![json!({"action":"expect_request","expected":{"type":"steer"}})];
    if let Some(name) = gate {
        steps.push(json!({"action":"gate","name":name}));
    }
    steps.push(
        json!({"action":"emit","message":{"type":"steer_delivered","id":3,
        "vendor_turn_id":format!("fake-turn-{turn}")}}),
    );
    steps
}

/// The fake's profile with a native steer.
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

/// `delegate` arguments for a fake child of `prompt`, labelled `prompt`.
fn delegating(sandbox: &Sandbox, key: &str, prompt: &str) -> Result<Value, ScenarioError> {
    let cwd = sandbox
        .state
        .parent()
        .ok_or_else(|| infra("sandbox state has no parent"))?;
    Ok(
        json!({"key": key, "prompt": prompt, "cwd": path_text(cwd)?, "model": "fake",
        "harness": "fake", "label": prompt}),
    )
}

/// Polls the Store until `sql` counts `count`.
fn await_count(sandbox: &Sandbox, sql: &str, count: i64) -> Result<(), ScenarioError> {
    let deadline = Instant::now() + REPLY;
    loop {
        let now = sandbox.count(sql)?;
        if now == count {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(failure(format!("{sql}: {now}, never {count}")));
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Turn `n` of `session` was accepted by the fake vendor.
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

fn turns_of(sandbox: &Sandbox, session: &str) -> Result<i64, ScenarioError> {
    sandbox.count(&format!(
        "SELECT count(*) FROM turns WHERE session_id='{session}'"
    ))
}

/// The MCP `wait` of one turn: its envelope state.
fn mcp_wait(server: &mut Mcp, id: u64, turn: &str) -> Result<Value, ScenarioError> {
    let waited = server.read(id, "wait", &json!({"target": turn, "timeout_ms": 15_000}))?;
    Ok(waited["envelope_summary"]["state"].clone())
}

/// HMAC-SHA-256 (RFC 2104), computed here independently of the server.
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let mut block = [0_u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let inner = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// Spec mcp §3.2's standalone child handle: `h_` + base64url, unpadded, of
/// HMAC-SHA-256(authority, "via-mcp-child\0" + node + "\0" + key).
fn derived_handle(authority: &str, node: &str, key: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let message = format!("via-mcp-child\0{node}\0{key}");
    let digest = hmac_sha256(authority.as_bytes(), message.as_bytes());
    let mut bits = 0_u32;
    let mut held = 0;
    let mut handle = String::from("h_");
    for byte in digest {
        bits = (bits << 8) | u32::from(byte);
        held += 8;
        while held >= 6 {
            held -= 6;
            handle.push(char::from(ALPHABET[((bits >> held) & 63) as usize]));
        }
    }
    if held > 0 {
        handle.push(char::from(ALPHABET[((bits << (6 - held)) & 63) as usize]));
    }
    handle
}

/// A file holding `handle`, named `name`.
fn named_handle_file(
    sandbox: &Sandbox,
    name: &str,
    handle: &str,
) -> Result<PathBuf, ScenarioError> {
    let path = sandbox
        .fixture
        .parent()
        .ok_or_else(|| infra("sandbox has no root"))?
        .join(name);
    fs::write(&path, handle).map_err(infra)?;
    Ok(path)
}

/// Roadmap §M2, `delegate`: under a root the child is the root's; a
/// repeat with the same `key` replays the receipt after the first reply
/// was dropped by the client and after a server restart, and with another
/// argument is `idempotency_conflict`. The derived handle authorizes the
/// child's subtree: a direct C1 `resume` of a grandchild with it succeeds,
/// and as a server's authority it reaches `tree_limit` (passed through
/// with its `data`). `auto` on a route refusing steer queues. No handle
/// appears in any output.
#[test]
#[expect(clippy::too_many_lines, reason = "one delegation's whole life")]
fn mcp_e2e_delegate_replays_by_key_and_its_handle_authorizes_the_subtree() -> TestResult {
    scenario(
        "mcp_e2e_delegate",
        |_| {
            json!({"scripts":[turn_of(1, "c1", &[]), turn_of(2, "c2", &[]),
                turn_of(1, "g1", &[]), turn_of(2, "g2", &[])]})
        },
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut outputs = Vec::new();
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let args = delegating(sandbox, "k1", "c1")?;
            // The client drops the first reply unread.
            server.call(1, "delegate", &args)?;
            let first = server.read(2, "delegate", &args)?;
            let child = text(&first, "session")?;
            check(
                first["parent"] == root
                    && first["root"] == root
                    && first["depth"] == 1
                    && first["turn"] == format!("{child}/1")
                    && first["key"] == "k1",
                || format!("the child is not the root's: {first}"),
            )?;
            check(
                sandbox.count("SELECT count(*) FROM sessions WHERE label='c1'")? == 1,
                || "the repeat started a second child".to_owned(),
            )?;
            let mut other = args.clone();
            other["prompt"] = json!("c1, changed");
            let conflict = server.refused(3, "delegate", &other)?;
            check(
                conflict["kind"] == "invalid_params"
                    && conflict["data"]["kind2"] == "idempotency_conflict",
                || format!("another argument: {conflict}"),
            )?;
            outputs.push(server.close()?);
            // A restarted server derives the same handle: the same receipt.
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let again = server.read(1, "delegate", &args)?;
            check(again == first, || {
                format!("after a restart: {again}, first {first}")
            })?;
            check(
                mcp_wait(&mut server, 2, &format!("{child}/1"))? == "completed",
                || "c1 did not complete".to_owned(),
            )?;
            // The fake's route refuses steer: `auto` queues.
            let auto = server.read(
                3,
                "send",
                &json!({"key": "a1", "session": child, "prompt": "c2", "mode": "auto"}),
            )?;
            check(
                auto["delivered_as"] == "queued" && auto["turn"] == format!("{child}/2"),
                || format!("auto on a route refusing steer: {auto}"),
            )?;
            check(
                mcp_wait(&mut server, 4, &format!("{child}/2"))? == "completed",
                || "c2 did not complete".to_owned(),
            )?;
            // A grandchild under the child; the derived handle resumes it.
            let grandchild = spawn(sandbox, evidence, "g1", Some((&child, &handle)), "g1")?;
            wait_done(sandbox, evidence, &grandchild)?;
            let derived = derived_handle(ROOT_HANDLE, &root, "k1");
            let mut raw = Raw::open(sandbox)?;
            let resume = |id, handle: &str| {
                request(
                    id,
                    "resume",
                    &json!({"session": grandchild, "handle": handle, "prompt": "g2"}),
                )
            };
            let wrong = raw.exchange(&resume(5, OTHER_HANDLE))?;
            check(wrong["error"]["data"]["kind"] == "invalid_handle", || {
                format!("another handle resumed: {wrong}")
            })?;
            let resumed = raw.exchange(&resume(6, &derived))?;
            check(
                resumed["result"]["turn"] == format!("{grandchild}/2"),
                || format!("the derived handle did not resume the grandchild: {resumed}"),
            )?;
            check(
                mcp_wait(&mut server, 5, &format!("{grandchild}/2"))? == "completed",
                || "g2 did not complete".to_owned(),
            )?;
            outputs.push(server.close()?);
            // With the derived handle as its authority, a server for the
            // grandchild (depth 2 = max_depth) is refused `tree_limit`.
            let derived_file = named_handle_file(sandbox, "derived.handle", &derived)?;
            let mut deep = Mcp::standalone(sandbox, &grandchild, &derived_file)?;
            deep.init()?;
            let limit = deep.refused(1, "delegate", &delegating(sandbox, "k9", "x")?)?;
            check(
                limit["kind"] == "tree_limit" && limit["data"]["limit"] == "max_depth",
                || format!("tree_limit with its data: {limit}"),
            )?;
            outputs.push(deep.close()?);
            for (status, transcript, stderr) in &outputs {
                check(status.code() == Some(0), || format!("exit {status}"))?;
                for secret in [derived.as_bytes(), ROOT_HANDLE.as_bytes()] {
                    check(
                        !contains(transcript, secret) && !contains(stderr, secret),
                        || "a handle was written by the server".to_owned(),
                    )?;
                }
            }
            record(sandbox, evidence)
        },
    )
}

/// Roadmap §M2, `send`, on the fake's steerable turn: `steer` steers;
/// `auto` on a running turn steers and its repeat after the turn ended
/// replays the steer; `auto` on an idle session queues and its repeat
/// while that turn runs replays the stored steer refusal and then the
/// stored receipt, steering nothing; `queue` twice with one key queues
/// once.
#[test]
fn mcp_e2e_send_steers_queues_and_replays_both_auto_outcomes() -> TestResult {
    scenario(
        "mcp_e2e_send",
        |_| {
            let mut s1 = steer_steps(1, None);
            s1.extend(steer_steps(1, None));
            json!({"profile": steer_profile(), "scripts":[
                turn_of(1, "s1", &s1),
                turn_of(2, "s2", &[json!({"action":"gate","name":"s2"})]),
                turn_of(3, "s3", &[])]})
        },
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let s = text(
                &server.read(1, "delegate", &delegating(sandbox, "ks", "s1")?)?,
                "session",
            )?;
            await_accepted(sandbox, &s, 1)?;
            let steered = server.read(
                2,
                "send",
                &json!({"key": "st", "session": s, "prompt": "more", "mode": "steer"}),
            )?;
            check(
                steered
                    == json!({"delivered_as": "steered", "turn": format!("{s}/1"),
                        "delivery": "injected", "key": "st"}),
                || format!("steer: {steered}"),
            )?;
            let auto = json!({"key": "au", "session": s, "prompt": "more", "mode": "auto"});
            let auto_steered = server.read(3, "send", &auto)?;
            check(auto_steered["delivered_as"] == "steered", || {
                format!("auto on a running steerable turn: {auto_steered}")
            })?;
            check(
                mcp_wait(&mut server, 4, &format!("{s}/1"))? == "completed",
                || "s1 did not complete".to_owned(),
            )?;
            // Idle now: the repeat replays the stored steer, queues nothing.
            let replayed = server.read(5, "send", &auto)?;
            check(replayed == auto_steered, || {
                format!("auto's steer replay: {replayed}, first {auto_steered}")
            })?;
            check(turns_of(sandbox, &s)? == 1, || {
                "the repeat queued a turn".to_owned()
            })?;
            let idle = json!({"key": "aq", "session": s, "prompt": "s2", "mode": "auto"});
            let queued = server.read(6, "send", &idle)?;
            check(
                queued["delivered_as"] == "queued" && queued["turn"] == format!("{s}/2"),
                || format!("auto on an idle session: {queued}"),
            )?;
            sandbox.await_gate("s2")?;
            // s2 runs and takes steers, but the repeat replays both stored
            // outcomes: the steer's refusal, then the receipt.
            let again = server.read(7, "send", &idle)?;
            check(again == queued, || {
                format!("auto's queue replay: {again}, first {queued}")
            })?;
            let delivered = server.read(
                8,
                "events",
                &json!({"target": s, "types": ["steer.delivered"]}),
            )?;
            check(
                delivered["events"].as_array().map(Vec::len) == Some(2)
                    && turns_of(sandbox, &s)? == 2,
                || format!("a replay steered or queued: {delivered}"),
            )?;
            let queue = json!({"key": "q1", "session": s, "prompt": "s3"});
            let once = server.read(9, "send", &queue)?;
            let twice = server.read(10, "send", &queue)?;
            check(
                once == twice && once["turn"] == format!("{s}/3") && turns_of(sandbox, &s)? == 3,
                || format!("queue twice with one key: {once} {twice}"),
            )?;
            sandbox.release_gate("s2")?;
            check(
                mcp_wait(&mut server, 11, &format!("{s}/3"))? == "completed",
                || "s3 did not complete".to_owned(),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

/// Arms `point` to pause at its next hit; the occurrence.
#[cfg(feature = "test-failpoints")]
fn pause_next(
    controller: &failpoints::Failpoints,
    dir: &Path,
    point: &str,
) -> Result<u64, ScenarioError> {
    let next = hits::hits(dir, point).map_err(infra)? + 1;
    controller.arm(point, next, "pause").map_err(infra)?;
    Ok(next)
}

/// Roadmap §M2, the plain-`cancel` address rule: a cancel of `s_…/1` whose
/// reply is lost (the MCP call is cancelled while the daemon holds it at
/// `core.cancel.admitted`) ends turn 1; once turn 2 runs, the repeat
/// answers about turn 1 (`already_terminal`) and leaves turn 2 running.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_repeated_plain_cancel_names_its_turn_not_a_successor() -> TestResult {
    const ADMITTED: &str = "core.cancel.admitted";
    scenario(
        "mcp_e2e_plain_cancel",
        |_| {
            json!({"scripts":[interrupted(1, "x1"),
                turn_of(2, "x2", &[json!({"action":"gate","name":"x2"})])]})
        },
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, ADMITTED).map_err(infra)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let x = text(
                &server.read(1, "delegate", &delegating(sandbox, "kx", "x1")?)?,
                "session",
            )?;
            await_accepted(sandbox, &x, 1)?;
            let cancel = json!({"target": format!("{x}/1")});
            let next = pause_next(&controller, &dir, ADMITTED)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"cancel","arguments":cancel}}))?;
            controller
                .wait_ack(ADMITTED, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            // The reply is lost to the client.
            server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":2}}))?;
            controller.disarm(ADMITTED).map_err(infra)?;
            controller.release(ADMITTED, next).map_err(infra)?;
            check(
                mcp_wait(&mut server, 3, &format!("{x}/1"))? == "cancelled",
                || "x1 was not cancelled".to_owned(),
            )?;
            let queued = server.read(
                4,
                "send",
                &json!({"key": "kx2", "session": x, "prompt": "x2"}),
            )?;
            check(queued["turn"] == format!("{x}/2"), || {
                format!("x2: {queued}")
            })?;
            sandbox.await_gate("x2")?;
            let repeat = server.read(5, "cancel", &cancel)?;
            check(
                repeat["turn"] == format!("{x}/1") && repeat["already_terminal"] == true,
                || format!("the repeat is not about turn 1: {repeat}"),
            )?;
            check(
                sandbox.count(&format!(
                    "SELECT count(*) FROM turns WHERE session_id='{x}' AND number=2 \
                     AND state='running'"
                ))? == 1,
                || "the repeat touched turn 2".to_owned(),
            )?;
            sandbox.release_gate("x2")?;
            check(
                mcp_wait(&mut server, 6, &format!("{x}/2"))? == "completed",
                || "x2 did not complete".to_owned(),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

/// A held mutation's MCP call `id` (sent already) cancelled three times,
/// a `status` queued behind it, the one-connection check, then `release`
/// lets the mutation reply: the queued call is answered after it.
#[cfg(feature = "test-failpoints")]
fn cancelled_mutation_drains(
    server: &mut Mcp,
    probe: &mut Raw,
    baseline: &[String],
    id: u64,
    release: impl FnOnce() -> Result<(), ScenarioError>,
) -> Result<(), ScenarioError> {
    for _ in 0..3 {
        server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
            "params":{"requestId":id}}))?;
    }
    server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"status","arguments":{}}}))?;
    drained_on_one_connection(server, probe, baseline)?;
    release()?;
    let reply = server.recv()?;
    check(
        reply["id"] == 3 && reply["result"]["isError"] == false,
        || format!("the queued call, after the drain: {reply}"),
    )
}

/// Roadmap §M2: cancellation during a `steer` the fake vendor holds before
/// its delivery, and during a plain `close` held in the daemon
/// (`core.close.before_subscribe`): no response, the server keeps one
/// daemon socket until the reply drains, and repeated cancellations never
/// raise `sockets.in_use` above the drained one and the probe.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_cancelled_blocked_steer_or_close_drains_on_one_connection() -> TestResult {
    const CLOSE: &str = "core.close.before_subscribe";
    scenario(
        "mcp_e2e_drain_mutations",
        |_| {
            json!({"profile": steer_profile(), "scripts":[
                turn_of(1, "s1", &steer_steps(1, Some("steer"))), turn_of(1, "c1", &[])]})
        },
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, CLOSE).map_err(infra)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut probe = Raw::open(sandbox)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let s = text(
                &server.read(1, "delegate", &delegating(sandbox, "ks", "s1")?)?,
                "session",
            )?;
            let c = text(
                &server.read(1, "delegate", &delegating(sandbox, "kc", "c1")?)?,
                "session",
            )?;
            check(
                mcp_wait(&mut server, 1, &format!("{c}/1"))? == "completed",
                || "c1 did not complete".to_owned(),
            )?;
            await_accepted(sandbox, &s, 1)?;
            let baseline = sockets_of(server.child.id(), &[])?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"send","arguments":
                    {"key": "st", "session": s, "prompt": "more", "mode": "steer"}}}))?;
            sandbox.await_gate("steer")?;
            cancelled_mutation_drains(&mut server, &mut probe, &baseline, 2, || {
                sandbox.release_gate("steer")
            })?;
            check(
                mcp_wait(&mut server, 4, &format!("{s}/1"))? == "completed",
                || "s1 did not complete".to_owned(),
            )?;
            let next = pause_next(&controller, &dir, CLOSE)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"close","arguments":{"session": c}}}))?;
            controller
                .wait_ack(CLOSE, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            cancelled_mutation_drains(&mut server, &mut probe, &baseline, 2, || {
                controller.disarm(CLOSE).map_err(infra)?;
                controller.release(CLOSE, next).map_err(infra)
            })?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

/// Closes `server`'s stdin while its mutation is held in the daemon: it
/// exits 0 at once, without waiting for the drain.
#[cfg(feature = "test-failpoints")]
fn exits_at_once(server: Mcp) -> Result<(), ScenarioError> {
    let started = Instant::now();
    let (status, _, _) = server.close()?;
    check(
        status.code() == Some(0) && started.elapsed() < Duration::from_secs(5),
        || format!("exit {status} after {:?}", started.elapsed()),
    )
}

/// Roadmap §M2, shutdown during a drain and recovery by repeating: a
/// plain `close` held in the daemon, and a `delegate` held after its
/// receipt committed (`store.spawn.after_commit`): at stdin EOF the server
/// exits at once; the daemon still completes the request, and a repeat
/// from a new server returns its stored result. A `delegate` whose MCP
/// call is cancelled after the commit replays the same way.
#[cfg(feature = "test-failpoints")]
#[test]
#[expect(clippy::too_many_lines, reason = "three held mutations in turn")]
fn mcp_e2e_a_held_mutation_outlives_its_server_and_its_repeat_returns_the_result() -> TestResult {
    const CLOSE: &str = "core.close.before_subscribe";
    const SPAWN: &str = "store.spawn.after_commit";
    scenario(
        "mcp_e2e_held_mutations",
        |_| {
            json!({"scripts":[turn_of(1, "y1", &[]), turn_of(1, "h1", &[]),
                turn_of(1, "k1", &[])]})
        },
        |sandbox, evidence| {
            let (controller, dir) = failpoints(sandbox)?;
            hits::count(&dir, CLOSE).map_err(infra)?;
            hits::count(&dir, SPAWN).map_err(infra)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let y = text(
                &server.read(1, "delegate", &delegating(sandbox, "ky", "y1")?)?,
                "session",
            )?;
            check(
                mcp_wait(&mut server, 2, &format!("{y}/1"))? == "completed",
                || "y1 did not complete".to_owned(),
            )?;
            // A held close, then EOF.
            let next = pause_next(&controller, &dir, CLOSE)?;
            server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"close","arguments":{"session": y}}}))?;
            controller
                .wait_ack(CLOSE, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            exits_at_once(server)?;
            controller.disarm(CLOSE).map_err(infra)?;
            controller.release(CLOSE, next).map_err(infra)?;
            await_count(
                sandbox,
                &format!("SELECT count(*) FROM sessions WHERE id='{y}' AND state='closed'"),
                1,
            )?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let closed = server.read(1, "close", &json!({"session": y}))?;
            check(
                closed["session_id"] == y && closed["state"] == "closed",
                || format!("the repeated close: {closed}"),
            )?;
            // A held delegate, then EOF.
            let held = delegating(sandbox, "kh", "h1")?;
            let next = pause_next(&controller, &dir, SPAWN)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"delegate","arguments":held}}))?;
            controller
                .wait_ack(SPAWN, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            exits_at_once(server)?;
            controller.disarm(SPAWN).map_err(infra)?;
            controller.release(SPAWN, next).map_err(infra)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            let receipt = server.read(1, "delegate", &held)?;
            let h = text(&receipt, "session")?;
            check(
                sandbox.count(&format!(
                    "SELECT count(*) FROM sessions WHERE label='h1' AND id='{h}'"
                ))? == 1
                    && sandbox.count("SELECT count(*) FROM sessions WHERE label='h1'")? == 1,
                || format!("the repeat is not the held spawn's receipt: {receipt}"),
            )?;
            // A delegate whose MCP call is cancelled after the commit.
            let cancelled = delegating(sandbox, "kk", "k1")?;
            // Arming cleared the point's counted markers: the next hit is
            // the one after the held spawn's.
            let next = next + 1;
            controller.arm(SPAWN, next, "pause").map_err(infra)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
                "params":{"name":"delegate","arguments":cancelled}}))?;
            controller
                .wait_ack(SPAWN, next, "pause", daemon.pid(), REPLY)
                .map_err(infra)?;
            server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                "params":{"requestId":2}}))?;
            controller.disarm(SPAWN).map_err(infra)?;
            controller.release(SPAWN, next).map_err(infra)?;
            let replayed = server.read(3, "delegate", &cancelled)?;
            let k = text(&replayed, "session")?;
            check(
                sandbox.count(&format!(
                    "SELECT count(*) FROM sessions WHERE label='k1' AND id='{k}'"
                ))? == 1
                    && sandbox.count("SELECT count(*) FROM sessions WHERE label='k1'")? == 1,
                || format!("the repeat after a cancelled call: {replayed}"),
            )?;
            for (id, session) in [(4, &h), (5, &k)] {
                check(
                    mcp_wait(&mut server, id, &format!("{session}/1"))? == "completed",
                    || format!("{session} did not complete"),
                )?;
            }
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}

/// Roadmap §M2: a failpoint drops the daemon's reply to a `delegate` (the
/// daemon dies right after the receipt's commit): `outcome_unknown` with
/// the key; after a restart the repeat returns the receipt of the one
/// session the commit made, whose turn then runs.
#[cfg(feature = "test-failpoints")]
#[test]
fn mcp_e2e_a_delegate_whose_reply_was_dropped_is_outcome_unknown_and_replays() -> TestResult {
    const SPAWN: &str = "store.spawn.after_commit";
    scenario(
        "mcp_e2e_dropped_spawn_reply",
        |_| json!({"scripts":[turn_of(1, "d1", &[])]}),
        |sandbox, evidence| {
            let (controller, _) = failpoints(sandbox)?;
            let daemon = Daemon::start_with(sandbox, evidence, |command| {
                controller.activate(command);
            })?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            server.read(1, "status", &json!({}))?;
            controller.arm(SPAWN, 1, "crash").map_err(infra)?;
            let args = delegating(sandbox, "kd", "d1")?;
            let unknown = server.refused(2, "delegate", &args)?;
            check(
                unknown["kind"] == "outcome_unknown"
                    && unknown["data"] == json!({"method": "spawn", "key": "kd"}),
                || format!("a dropped reply: {unknown}"),
            )?;
            controller.disarm(SPAWN).map_err(infra)?;
            daemon.shutdown()?;
            let _daemon = Daemon::start(sandbox, evidence)?;
            let receipt = server.read(3, "delegate", &args)?;
            let d = text(&receipt, "session")?;
            check(
                sandbox.count(&format!(
                    "SELECT count(*) FROM sessions WHERE label='d1' AND id='{d}'"
                ))? == 1
                    && sandbox.count("SELECT count(*) FROM sessions WHERE label='d1'")? == 1,
                || format!("the repeat is not the committed receipt: {receipt}"),
            )?;
            check(
                mcp_wait(&mut server, 4, &format!("{d}/1"))? == "completed",
                || "d1 did not run".to_owned(),
            )?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            record(sandbox, evidence)
        },
    )
}
