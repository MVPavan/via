//! `via mcp` (roadmap `docs/workstreams/mcp/roadmap.md` §M1) through the
//! real binary, a real daemon and Store, and the fake vendor: each read
//! tool's result against its C1 method's, the scope rule and node
//! validation, the standalone guard's process shapes (spec
//! `docs/specs/mcp.md` §2.4), socket contention and its counter, a
//! cancelled wait releasing its daemon waiter, and a secrecy scan. The
//! protocol, admission, deadline and drain cases run in-process with
//! paused time (`src/mcp/tests.rs`).

#[path = "support/daemon.rs"]
#[expect(dead_code, reason = "shared support; this file uses part of it")]
mod daemon;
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
        {"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{}}},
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

/// An MCP cancellation of a pending `wait` closes its connection: the
/// daemon releases the waiter and its slot, and the call gets no reply.
#[test]
fn mcp_e2e_a_cancelled_wait_releases_its_daemon_waiter() -> TestResult {
    scenario(
        "mcp_e2e_cancel_wait",
        |_| json!({"scripts":[turn_script("held", &[], Some("held"))]}),
        |sandbox, evidence| {
            let _daemon = Daemon::start(sandbox, evidence)?;
            let handle = handle_file(sandbox, ROOT_HANDLE)?;
            let root = root_open(sandbox, evidence, "root_open", ROOT_HANDLE)?;
            let session = spawn(sandbox, evidence, "held", Some((&root, &handle)), "held")?;
            sandbox.await_gate("held")?;
            let mut probe = Raw::open(sandbox)?;
            let mut server = Mcp::standalone(sandbox, &root, &handle)?;
            server.init()?;
            // The node's facts are read once; the tree wait on the node then
            // needs no scope read, so its one connection is the wait's.
            server.read(1, "status", &json!({}))?;
            server.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"wait","arguments":{"target": root, "tree": true, "timeout_ms": 60_000}}}))?;
            await_sockets(&mut probe, |sockets| sockets["in_use"] == 2)?;
            server.send(&json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":3}}))?;
            await_sockets(&mut probe, |sockets| sockets["in_use"] == 1)?;
            server.send(&json!({"jsonrpc":"2.0","id":2,"method":"ping"}))?;
            let pong = server.recv()?;
            check(pong["id"] == 2, || {
                format!("the cancelled call was answered: {pong}")
            })?;
            let (status, _, _) = server.close()?;
            check(status.code() == Some(0), || format!("exit {status}"))?;
            sandbox.release_gate("held")?;
            wait_done(sandbox, evidence, &session)?;
            record(sandbox, evidence)
        },
    )
}
