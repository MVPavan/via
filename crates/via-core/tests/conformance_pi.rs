//! C2 conformance cases for the Pi RPC adapter, the packet's §8 fixture
//! tests (`via-jt8.3.1`; `docs/specs/vendors/pi.md`), red until
//! `via-jt8.3.2`'s adapter makes them pass.
//!
//! Each named test drives the real `pi-rpc` route against `via-fake-agent`
//! replaying Pi's RPC records (packet §5.1): the canonical shapes are
//! fixtures in `crates/via-adapters/tests/fixtures/pi/`, and the variants a
//! test needs are built here from the same record builders and replayed
//! from a scratch directory, never written under the fixtures. Selection:
//! `cargo nextest run --locked --workspace -E 'test(/^pi_/)'`.
//!
//! # Fixture argv
//!
//! The recipe of packet §4.1 with the harness's default inheritance (OD2:
//! skills and instruction files on, so neither `-ns` nor `-nc`):
//! `--mode rpc --model openai/gpt-6-luna [--thinking L] --session-dir
//! {capture sdir} (--session-id | --session) <ID> --tools
//! read,bash,edit,write --no-approve -ne -np [--append-system-prompt
//! {capture ins}] --offline`. The ID is pinned literally: the derived ID of
//! the harness's first session `s_000000000001` (packet §2.2), so a driver
//! that derives another ID, or continues with the wrong flag, fails the
//! replay's argv check.
//!
//! # Versions
//!
//! The fake is a native binary with no `package.json` near it, so a turn's
//! instance reports `vendor_version: null`, `untested` (packet §3); only
//! `pi_version_read` lays out a package and states the instance.

#[path = "support/conformance_drive.rs"]
mod conformance_drive;
#[path = "support/conformance_expect.rs"]
mod conformance_expect;
#[path = "support/conformance_run.rs"]
mod conformance_run;

use std::path::{Path, PathBuf};

use conformance_drive::Pure;
use conformance_expect::Outcome;
use conformance_run::{Abandon, Knobs};
use serde_json::{Value, json};

/// The bead whose adapter makes these cases pass.
const ADAPTER_BEAD: &str = "via-jt8.3.2";

/// The derived Pi session ID of the harness's first session,
/// `s_000000000001`: SHA-256 over `"via pi session s_000000000001"`, laid
/// out as a version-4 UUID (packet §2.2).
const SID: &str = "187d2602-5d80-45de-a2b2-2080d91eb589";

/// Another Pi session's ID, as `get_state` might report it.
const OTHER_SID: &str = "01a1011e-37f7-7153-82f3-83ed1f708ab9";

/// The one live-qualified model (packet §1), provider-qualified.
const MODEL: &str = "openai/gpt-6-luna";

/// The recipe's explicit tool list (packet §4.1).
const TOOLS: &str = "read,bash,edit,write";

/// The fixture deadline of every built lifetime.
const DEADLINE_MS: u64 = 20_000;

/// The failure text a refused prompt carries in Pi (E29): never copied.
const NO_KEY: &str = "No API key found for the selected model.";

/// A key-like fragment as Pi's 401 echoes it (E53), masked as there; it
/// must never leave the vendor record.
const KEY_FRAGMENT: &str = "zz-via-p************-000";

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../via-adapters/tests/fixtures/pi")
}

// ---------------------------------------------------------------------
// Record builders (packet §5.1).
// ---------------------------------------------------------------------

/// How one launch is started (packet §4.1).
#[derive(Clone, Copy, Default)]
struct Argv {
    /// `--session ID` (a confirmed session) instead of `--session-id ID`.
    resume: bool,
    /// `--thinking LEVEL`.
    thinking: Option<&'static str>,
    /// `--append-system-prompt <file>`.
    instructions: bool,
}

/// The recipe's argv for `launch`.
fn argv(launch: Argv) -> Value {
    let mut argv = vec![
        json!("--mode"),
        json!("rpc"),
        json!("--model"),
        json!(MODEL),
    ];
    if let Some(level) = launch.thinking {
        argv.extend([json!("--thinking"), json!(level)]);
    }
    argv.extend([json!("--session-dir"), json!({"capture": "sdir"})]);
    let flag = if launch.resume {
        "--session"
    } else {
        "--session-id"
    };
    argv.extend([json!(flag), json!(SID)]);
    argv.extend(["--tools", TOOLS, "--no-approve", "-ne", "-np"].map(|arg| json!(arg)));
    if launch.instructions {
        argv.extend([json!("--append-system-prompt"), json!({"capture": "ins"})]);
    }
    argv.push(json!("--offline"));
    Value::Array(argv)
}

/// One lifetime (a launch's fixture) of `argv` and `steps`.
fn lifetime(argv: Value, steps: Vec<Value>) -> Value {
    let mut lifetime = json!({"deadline_ms": DEADLINE_MS});
    lifetime["argv"] = argv;
    lifetime["steps"] = Value::Array(steps);
    lifetime
}

/// A replay of one launch.
fn single(source: &str, argv: Value, steps: Vec<Value>) -> Value {
    let mut replay = lifetime(argv, steps);
    replay["source"] = json!(source);
    replay
}

/// A replay of several launches, one lifetime each.
fn lifetimes(source: &str, lifetimes: Vec<Value>) -> Value {
    let mut replay = json!({"source": source});
    replay["lifetimes"] = Value::Array(lifetimes);
    replay
}

/// Removes `key` from the object `value`: the field is then unstated.
fn unset(value: &mut Value, key: &str) {
    if let Some(object) = value.as_object_mut() {
        object.remove(key);
    }
}

/// An emit step of `line`, verbatim.
fn emit_line(line: &str) -> Value {
    json!({"emit": {"line": line}})
}

/// An emit step of one record.
fn emit(record: &Value) -> Value {
    emit_line(&record.to_string())
}

/// An expect step taking one line that holds `line`.
fn expect_line(line: Value) -> Value {
    let mut step = json!({"expect": {}});
    step["expect"]["line"] = line;
    step
}

/// An expect step capturing the line's `id` as `name`.
fn expect_id(line: Value, name: &str) -> Value {
    let mut step = json!({"expect": {"capture": {name: "/id"}}});
    step["expect"]["line"] = line;
    step
}

/// A response to the command whose captured `id` is `id`: `body` is its
/// `data` on success, its `error` otherwise.
fn reply(id: &str, command: &str, success: bool, body: &Value) -> String {
    let mut record = json!({
        "id": "@ID@", "type": "response", "command": command, "success": success,
    });
    if success {
        if !body.is_null() {
            record["data"] = body.clone();
        }
    } else {
        record["error"] = body.clone();
    }
    record
        .to_string()
        .replacen("\"@ID@\"", &format!("${{{id}}}"), 1)
}

/// What the handshake's three replies say (packet §2.1 step 3).
#[derive(Clone)]
struct State {
    session_id: &'static str,
    provider: &'static str,
    model: &'static str,
    thinking: &'static str,
    models: Value,
    commands: Value,
}

impl Default for State {
    fn default() -> Self {
        Self {
            session_id: SID,
            provider: "openai",
            model: "gpt-6-luna",
            thinking: "off",
            models: json!([
                {"provider": "openai", "id": "gpt-6-luna", "name": "GPT-6 Luna"},
                {"provider": "openai", "id": "gpt-6-sol", "name": "GPT-6 Sol"},
            ]),
            commands: json!([
                {"name": "skill:review", "description": "Review a change", "source": "skill"},
            ]),
        }
    }
}

/// The session file Pi names for `session_id` in the session directory.
fn session_file(session_id: &str) -> String {
    format!("${{sdir}}/2026-10-06T00-00-00-000Z_{session_id}.jsonl")
}

/// The three handshake commands, then their replies, in order.
fn handshake(state: &State) -> Vec<Value> {
    let get_state = json!({
        "model": {"provider": state.provider, "id": state.model, "name": "GPT-6 Luna"},
        "thinkingLevel": state.thinking,
        "isStreaming": false,
        "isCompacting": false,
        "sessionFile": session_file(state.session_id),
        "sessionId": state.session_id,
        "messageCount": 0,
        "pendingMessageCount": 0,
    });
    vec![
        expect_id(json!({"type": "get_state"}), "gs"),
        expect_id(json!({"type": "get_available_models"}), "gm"),
        expect_id(json!({"type": "get_commands"}), "gc"),
        emit_line(&reply("gs", "get_state", true, &get_state)),
        emit_line(&reply(
            "gm",
            "get_available_models",
            true,
            &json!({"models": state.models}),
        )),
        emit_line(&reply(
            "gc",
            "get_commands",
            true,
            &json!({"commands": state.commands}),
        )),
    ]
}

/// The prompt line VIA writes for `text`.
fn expect_prompt(text: &str) -> Value {
    expect_id(json!({"type": "prompt", "message": text}), "p")
}

/// The prompt's `started` reply: acceptance (packet §2.1 step 4).
fn started() -> Value {
    emit_line(&reply(
        "p",
        "prompt",
        true,
        &json!({"disposition": "started"}),
    ))
}

/// The prompt line and its `started` reply.
fn prompt(text: &str) -> Vec<Value> {
    vec![expect_prompt(text), started()]
}

/// `agent_start`, `turn_start` and the user message's echo of `text`.
fn echo(text: &str) -> Vec<Value> {
    let user = json!({"role": "user", "content": [{"type": "text", "text": text}], "timestamp": 1});
    vec![
        emit(&json!({"type": "agent_start"})),
        emit(&json!({"type": "turn_start"})),
        emit(&json!({"type": "message_start", "message": user})),
        emit(&json!({"type": "message_end", "message": user})),
    ]
}

/// One model call's usage, as Pi reports it (E24): `input` excludes cache
/// reads.
fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64, cost: f64) -> Value {
    json!({
        "input": input, "output": output, "cacheRead": cache_read,
        "cacheWrite": cache_write, "reasoning": 0,
        "totalTokens": input + output + cache_read + cache_write,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": cost},
    })
}

/// Usage of a call that reported none: all zero (E26).
fn zero_usage() -> Value {
    usage(0, 0, 0, 0, 0.0)
}

/// The canonical call's usage: 80 + 20 cached in, 10 out, $0.5.
fn canonical_usage() -> Value {
    usage(80, 10, 20, 0, 0.5)
}

/// An assistant message with `content`, `stop` and `usage`.
fn assistant(content: Value, stop: &str, usage: &Value, error: Option<&str>) -> Value {
    let mut message = json!({
        "role": "assistant", "api": "openai-responses",
        "provider": "openai", "model": "gpt-6-luna", "usage": usage,
        "stopReason": stop, "timestamp": 2,
    });
    message["content"] = content;
    if let Some(error) = error {
        message["errorMessage"] = json!(error);
    }
    message
}

/// The `message_end` of `message`.
fn message_end(message: &Value) -> Value {
    emit(&json!({"type": "message_end", "message": message}))
}

/// A `message_update` of the streaming event `event`.
fn update(event: Value) -> Value {
    let mut record = json!({
        "type": "message_update",
        // Cumulative; never a usage sample (packet §5.5).
        "usage": usage(70, 3, 0, 0, 0.25),
    });
    record["assistantMessageEvent"] = event;
    emit(&record)
}

/// One streamed text answer: start, the deltas, end, and its `message_end`
/// with `stop` and `usage`.
fn answer(text: &str, stop: &str, usage: &Value) -> Vec<Value> {
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    let mut steps = vec![
        emit(&json!({"type": "message_start", "message": pending})),
        update(json!({"type": "text_start", "contentIndex": 0})),
        update(json!({"type": "text_delta", "contentIndex": 0, "delta": text})),
        update(json!({"type": "text_end", "contentIndex": 0, "content": text})),
    ];
    let done = assistant(json!([{"type": "text", "text": text}]), stop, usage, None);
    steps.push(message_end(&done));
    steps
}

/// One tool call, `call_1` of `bash`, as an assistant `toolUse` message and
/// its execution start (the tool then runs).
fn tool_call(usage: &Value) -> Vec<Value> {
    let call = json!([{"type": "toolCall", "id": "call_1", "name": "bash",
        "arguments": {"command": "sleep 30"}}]);
    vec![
        update(
            json!({"type": "toolcall_start", "contentIndex": 0, "id": "call_1", "toolName": "bash"}),
        ),
        message_end(&assistant(call, "toolUse", usage, None)),
        emit(
            &json!({"type": "tool_execution_start", "toolCallId": "call_1",
            "toolName": "bash", "args": {"command": "sleep 30"}}),
        ),
    ]
}

/// The tool's end, its result message and the next call's `turn_start`.
fn tool_end(error: bool) -> Vec<Value> {
    let text = if error { "Command aborted" } else { "done\n" };
    let result = json!({"role": "toolResult", "toolCallId": "call_1", "toolName": "bash",
        "content": [{"type": "text", "text": text}], "isError": error, "timestamp": 3});
    vec![
        emit(
            &json!({"type": "tool_execution_end", "toolCallId": "call_1", "toolName": "bash",
            "result": {"content": [{"type": "text", "text": text}]}, "isError": error}),
        ),
        emit(&json!({"type": "message_start", "message": result})),
        emit(&json!({"type": "message_end", "message": result})),
        emit(
            &json!({"type": "turn_end", "message": {"role": "assistant"}, "toolResults": [result]}),
        ),
        emit(&json!({"type": "turn_start"})),
    ]
}

/// `turn_end`, `agent_end` and `agent_settled`; their bodies repeat the
/// last message, which is never normalized again (packet §5.1).
fn settle(last: &Value) -> Vec<Value> {
    vec![
        emit(&json!({"type": "turn_end", "message": last, "toolResults": []})),
        emit(&json!({"type": "agent_end", "messages": [last], "willRetry": false})),
        emit(&json!({"type": "agent_settled"})),
    ]
}

/// The step that seals a lifetime: stdin EOF after `agent_settled`.
fn eof() -> Value {
    json!({"await_eof": {}})
}

/// A whole completed turn on a fresh launch: handshake, prompt, the
/// answer `text` with the canonical usage, settlement and EOF.
fn completed_steps(state: &State, text_prompt: &str, text: &str) -> Vec<Value> {
    let done = assistant(
        json!([{"type": "text", "text": text}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut steps = handshake(state);
    steps.extend(prompt(text_prompt));
    steps.extend(echo(text_prompt));
    steps.extend(answer(text, "stop", &canonical_usage()));
    steps.extend(settle(&done));
    steps.push(eof());
    steps
}

// ---------------------------------------------------------------------
// Expectation builders (the unified schema, `conformance_expect.rs`).
// ---------------------------------------------------------------------

/// A case of `turns` on the one session `main`.
fn case(source: &str, launches: u64, turns: Vec<Value>) -> Value {
    let mut case = json!({
        "source": source,
        "harness": "pi",
        "launches": launches,
        "sessions": {"main": session()},
    });
    case["turns"] = Value::Array(turns);
    case
}

/// The session `main`: the live model, no instructions.
fn session() -> Value {
    json!({"model": MODEL, "instructions": null, "cwd": "/work/project",
        "resume": null, "close": null})
}

/// A turn of `prompt` with `expect`.
fn turn(prompt: &str, expect: Value) -> Value {
    let mut turn = json!({
        "session": "main",
        "start_after": null,
        "params": {"prompt": prompt, "effort": null, "bound": null,
            "output_schema": null, "max_steps": null},
        "tool_grace_ms": null,
        "stop": null,
        "steer": [],
    });
    turn["expect"] = expect;
    turn
}

/// The identity confirmation of `SID` on connection `generation`: the
/// ordinal of its connection among the case's confirming connections.
fn confirmed(generation: u64) -> Value {
    json!({"kind": "session.vendor_identity_confirmed", "vendor_session_id": SID,
        "generation": generation})
}

/// The C1 usage of `samples` canonical calls.
fn canonical_turn_usage(samples: u64) -> Value {
    json!({"from": "samples", "input_tokens": 100 * samples,
        "cached_input_tokens": 20 * samples, "output_tokens": 10 * samples,
        "reasoning_output_tokens": 0, "total_tokens": 110 * samples, "scope": "turn"})
}

/// A turn usage whose every component is unknown (packet §5.5): the
/// all-null aggregate of a turn whose accounting is unavailable.
fn null_usage() -> Value {
    json!({"from": "terminal", "input_tokens": null, "cached_input_tokens": null,
        "output_tokens": null, "reasoning_output_tokens": null, "total_tokens": null,
        "scope": "turn"})
}

/// An estimated turn cost of `usd`.
fn estimated(usd: f64) -> Value {
    json!({"usd": usd, "scope": "turn", "provenance": "estimated"})
}

/// The expectation of a completed turn confirmed on connection
/// `generation` (the ordinal [`confirmed`] states), its final
/// text `text`, one canonical call.
fn completed(generation: u64, text: &str) -> Value {
    json!({
        "plan_refusal": null,
        "rejected": null,
        "accepted": true,
        "terminal": {"status": "completed", "stop_reason": "end_turn",
            "vendor_stop_reason": "stop", "class_hint": null, "cost": estimated(0.5)},
        "usage": canonical_turn_usage(1),
        "final_text": [text],
        "error": null,
        "cleanup": "quiescent",
        "exit": {"code": 0, "signal": null},
        "journal_uncertain": false,
        "group_absent": true,
        "warnings": ["config_switch_unverified"],
        "observations_include": [confirmed(generation), "turn.accepted"],
        "observation_counts": {"turn.accepted": 1, "session.vendor_identity_confirmed": 1},
        "observations_order": ["session.vendor_identity_confirmed", "turn.accepted"],
    })
}

/// A turn that ends before acceptance: `rejected` or `error`, the exit
/// `exit` (null when nothing launched), never confirmed.
fn unaccepted(rejected: Option<&str>, error: Option<&str>, exit: Option<i64>) -> Value {
    let launched = exit.is_some();
    json!({
        "plan_refusal": null,
        "rejected": rejected,
        "accepted": false,
        "terminal": null,
        "final_text": null,
        "error": error,
        "cleanup": "quiescent",
        "exit": exit.map(|code| json!({"code": code, "signal": null})),
        "journal_uncertain": false,
        "group_absent": launched,
        "observations_exclude": ["session.vendor_identity_confirmed", "turn.accepted", "final_text"],
        "observation_counts": {"turn.accepted": 0},
    })
}

/// A turn refused at planning: nothing runs.
fn plan_refused(refusal: &str) -> Value {
    json!({"plan_refusal": refusal, "rejected": null, "accepted": false,
        "terminal": null, "error": null, "cleanup": null, "warnings": [],
        "observations_exclude": ["turn.accepted"], "observation_counts": {"turn.accepted": 0}})
}

// ---------------------------------------------------------------------
// Drivers.
// ---------------------------------------------------------------------

/// The pure half's adapter set, its state directory and case directory,
/// handed to a test's preparation before any turn runs.
type Prepare<'a> = Box<dyn FnOnce(&Pure) -> Result<(), String> + 'a>;

/// What a test reads back once every turn settled.
type Then<'a> = Box<dyn FnOnce(&Pure) -> Result<(), String> + 'a>;

/// Drives a built case: `replay` written to a scratch directory, the pure
/// half, `prepare`, then the run half with `knobs`, and `then` once every
/// turn settled.
fn drive_built(
    name: &str,
    replay: &Value,
    expect: &Value,
    knobs: Knobs,
    prepare: Prepare<'_>,
    then: Then<'_>,
) -> Result<Outcome, String> {
    conformance_expect::validate(expect).map_err(|e| format!("{name}: {e}"))?;
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    let path = dir.path().join(format!("{name}.replay.json"));
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(replay).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let pure = Pure::run("pi", name, expect, &path)?;
    prepare(&pure)?;
    pure.drive_then(expect, &path, knobs, then)
        .map_err(|why| format!("{why} ({ADAPTER_BEAD} variant {name})"))
}

/// [`drive_built`] with no preparation or read-back, then the check.
fn check_built(
    name: &str,
    replay: &Value,
    expect: &Value,
    knobs: Knobs,
) -> Result<Outcome, String> {
    let outcome = drive_built(
        name,
        replay,
        expect,
        knobs,
        Box::new(|_| Ok(())),
        Box::new(|_| Ok(())),
    )
    .map_err(|e| format!("{name}: {e}"))?;
    conformance_expect::check(expect, &outcome).map_err(|e| format!("{name}:\n{e}"))?;
    Ok(outcome)
}

/// Drives fixture `name` from the fixture directory and checks it.
fn check_fixture(name: &str) -> Result<Outcome, String> {
    let expect = conformance_expect::load(&fixtures(), name)?;
    let replay = fixtures().join(format!("{name}.replay.json"));
    let outcome = Pure::run("pi", name, &expect, &replay)
        .and_then(|pure| pure.drive(&expect, &replay, Knobs::default()))
        .map_err(|e| format!("{name}: {e} ({ADAPTER_BEAD} case {name})"))?;
    conformance_expect::check(&expect, &outcome).map_err(|e| format!("{name}:\n{e}"))?;
    Ok(outcome)
}

/// Loads fixture `name`'s replay and expectation.
fn fixture(name: &str) -> Result<(Value, Value), String> {
    let path = fixtures().join(format!("{name}.replay.json"));
    let text = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let replay = serde_json::from_slice(&text).map_err(|e| format!("{name}: {e}"))?;
    Ok((replay, conformance_expect::load(&fixtures(), name)?))
}

/// Every observation of every turn, as text: what a redaction check scans.
fn observed_text(outcome: &Outcome) -> String {
    outcome
        .turns
        .iter()
        .flat_map(|turn| turn.observations.iter())
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The agent directory of a case's state (packet §4.2).
fn agent_dir(pure: &Pure) -> PathBuf {
    pure.state.path().join("vendor").join("pi").join("agent")
}

/// The evidence folder of turn `turn` of the first session.
fn evidence(pure: &Pure, turn: u64) -> PathBuf {
    pure.state
        .path()
        .join("state")
        .join("evidence")
        .join("s_000000000001")
        .join(turn.to_string())
}

// ---------------------------------------------------------------------
// §8 named tests.
// ---------------------------------------------------------------------

/// `pi_plan_pure`: `describe` starts nothing and reports the unread
/// version `null`/`untested`; steer is partial (`require:steer` refused,
/// `steer:partial` passes); the
/// per-turn values the route cannot honour (`max_steps`, `output_schema`,
/// the limited bounds, `network:false`, nonempty `extra_write_dirs`), an
/// effort Pi does not take, a prompt over 524,288 or instructions over
/// 262,144 JSON-encoded bytes, and vendor options are refused before any
/// receipt: no launch, no write.
#[test]
fn pi_plan_pure() {
    let outcome = check_fixture("pi_plan_pure").unwrap();
    assert_eq!(outcome.launches, 0);
    // The size limits, built: too large to keep in a fixture file. The
    // prompt's edge (exactly 524,288 bytes passes) is `pi_record_ceiling`'s.
    let (replay, _) = fixture("pi_plan_pure").unwrap();
    let mut expect = case(
        "pi_plan_pure_sizes",
        0,
        vec![turn(
            &"p".repeat(524_288 - 1),
            plan_refused("invalid_param:prompt"),
        )],
    );
    let mut instructions = turn("Say READY.", plan_refused("invalid_param:instructions"));
    instructions["session"] = json!("long");
    expect["turns"].as_array_mut().unwrap().push(instructions);
    let mut long = session();
    long["instructions"] = json!("i".repeat(262_144 - 1));
    expect["sessions"]["long"] = long;
    check_built("pi_plan_pure_sizes", &replay, &expect, Knobs::default()).unwrap();
}

/// `pi_version_read`: the version is `package.json`'s, found from the
/// resolved entry script (a symlink to it, under `dist/bundle/`, takes the
/// package root's file by the `dist` rule) before the launch, with no
/// version process; it is reported on a turn whose Pi exits before the
/// handshake, and `describe` reports it afterwards. A missing, oversize,
/// non-object or non-string file gives `null`/`untested`, and the turn
/// proceeds.
#[test]
fn pi_version_read() {
    let exited = |name: &str| {
        let replay = single(
            "synthetic (via-jt8.3.1): Pi exits before its handshake replies, as on a bad model (E30)",
            argv(Argv::default()),
            vec![
                expect_line(json!({"type": "get_state"})),
                expect_line(json!({"type": "get_available_models"})),
                expect_line(json!({"type": "get_commands"})),
                json!({"exit": {"code": 1, "stderr": "Error: Model not found.\n"}}),
            ],
        );
        let mut wanted = unaccepted(Some("protocol"), None, Some(1));
        wanted["instance"] = json!({"vendor_version": "1.0.2", "version_status": "tested"});
        (replay, case(name, 1, vec![turn("Say READY.", wanted)]))
    };
    // A package laid out as npm installs Pi: `<pkg>/package.json`,
    // `<pkg>/dist/package.json` (no version) and the entry
    // `<pkg>/dist/bundle/cli.js`, the case's link resolving to it. The
    // entry is a copy: a hard link would change the shared fake's ctime,
    // and with it the file identity every concurrent case's refusal cache
    // is keyed on.
    let layout = |package: Option<&'static [u8]>| -> Prepare<'static> {
        Box::new(move |pure: &Pure| {
            let root = pure.case_dir.path().join("lib").join("pi-coding-agent");
            let bundle = root.join("dist").join("bundle");
            std::fs::create_dir_all(&bundle).map_err(|e| e.to_string())?;
            if let Some(package) = package {
                std::fs::write(root.join("package.json"), package).map_err(|e| e.to_string())?;
            }
            std::fs::write(
                root.join("dist").join("package.json"),
                br#"{"type":"module"}"#,
            )
            .map_err(|e| e.to_string())?;
            let link = pure.fake_link();
            let entry = bundle.join("cli.js");
            let target = std::fs::read_link(&link).map_err(|e| e.to_string())?;
            std::fs::copy(&target, &entry).map_err(|e| e.to_string())?;
            std::fs::remove_file(&link).map_err(|e| e.to_string())?;
            std::os::unix::fs::symlink(&entry, &link).map_err(|e| e.to_string())
        })
    };
    let (replay, expect) = exited("pi_version_read");
    let described = std::cell::RefCell::new(None);
    let outcome = drive_built(
        "pi_version_read",
        &replay,
        &expect,
        Knobs::default(),
        layout(Some(
            br#"{"name":"@earendil-works/pi-coding-agent","version":"1.0.2"}"#,
        )),
        Box::new(|pure: &Pure| {
            let plan = pure
                .set
                .plan(&via_adapters::DescribeRequest {
                    harness: Some("pi".to_owned()),
                    model: Some(MODEL.to_owned()),
                    ..via_adapters::DescribeRequest::default()
                })
                .map_err(|refusal| format!("{refusal:?}"))?;
            *described.borrow_mut() = Some(plan.vendor_version.clone());
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    // One launch, the turn's own: no `--version` process.
    assert_eq!(outcome.launches, 1);
    assert_eq!(
        described.borrow().clone(),
        Some(Some("1.0.2".to_owned())),
        "describe does not report the version read"
    );
    let oversize = {
        let mut text = br#"{"version":"1.0.2","pad":""#.to_vec();
        text.extend(std::iter::repeat_n(b'x', 64 * 1024));
        text.extend(br#""}"#);
        Box::leak(text.into_boxed_slice()) as &'static [u8]
    };
    let long = {
        let text = format!(r#"{{"version":"{}"}}"#, "1".repeat(65));
        Box::leak(text.into_bytes().into_boxed_slice()) as &'static [u8]
    };
    for (name, package) in [
        ("pi_version_read_missing", None),
        ("pi_version_read_oversize", Some(oversize)),
        ("pi_version_read_array", Some(&br#"["1.0.2"]"#[..])),
        ("pi_version_read_number", Some(&br#"{"version":102}"#[..])),
        ("pi_version_read_long", Some(long)),
    ] {
        let (replay, mut expect) = exited(name);
        expect["turns"][0]["expect"]["instance"] =
            json!({"vendor_version": null, "version_status": "untested"});
        let outcome = drive_built(
            name,
            &replay,
            &expect,
            Knobs::default(),
            layout(package),
            Box::new(|_| Ok(())),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        conformance_expect::check(&expect, &outcome).unwrap_or_else(|e| panic!("{name}:\n{e}"));
        assert_eq!(outcome.launches, 1, "{name}: the turn did not proceed");
    }
}

/// One hostile profile (packet §4.3): what is done to the agent directory,
/// and the words the refusal names.
type Hostile = (
    &'static str,
    fn(&Path) -> std::io::Result<()>,
    &'static [&'static str],
);

/// Writes `settings` as the profile's `settings.json`.
fn settings(agent: &Path, settings: &Value) -> std::io::Result<()> {
    std::fs::write(agent.join("settings.json"), settings.to_string())
}

/// `pi_profile_policy`: the allowed set passes, with and without the files
/// Pi creates itself (E59), and its record `pi-profile.json` holds no
/// `deviceId` value or credential bytes. Every hostile profile is refused
/// before any launch, `handshake_refused`, with a message that names the
/// rule and the entry or key but no value; a refusal is never cached, so
/// the fixed profile runs the next turn.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 test: its variants side by side"
)]
fn pi_profile_policy() {
    use std::os::unix::fs::PermissionsExt;
    // Accepted: Pi's own files beside the required settings.
    let replay = single(
        "synthetic (via-jt8.3.1): a canonical turn on a profile with Pi's own files",
        argv(Argv::default()),
        completed_steps(&State::default(), "Say READY.", "READY"),
    );
    let expect = case(
        "pi_profile_policy",
        1,
        vec![turn("Say READY.", completed(1, "READY"))],
    );
    let record = std::cell::RefCell::new(String::new());
    let outcome = drive_built(
        "pi_profile_policy",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|pure: &Pure| {
            let agent = agent_dir(pure);
            let private = |name: &str, bytes: &[u8]| {
                conformance_drive::write_private(&agent.join(name), bytes)
            };
            private(
                "auth.json",
                b"{\"openai\":{\"credential\":\"cred-bytes-not-for-evidence\"}}",
            )?;
            private("models-store.json", b"{\"models\":[]}")?;
            std::fs::remove_file(agent.join("settings.json")).map_err(|e| e.to_string())?;
            private(
                "settings.json",
                json!({"cacheWarming": "off", "defaultProvider": "openai",
                    "defaultModel": "gpt-6-luna", "lastChangelogVersion": "1.0.2",
                    "deviceId": "device-id-not-for-evidence"})
                .to_string()
                .as_bytes(),
            )?;
            std::fs::create_dir(agent.join("bin")).map_err(|e| e.to_string())?;
            private("bin/rg", b"binary")?;
            std::fs::create_dir(agent.join("sessions")).map_err(|e| e.to_string())
        }),
        Box::new(|pure: &Pure| {
            *record.borrow_mut() =
                std::fs::read_to_string(evidence(pure, 1).join("pi-profile.json"))
                    .map_err(|e| format!("pi-profile.json: {e}"))?;
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let record = record.into_inner();
    assert!(
        record.len() <= 4096,
        "pi-profile.json is {} bytes",
        record.len()
    );
    for secret in ["device-id-not-for-evidence", "cred-bytes-not-for-evidence"] {
        assert!(!record.contains(secret), "pi-profile.json holds {secret}");
    }
    for name in ["auth.json", "settings.json", "cacheWarming", "deviceId"] {
        assert!(
            record.contains(name),
            "pi-profile.json does not name {name}"
        );
    }
    // Refused, each by name, with no launch and no value; the profile is
    // then fixed and the next turn runs: the refusal was never cached.
    let hostile: [Hostile; 20] = [
        (
            "shell_prefix",
            |a| {
                settings(
                    a,
                    &json!({"cacheWarming": "off", "shellCommandPrefix": "value-not-for-message"}),
                )
            },
            &["shellCommandPrefix"],
        ),
        (
            "system_md",
            |a| std::fs::write(a.join("SYSTEM.md"), "value-not-for-message"),
            &["SYSTEM.md"],
        ),
        (
            "append_system_md",
            |a| std::fs::write(a.join("APPEND_SYSTEM.md"), "value-not-for-message"),
            &["APPEND_SYSTEM.md"],
        ),
        (
            "models_json",
            |a| std::fs::write(a.join("models.json"), "{}"),
            &["models.json"],
        ),
        (
            "default_thinking",
            |a| {
                settings(
                    a,
                    &json!({"cacheWarming": "off", "defaultThinkingLevel": "value-not-for-message"}),
                )
            },
            &["defaultThinkingLevel"],
        ),
        (
            "unknown_key",
            |a| {
                settings(
                    a,
                    &json!({"cacheWarming": "off", "zzUnknownKey": "value-not-for-message"}),
                )
            },
            &["zzUnknownKey"],
        ),
        (
            "no_cache_warming",
            |a| settings(a, &json!({"defaultModel": "value-not-for-message"})),
            &["cacheWarming"],
        ),
        (
            "cache_warming_on",
            |a| settings(a, &json!({"cacheWarming": "streaming"})),
            &["cacheWarming"],
        ),
        (
            "malformed_value",
            |a| settings(a, &json!({"cacheWarming": "off", "defaultModel": 7})),
            &["defaultModel"],
        ),
        (
            "settings_not_object",
            |a| std::fs::write(a.join("settings.json"), "[\"value-not-for-message\"]"),
            &["settings.json"],
        ),
        (
            "no_settings",
            |a| std::fs::remove_file(a.join("settings.json")),
            &["settings.json"],
        ),
        (
            "symlink",
            |a| std::os::unix::fs::symlink("/dev/null", a.join("models-store.json")),
            &["models-store.json"],
        ),
        (
            "group_writable",
            |a| {
                std::fs::set_permissions(
                    a.join("settings.json"),
                    std::fs::Permissions::from_mode(0o620),
                )
            },
            &["settings.json"],
        ),
        (
            "auth_group_bits",
            |a| {
                std::fs::write(a.join("auth.json"), "value-not-for-message")?;
                std::fs::set_permissions(
                    a.join("auth.json"),
                    std::fs::Permissions::from_mode(0o640),
                )
            },
            &["auth.json"],
        ),
        (
            "oversize",
            |a| {
                settings(
                    a,
                    &json!({"cacheWarming": "off", "defaultModel": "x".repeat(64 * 1024)}),
                )
            },
            &["settings.json"],
        ),
        // 65 entries checked: `settings.json` and 64 managed binaries.
        (
            "entries_65",
            |a| {
                std::fs::create_dir(a.join("bin"))?;
                for n in 0..64 {
                    std::fs::write(a.join(format!("bin/tool-{n}")), "x")?;
                }
                Ok(())
            },
            &["64"],
        ),
        (
            "bin_symlink",
            |a| {
                std::fs::create_dir(a.join("bin"))?;
                std::os::unix::fs::symlink("/bin/sh", a.join("bin/sh"))
            },
            &["bin/sh"],
        ),
        // Picrit #1: the managed directories down to the agent directory
        // are 0700; one that is not is refused, never chmod-ed.
        (
            "agent_dir_0755",
            |a| std::fs::set_permissions(a, std::fs::Permissions::from_mode(0o755)),
            &["vendor/pi/agent has mode 0755"],
        ),
        (
            "pi_dir_0755",
            |a| std::fs::set_permissions(pi_of(a), std::fs::Permissions::from_mode(0o755)),
            &["vendor/pi has mode 0755"],
        ),
        (
            "vendor_dir_0755",
            |a| {
                let vendor = pi_of(a).parent().unwrap_or(a);
                std::fs::set_permissions(vendor, std::fs::Permissions::from_mode(0o755))
            },
            &["vendor has mode 0755"],
        ),
    ];
    for (label, harm, names) in hostile {
        let name = format!("pi_profile_policy_{label}");
        let replay = single(
            "synthetic (via-jt8.3.1): turn 1 refused before launch; turn 2 on the fixed profile",
            argv(Argv::default()),
            completed_steps(&State::default(), "Say READY again.", "READY"),
        );
        let mut refused = unaccepted(None, Some("handshake_refused"), None);
        refused["group_absent"] = json!(false);
        let expect = case(
            &name,
            1,
            vec![
                turn("Say READY.", refused),
                turn("Say READY again.", completed(1, "READY")),
            ],
        );
        let knobs = Knobs {
            change: Some((Some(1), fixed_profile)),
            ..Knobs::default()
        };
        let outcome = drive_built(
            &name,
            &replay,
            &expect,
            knobs,
            Box::new(move |pure: &Pure| {
                harm(&agent_dir(pure)).map_err(|e| format!("{label}: {e}"))
            }),
            Box::new(|_| Ok(())),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        conformance_expect::check(&expect, &outcome).unwrap_or_else(|e| panic!("{name}:\n{e}"));
        let message = outcome.turns[0].message.clone().unwrap_or_default();
        for word in names {
            assert!(
                message.contains(word),
                "{name}: {message:?} does not name {word}"
            );
        }
        assert!(
            !message.contains("value-not-for-message"),
            "{name}: {message:?}"
        );
    }
}

/// `pi_profile_policy`, record half (review r1 minor): the profile
/// changes while the turn executes (Pi's own first-run files appear and a
/// setting is added) and `pi-profile.json` still records the check the
/// launch passed, not a second check after the turn.
#[test]
fn pi_profile_record_is_pre_launch() {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let gate = steps.len();
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.2): the profile changes while the turn executes",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = turn("Say READY.", completed(1, "READY"));
    wanted["gates"] = json!([{"step": gate, "expect": {"accepted": true, "terminal": null}}]);
    let expect = case("pi_profile_record_is_pre_launch", 1, vec![wanted]);
    let knobs = Knobs {
        change: Some((None, |state: &Path| {
            let agent = state.join("vendor").join("pi").join("agent");
            conformance_drive::write_private(&agent.join("models-store.json"), b"{}")
                .map_err(std::io::Error::other)?;
            settings(
                &agent,
                &json!({"cacheWarming": "off", "lastChangelogVersion": "1.0.2"}),
            )
        })),
        ..Knobs::default()
    };
    let record = std::cell::RefCell::new(String::new());
    let outcome = drive_built(
        "pi_profile_record_is_pre_launch",
        &replay,
        &expect,
        knobs,
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            let changed = std::fs::read_to_string(agent_dir(pure).join("settings.json"))
                .map_err(|e| format!("settings.json: {e}"))?;
            if !changed.contains("lastChangelogVersion") {
                return Err("the gate's change did not run".to_owned());
            }
            *record.borrow_mut() =
                std::fs::read_to_string(evidence(pure, 1).join("pi-profile.json"))
                    .map_err(|e| format!("pi-profile.json: {e}"))?;
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let record = record.into_inner();
    assert!(record.contains("settings.json"), "{record}");
    for later in ["models-store.json", "lastChangelogVersion"] {
        assert!(
            !record.contains(later),
            "pi-profile.json names {later}: {record}"
        );
    }
}

/// Packet §2.1 step 1 (review r2 Important): a staging task that
/// outlives its turn never breaks the next one. Turn A's instructions
/// write pauses before its sync (failpoint
/// `adapter.pi.instructions.written`, occurrence 1) and A ends at its
/// wall while the task stays paused; turn B then stages. Unserialized, B
/// replaced A's partial file and paused at the same point (occurrence 2),
/// A resumed and published B's partial, and B's rename failed: `store`.
/// Serialized, B's staging waits for A's task, so the point's second
/// occurrence comes only once A's task finished, and B runs.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_stage_outlived_by_its_task() {
    use std::os::unix::fs::DirBuilderExt;
    use std::time::{Duration, Instant};
    const POINT: &str = "adapter.pi.instructions.written";
    const TOKEN: &str = "pi-stage-outlived-token";
    own_process("pi_stage_outlived_by_its_task");
    let points = tempfile::tempdir().unwrap();
    let dir = points.path().join("points");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let arm = |dir: &Path, occurrence: u64| {
        std::fs::write(
            dir.join(format!("{POINT}.json")),
            json!({"token": TOKEN, "occurrence": occurrence, "action": "pause"}).to_string(),
        )
        .unwrap();
    };
    arm(&dir, 1);
    via_store::failpoint::activate(&dir, TOKEN).unwrap();
    let control = std::thread::spawn({
        let dir = dir.clone();
        move || {
            let marker =
                |occurrence: u64, kind: &str| dir.join(format!("{POINT}.{occurrence}.{kind}"));
            let within = |path: &Path, wait: Duration| {
                let until = Instant::now() + wait;
                while !path.exists() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(5));
                }
                path.exists()
            };
            assert!(
                within(&marker(1, "ack"), Duration::from_secs(10)),
                "turn A's staging never reached the point"
            );
            // B's staging pauses there too, if it gets there while A's
            // task is still paused.
            arm(&dir, 2);
            let raced = within(&marker(2, "ack"), Duration::from_secs(2));
            std::fs::write(marker(1, "release"), b"").unwrap();
            assert!(
                within(&marker(2, "ack"), Duration::from_secs(10)),
                "turn B's staging never reached the point"
            );
            // A's task finishes (publishing B's partial, if raced).
            std::thread::sleep(Duration::from_millis(300));
            std::fs::write(marker(2, "release"), b"").unwrap();
            raced
        }
    });
    let mut first = turn("Turn A.", unaccepted(None, Some("deadline"), None));
    first["deadlines"] = json!({"wall_ms": 300, "idle_ms": 20_000});
    let second = turn("Say READY.", completed(1, "READY"));
    let mut expect = case("pi_stage_outlived_by_its_task", 1, vec![first, second]);
    expect["sessions"]["main"]["instructions"] = json!("Always answer carefully.");
    let replay = single(
        "synthetic (via-jt8.3.2): turn A's staging outlives A; turn B launches",
        argv(Argv {
            instructions: true,
            ..Argv::default()
        }),
        completed_steps(&State::default(), "Say READY.", "READY"),
    );
    let outcome = drive_built(
        "pi_stage_outlived_by_its_task",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|_| Ok(())),
    );
    let raced = control.join().unwrap();
    let outcome = outcome.unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    assert!(!raced, "turn B staged while turn A's task was still paused");
}

/// Packet §7.4 (picrit #2): R1's check never holds the turn's controls.
/// Its Store read is held (failpoint `store.read.corrupt.session_anchors`
/// paused) past the turn's 4 s wall; a cancel, else the daemon force, 1 s
/// in ends the turn unlaunched at once. Before the fix the check ignored
/// them and the read outliving the wall was `store`. The read is released
/// at 6 s, so the Store serves the case's close.
#[cfg(feature = "test-failpoints")]
fn predecessor_check_controlled(
    name: &str,
    knobs: Knobs,
    error: Option<&str>,
) -> Result<(), String> {
    use std::os::unix::fs::DirBuilderExt;
    use std::time::{Duration, Instant};
    const POINT: &str = "store.read.corrupt.session_anchors";
    own_process(name);
    let points = tempfile::tempdir().map_err(|e| e.to_string())?;
    let dir = points.path().join("points");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|e| e.to_string())?;
    let token = format!("{name}-token");
    std::fs::write(
        dir.join(format!("{POINT}.json")),
        json!({"token": token, "occurrence": 1, "action": "pause"}).to_string(),
    )
    .map_err(|e| e.to_string())?;
    via_store::failpoint::activate(&dir, &token)?;
    let control = std::thread::spawn({
        let dir = dir.clone();
        move || {
            let ack = dir.join(format!("{POINT}.1.ack"));
            let until = Instant::now() + Duration::from_secs(10);
            while !ack.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let held = ack.exists();
            std::thread::sleep(Duration::from_secs(6));
            std::fs::write(dir.join(format!("{POINT}.1.release")), b"").is_ok() && held
        }
    });
    let mut first = turn("Say READY.", unaccepted(None, error, None));
    first["deadlines"] = json!({"wall_ms": 4000, "idle_ms": 20_000});
    let expect = case(name, 0, vec![first]);
    let replay = single(
        "synthetic (picrit #2): R1's read held; the turn's control ends it unlaunched",
        argv(Argv::default()),
        completed_steps(&State::default(), "Say READY.", "READY"),
    );
    let outcome = drive_built(
        name,
        &replay,
        &expect,
        knobs,
        Box::new(|_| Ok(())),
        Box::new(|_| Ok(())),
    );
    if !control.join().map_err(|_| "the control thread panicked")? {
        return Err("R1's read never reached the point, or was not released".to_owned());
    }
    conformance_expect::check(&expect, &outcome?)
}

/// [`predecessor_check_controlled`] by a cancel: no failure.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_predecessor_check_stopped() {
    let knobs = Knobs {
        stop_after: Some(std::time::Duration::from_secs(1)),
        ..Knobs::default()
    };
    predecessor_check_controlled("pi_predecessor_check_stopped", knobs, None).unwrap();
}

/// [`predecessor_check_controlled`] by the daemon force: `force_stop`.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_predecessor_check_forced() {
    let knobs = Knobs {
        stop_after: Some(std::time::Duration::from_secs(1)),
        force_not_stop: true,
        ..Knobs::default()
    };
    predecessor_check_controlled("pi_predecessor_check_forced", knobs, Some("force_stop")).unwrap();
}

/// Packet §4.3 (picrit #5): a blocked evidence write never extends the
/// turn's one cutoff. The run streams past the session channel and hangs;
/// Core takes nothing for 4 s, so after the 1.5 s wall the delivery of
/// what Route handed over uses most of the 3 s allowance, and the
/// records' write is held (`adapter.pi.records.write` paused). The turn
/// returns by the wall plus the allowance, not 3 s after the delivery;
/// once released, the task skips `pi-profile.json` and names it in
/// `pi-records-skipped.json`. Before the fix the wait was a fresh 3 s
/// (about the wall plus 5.5 s) and the late record was written.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_records_blocked() {
    use std::os::unix::fs::DirBuilderExt;
    use std::time::{Duration, Instant};
    const POINT: &str = "adapter.pi.records.write";
    const TOKEN: &str = "pi-records-blocked-token";
    own_process("pi_records_blocked");
    let points = tempfile::tempdir().unwrap();
    let dir = points.path().join("points");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{POINT}.json")),
        json!({"token": TOKEN, "occurrence": 1, "action": "pause"}).to_string(),
    )
    .unwrap();
    via_store::failpoint::activate(&dir, TOKEN).unwrap();
    let control = std::thread::spawn({
        let dir = dir.clone();
        move || {
            let ack = dir.join(format!("{POINT}.1.ack"));
            let until = Instant::now() + Duration::from_secs(15);
            while !ack.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let held = ack.exists();
            // Past the turn's cutoff: the task resumes late.
            std::thread::sleep(Duration::from_secs(6));
            std::fs::write(dir.join(format!("{POINT}.1.release")), b"").is_ok() && held
        }
    });
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Count slowly."));
    steps.extend(echo("Count slowly."));
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    for _ in 0..SATURATING {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
        ));
    }
    steps.extend(terminated());
    let replay = single(
        "synthetic (picrit #5): a run past its wall; its records' write held",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = interrupted(false, "aborted");
    wanted["terminal"] = Value::Null;
    wanted["error"] = json!("deadline");
    wanted["stop_facts"] = Value::Null;
    wanted["exit"] = json!({"code": 143, "signal": null});
    let mut turn = turn("Count slowly.", wanted);
    turn["deadlines"] = json!({"wall_ms": 1_500, "idle_ms": 60_000});
    let expect = case("pi_records_blocked", 1, vec![turn]);
    let knobs = Knobs {
        hold_for: Some(Duration::from_secs(4)),
        ..Knobs::default()
    };
    let records = std::cell::RefCell::new((false, String::new()));
    let outcome = drive_built(
        "pi_records_blocked",
        &replay,
        &expect,
        knobs,
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            let folder = evidence(pure, 1);
            let note = folder.join("pi-records-skipped.json");
            let until = Instant::now() + Duration::from_secs(20);
            while !note.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            *records.borrow_mut() = (
                folder.join("pi-profile.json").exists(),
                std::fs::read_to_string(&note).unwrap_or_default(),
            );
            Ok(())
        }),
    );
    assert!(
        control.join().unwrap(),
        "the records' write never reached the point"
    );
    let outcome = outcome.unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let returned = outcome.turns[0].returned.unwrap();
    assert!(
        returned <= Duration::from_millis(1_500 + 3_000 + 400),
        "run_turn returned {returned:?} after its start"
    );
    let (profile, note) = records.into_inner();
    assert!(!profile, "pi-profile.json was written after the cutoff");
    assert!(note.contains("pi-profile.json"), "{note}");
}

/// Packet §4.3 (picrit round 2, D): the turn stays active while its
/// records are written, so a direct session close in that wait publishes
/// its deadline to it. The turn completes at once; the records' write is
/// held; a graceful close at 1.5 s with a 500 ms deadline ends the wait by
/// about 2 s, not at the 3 s allowance, and the held record is skipped.
/// Before the fix the turn was no longer active, so the close published
/// nothing and the wait ran to the allowance.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_records_close() {
    use std::os::unix::fs::DirBuilderExt;
    use std::time::{Duration, Instant};
    const POINT: &str = "adapter.pi.records.write";
    const TOKEN: &str = "pi-records-close-token";
    own_process("pi_records_close");
    let points = tempfile::tempdir().unwrap();
    let dir = points.path().join("points");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    std::fs::write(
        dir.join(format!("{POINT}.json")),
        json!({"token": TOKEN, "occurrence": 1, "action": "pause"}).to_string(),
    )
    .unwrap();
    via_store::failpoint::activate(&dir, TOKEN).unwrap();
    let control = std::thread::spawn({
        let dir = dir.clone();
        move || {
            let ack = dir.join(format!("{POINT}.1.ack"));
            let until = Instant::now() + Duration::from_secs(15);
            while !ack.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            let held = ack.exists();
            // Past the close's deadline: the task resumes late.
            std::thread::sleep(Duration::from_secs(4));
            std::fs::write(dir.join(format!("{POINT}.1.release")), b"").is_ok() && held
        }
    });
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (picrit round 2): a close while the records' write is held",
        argv(Argv::default()),
        steps,
    );
    let mut turn = turn("Say READY.", completed(1, "READY"));
    turn["stop"] = json!({"kind": "close", "at_ms": 1_500, "deadline_ms": 500});
    let expect = case("pi_records_close", 1, vec![turn]);
    let records = std::cell::RefCell::new((false, String::new()));
    let outcome = drive_built(
        "pi_records_close",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            let folder = evidence(pure, 1);
            let note = folder.join("pi-records-skipped.json");
            let until = Instant::now() + Duration::from_secs(20);
            while !note.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(20));
            }
            *records.borrow_mut() = (
                folder.join("pi-profile.json").exists(),
                std::fs::read_to_string(&note).unwrap_or_default(),
            );
            Ok(())
        }),
    );
    assert!(
        control.join().unwrap(),
        "the records' write never reached the point"
    );
    let outcome = outcome.unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let returned = outcome.turns[0].returned.unwrap();
    assert!(
        returned <= Duration::from_millis(2_600),
        "run_turn returned {returned:?} after its start"
    );
    let (profile, note) = records.into_inner();
    assert!(
        !profile,
        "pi-profile.json was written after the close's deadline"
    );
    assert!(note.contains("pi-profile.json"), "{note}");
}

/// Packet §3 (review r2 minor): the version read before VIA's launch
/// state failed is still this turn's `InstanceReport`: a write that fails
/// (a folder where the instructions' partial goes) is `store`; a session
/// directory that is not one (picrit #1, §4.4) is `handshake_refused`.
#[test]
fn pi_version_survives_a_state_failure() {
    type Block = fn(&Path) -> std::io::Result<()>;
    let variants: [(&str, &str, Block); 2] = [
        ("store", "the instructions' partial is a folder", |pi| {
            private_dirs(&pi.join("instructions").join(".s_000000000001.partial"))
        }),
        (
            "handshake_refused",
            "a file where the session's directory goes",
            |pi| {
                private_dirs(&pi.join("sessions"))?;
                std::fs::write(pi.join("sessions").join("s_000000000001"), b"blocked")
            },
        ),
    ];
    for (error, label, block) in variants {
        let name = format!("pi_version_survives_a_state_failure_{error}");
        let replay = single(
            &format!("synthetic (via-jt8.3.2): {label}; nothing launches"),
            argv(Argv {
                instructions: true,
                ..Argv::default()
            }),
            completed_steps(&State::default(), "Say READY.", "READY"),
        );
        let mut wanted = unaccepted(None, Some(error), None);
        wanted["instance"] = json!({"vendor_version": "1.0.2", "version_status": "tested"});
        let mut expect = case(&name, 0, vec![turn("Say READY.", wanted)]);
        expect["sessions"]["main"]["instructions"] = json!("Always answer carefully.");
        let outcome = drive_built(
            &name,
            &replay,
            &expect,
            Knobs::default(),
            Box::new(move |pure: &Pure| {
                let package = pure.case_dir.path().join("package");
                std::fs::create_dir(&package).map_err(|e| e.to_string())?;
                std::fs::write(package.join("package.json"), br#"{"version":"1.0.2"}"#)
                    .map_err(|e| e.to_string())?;
                let link = pure.fake_link();
                let target = std::fs::read_link(&link).map_err(|e| e.to_string())?;
                let entry = package.join("cli.js");
                std::fs::copy(target, &entry).map_err(|e| e.to_string())?;
                std::fs::remove_file(&link).map_err(|e| e.to_string())?;
                std::os::unix::fs::symlink(&entry, &link).map_err(|e| e.to_string())?;
                let pi = pure.state.path().join("vendor").join("pi");
                block(&pi).map_err(|e| format!("{label}: {e}"))
            }),
            Box::new(|_| Ok(())),
        )
        .unwrap_or_else(|e| panic!("{name}: {e}"));
        conformance_expect::check(&expect, &outcome).unwrap_or_else(|e| panic!("{name}:\n{e}"));
    }
}

/// `path` and its missing parents, 0700, as VIA makes its managed ones.
fn private_dirs(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// The `pi/` directory holding the agent directory `agent`.
fn pi_of(agent: &Path) -> &Path {
    agent.parent().unwrap_or(agent)
}

/// The owner's fix of a hostile profile: the agent directory as it was
/// prepared, the one required setting and nothing else.
fn fixed_profile(state: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let agent = state.join("vendor").join("pi").join("agent");
    for managed in [state.join("vendor"), state.join("vendor").join("pi")] {
        std::fs::set_permissions(managed, std::fs::Permissions::from_mode(0o700))?;
    }
    std::fs::remove_dir_all(&agent)?;
    std::fs::DirBuilder::new().mode(0o700).create(&agent)?;
    std::fs::write(agent.join("settings.json"), r#"{"cacheWarming":"off"}"#)?;
    std::fs::set_permissions(
        agent.join("settings.json"),
        std::fs::Permissions::from_mode(0o600),
    )
}

/// The failpoint controller is the process's: it keeps its first
/// activation, and every anchor the process starts inherits it, so a case
/// that arms a point needs a process of its own (nextest's
/// process-per-test mode, the repository's runner). Run in one process
/// beside other cases, it would pause their anchors too.
#[cfg(feature = "test-failpoints")]
fn own_process(test: &str) {
    assert_eq!(
        std::env::var("NEXTEST_EXECUTION_MODE").as_deref(),
        Ok("process-per-test"),
        "{test} arms a process-global failpoint: run it under cargo nextest"
    );
}

/// `pi_uncertain_predecessor` (packet §7.4, R1): turn A leaves its group
/// unproven (its anchor paused at Host's `Stop`, so the group is still
/// present when A's close gives up; the anchor is the workspace `via`
/// binary, built with the failpoints by the workspace's
/// `--features via-cli/test-failpoints` run); B is refused `uncertain_predecessor`
/// without launching, and so is C, because the predicate is A's group,
/// not B's clean outcome. Once A's anchor finishes and Host proves the
/// group absent, D launches. Nothing is resent: the fake's two lifetimes
/// are A's and D's, each with its own prompt.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_uncertain_predecessor() {
    use std::os::unix::fs::DirBuilderExt;
    own_process("pi_uncertain_predecessor");
    let points = tempfile::tempdir().unwrap();
    let dir = points.path().join("points");
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let token = "pi-r1-predecessor-token";
    std::fs::write(
        dir.join("host.anchor.stop_received.json"),
        json!({"token": token, "occurrence": 1, "action": "pause"}).to_string(),
    )
    .unwrap();
    via_store::failpoint::activate(&dir, token).unwrap();
    let replay = lifetimes(
        "synthetic (via-jt8.3.1): A completes; B and C never launch; D continues A's session",
        vec![
            lifetime(
                argv(Argv::default()),
                completed_steps(&State::default(), "Turn A.", "A"),
            ),
            lifetime(
                argv(Argv {
                    resume: true,
                    ..Argv::default()
                }),
                completed_steps(&State::default(), "Turn D.", "D"),
            ),
        ],
    );
    let mut a = completed(1, "A");
    a["cleanup"] = json!("uncertain");
    a["group_absent"] = json!(false);
    // The exit is the vendor's, reported or not when the close gives up.
    unset(&mut a, "exit");
    let refused = || {
        let mut refused = unaccepted(Some("uncertain_predecessor"), None, None);
        refused["group_absent"] = json!(false);
        refused
    };
    let d = completed(2, "D");
    let expect = case(
        "pi_uncertain_predecessor",
        2,
        vec![
            turn("Turn A.", a),
            turn("Turn B.", refused()),
            turn("Turn C.", refused()),
            turn("Turn D.", d),
        ],
    );
    let knobs = Knobs {
        release_before: Some((3, "host.anchor.stop_received")),
        ..Knobs::default()
    };
    check_built("pi_uncertain_predecessor", &replay, &expect, knobs).unwrap();
    assert!(
        dir.join("host.anchor.stop_received.1.ack").exists(),
        "A's anchor never paused"
    );
}

/// `pi_identity_continuation` (packet §2.2): `--session-id` with the
/// derived ID until identity is confirmed, which happens only with the
/// `started` reply (not at the handshake); a rejected turn 1 (no session
/// file) leaves turn 2 creating; once confirmed, `--session`; a missing
/// file then exits before RPC: `Rejected{Protocol}`, and the next turn
/// still continues with `--session`, never a fresh session. A lost
/// `started` reply keeps `--session-id`; a restart with the confirmed ID
/// continues it.
#[test]
fn pi_identity_continuation() {
    let outcome = check_fixture("pi_identity_continuation").unwrap();
    assert_eq!(outcome.launches, 5);
    // A lost `started` reply: Pi exits after the prompt; the next turn
    // still creates (`--session-id`).
    let mut lost = handshake(&State::default());
    lost.push(expect_prompt("Lost."));
    lost.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let replay = lifetimes(
        "synthetic (via-jt8.3.1): turn 1's started reply is lost",
        vec![
            lifetime(argv(Argv::default()), lost),
            lifetime(
                argv(Argv::default()),
                completed_steps(&State::default(), "Again.", "READY"),
            ),
        ],
    );
    let expect = case(
        "pi_identity_continuation_lost",
        2,
        vec![
            turn("Lost.", unaccepted(None, Some("process_exit"), Some(0))),
            turn("Again.", completed(1, "READY")),
        ],
    );
    check_built(
        "pi_identity_continuation_lost",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
    // A restart: the session's confirmed ID is continued at once.
    let replay = single(
        "synthetic (via-jt8.3.1): a restarted daemon continues the confirmed ID",
        argv(Argv {
            resume: true,
            ..Argv::default()
        }),
        completed_steps(&State::default(), "After restart.", "READY"),
    );
    let mut expect = case(
        "pi_identity_continuation_restart",
        1,
        vec![turn("After restart.", completed(1, "READY"))],
    );
    expect["sessions"]["main"]["resume"] = json!(SID);
    check_built(
        "pi_identity_continuation_restart",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_handshake_checks` (packet §2.1 step 3, §3): every check precedes
/// the prompt, so no prompt line is written (the replay fails any line
/// before its `await_eof`). Another `sessionId` is `resume_mismatch`; a
/// model `get_state` does not name exactly, or that the catalog does not
/// list, is `invalid_param:model`; a clamped requested effort is
/// `invalid_param:effort`, and an omitted effort is not checked; a command
/// other than `skill:*` is a refusal (`handshake_refused`), cached, so the
/// next turn is refused at planning; an exit before every reply is
/// `Rejected{Protocol}` with stderr unread.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 test: its variants side by side"
)]
fn pi_handshake_checks() {
    let refused_turn = |state: State, effort: Option<&'static str>| {
        let mut steps = handshake(&state);
        steps.extend(terminated());
        single(
            "synthetic (via-jt8.3.1): a handshake check fails; no prompt",
            argv(Argv {
                thinking: effort,
                ..Argv::default()
            }),
            steps,
        )
    };
    let with_effort = |mut expect: Value, effort: &str| {
        expect["turns"][0]["params"]["effort"] = json!(effort);
        expect
    };
    // Another session.
    let replay = refused_turn(
        State {
            session_id: OTHER_SID,
            ..State::default()
        },
        None,
    );
    let mut wanted = unaccepted(None, Some("resume_mismatch"), Some(143));
    wanted["observations_include"] = json!([
        {"kind": "resume.mismatch", "requested": SID, "returned": OTHER_SID}
    ]);
    let mut expect = case("pi_handshake_session", 1, vec![turn("Say READY.", wanted)]);
    expect["sessions"]["main"]["health"] =
        json!({"state": "failed", "first_cause": "resume_mismatch"});
    check_built("pi_handshake_session", &replay, &expect, Knobs::default()).unwrap();
    // A model the reply does not name exactly (Pi fuzzy-matches, E30).
    let fuzzy = State {
        model: "gpt-6-luna-mini",
        ..State::default()
    };
    // A model the catalog does not list.
    let unlisted = State {
        models: json!([{"provider": "openai", "id": "gpt-6-sol"}]),
        ..State::default()
    };
    for (name, state) in [
        ("pi_handshake_model_fuzzy", fuzzy),
        ("pi_handshake_model_unlisted", unlisted),
    ] {
        let replay = refused_turn(state, None);
        let expect = case(
            name,
            1,
            vec![turn(
                "Say READY.",
                unaccepted(Some("invalid_param:model"), None, Some(143)),
            )],
        );
        check_built(name, &replay, &expect, Knobs::default()).unwrap();
    }
    // A clamped effort: `xhigh` requested, `high` applied (E41).
    let replay = refused_turn(
        State {
            thinking: "high",
            ..State::default()
        },
        Some("xhigh"),
    );
    let expect = with_effort(
        case(
            "pi_handshake_effort",
            1,
            vec![turn(
                "Say READY.",
                unaccepted(Some("invalid_param:effort"), None, Some(143)),
            )],
        ),
        "xhigh",
    );
    // The clamp is cached for planning (packet §4.5, review r1 minor):
    // the same model and effort are refused before any receipt.
    let refusals = std::cell::RefCell::new(Value::Null);
    let outcome = drive_built(
        "pi_handshake_effort",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            let plan = pure
                .set
                .plan(&via_adapters::DescribeRequest {
                    harness: Some("pi".to_owned()),
                    model: Some(MODEL.to_owned()),
                    effort: Some("xhigh".to_owned()),
                    ..via_adapters::DescribeRequest::default()
                })
                .map_err(|refusal| format!("{refusal:?}"))?;
            *refusals.borrow_mut() =
                serde_json::to_value(&plan).map_err(|e| e.to_string())?["refusals"].clone();
            let session = via_adapters::SessionRef {
                harness: "pi".to_owned(),
                route: plan.route.to_owned(),
                adapter_version: plan.adapter_version.clone(),
            };
            let turn = via_adapters::TurnParams {
                model: Some(MODEL.to_owned()),
                effort: Some("xhigh".to_owned()),
                ..via_adapters::TurnParams::default()
            };
            match pure.set.check_turn(&session, &turn) {
                Err(refusal)
                    if refusal.kind
                        == (via_adapters::RefusalKind::InvalidParam { field: "effort" }) =>
                {
                    Ok(())
                }
                other => Err(format!("check_turn did not refuse the clamp: {other:?}")),
            }
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let refusals = refusals.into_inner();
    assert!(
        refusals
            .as_array()
            .is_some_and(|all| all.iter().any(|r| r.to_string().contains("effort"))),
        "the clamp was not cached: {refusals}"
    );
    // The requested effort applied: the turn runs.
    let replay = single(
        "synthetic (via-jt8.3.1): effort low, applied",
        argv(Argv {
            thinking: Some("low"),
            ..Argv::default()
        }),
        completed_steps(
            &State {
                thinking: "low",
                ..State::default()
            },
            "Say READY.",
            "READY",
        ),
    );
    let expect = with_effort(
        case(
            "pi_handshake_effort_applied",
            1,
            vec![turn("Say READY.", completed(1, "READY"))],
        ),
        "low",
    );
    check_built(
        "pi_handshake_effort_applied",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
    // A non-skill command: `-ne`/`-np` did not hold. Refused and cached:
    // the session's next turn is refused at planning, nothing launched.
    let replay = refused_turn(
        State {
            commands: json!([
                {"name": "skill:review", "source": "skill"},
                {"name": "mcp", "source": "extension"},
            ]),
            ..State::default()
        },
        None,
    );
    let first = unaccepted(None, Some("handshake_refused"), Some(143));
    let expect = case("pi_handshake_command", 1, vec![turn("Say READY.", first)]);
    let status = std::cell::RefCell::new(Value::Null);
    let outcome = drive_built(
        "pi_handshake_command",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            let plan = pure
                .set
                .plan(&via_adapters::DescribeRequest {
                    harness: Some("pi".to_owned()),
                    model: Some(MODEL.to_owned()),
                    ..via_adapters::DescribeRequest::default()
                })
                .map_err(|refusal| format!("{refusal:?}"))?;
            *status.borrow_mut() =
                serde_json::to_value(&plan).map_err(|e| e.to_string())?["version_status"].clone();
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    assert_eq!(status.into_inner(), "refused", "the refusal was not cached");
    // An exit before every reply: protocol, the vendor's words unread.
    let replay = single(
        "synthetic (via-jt8.3.1): Pi exits with one reply written (E12, E30)",
        argv(Argv::default()),
        vec![
            expect_id(json!({"type": "get_state"}), "gs"),
            expect_line(json!({"type": "get_available_models"})),
            expect_line(json!({"type": "get_commands"})),
            emit_line(&reply(
                "gs",
                "get_state",
                true,
                &json!({"model": {"provider": "openai", "id": "gpt-6-luna"},
                    "thinkingLevel": "off", "sessionFile": session_file(SID), "sessionId": SID}),
            )),
            json!({"exit": {"code": 1, "stderr": "Error: stderr-words-not-for-message\n"}}),
        ],
    );
    let expect = case(
        "pi_handshake_exit",
        1,
        vec![turn(
            "Say READY.",
            unaccepted(Some("protocol"), None, Some(1)),
        )],
    );
    let outcome = check_built("pi_handshake_exit", &replay, &expect, Knobs::default()).unwrap();
    let message = outcome.turns[0].message.clone().unwrap_or_default();
    assert!(
        message.contains("pi exited before its handshake replies"),
        "{message:?}"
    );
    assert!(
        !message.contains("stderr-words-not-for-message"),
        "{message:?}"
    );
}

/// A launch whose run, after the handshake and the prompt line, is
/// `run`; `accepted` when `run` holds the `started` reply.
fn protocol_case(name: &str, run: Vec<Value>, accepted: bool) -> (Value, Value) {
    let mut steps = handshake(&State::default());
    steps.extend(run);
    let replay = single(
        "synthetic (via-jt8.3.1): a malformed or out-of-phase record",
        argv(Argv::default()),
        steps,
    );
    let wanted = if accepted {
        json!({
            "plan_refusal": null, "rejected": null, "accepted": true,
            "terminal": null, "error": "protocol", "cleanup": "quiescent",
            "observation_counts": {"turn.accepted": 1},
            "observations_order": ["session.vendor_identity_confirmed", "turn.accepted"],
        })
    } else {
        let mut wanted = unaccepted(None, Some("protocol"), None);
        unset(&mut wanted, "exit");
        wanted["group_absent"] = json!(true);
        wanted
    };
    (replay, case(name, 1, vec![turn("Say READY.", wanted)]))
}

/// The group stop a failure ends a still-running fake with: it takes
/// Host's `SIGTERM` and exits 143 on its own.
fn terminated() -> Vec<Value> {
    vec![
        json!({"await_signal": {"signal": "SIGTERM"}}),
        json!({"exit": {"code": 143, "stderr": ""}}),
    ]
}

/// `pi_protocol_typed` (packet §5.1): a reply with another `command` for a
/// known `id`, a duplicate reply, a reply missing required fields (a
/// `get_state` without `sessionFile` among them), a `parse` reply, `handled`/`queued` dispositions, a lifecycle or message
/// record before `started`, more than 64 compactions before `started`, an
/// assistant `message_end` without `content`
/// or `usage` or with a non-numeric usage member, `agent_settled` with no
/// assistant terminal and a second `agent_settled`: every one is
/// `protocol`, and nothing is accepted or resent before `started`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 test: its variants side by side"
)]
fn pi_protocol_typed() {
    let state_reply = |command: &str, data: &Value| reply("gs", command, true, data);
    let good_state = json!({"model": {"provider": "openai", "id": "gpt-6-luna"},
        "thinkingLevel": "off", "sessionFile": session_file(SID), "sessionId": SID});
    // Handshake-phase variants replace the canonical handshake.
    let pre = |name: &str, replies: Vec<Value>| {
        let mut steps = vec![
            expect_id(json!({"type": "get_state"}), "gs"),
            expect_id(json!({"type": "get_available_models"}), "gm"),
            expect_id(json!({"type": "get_commands"}), "gc"),
        ];
        steps.extend(replies);
        steps.extend(terminated());
        let replay = single(
            "synthetic (via-jt8.3.1): a malformed handshake reply",
            argv(Argv::default()),
            steps,
        );
        let mut wanted = unaccepted(None, Some("protocol"), Some(143));
        wanted["group_absent"] = json!(true);
        let expect = case(name, 1, vec![turn("Say READY.", wanted)]);
        check_built(name, &replay, &expect, Knobs::default()).unwrap();
    };
    pre(
        "pi_protocol_wrong_command",
        vec![emit_line(&state_reply("get_commands", &good_state))],
    );
    pre(
        "pi_protocol_duplicate_reply",
        vec![
            emit_line(&state_reply("get_state", &good_state)),
            emit_line(&state_reply("get_state", &good_state)),
        ],
    );
    pre(
        "pi_protocol_missing_field",
        vec![emit_line(&state_reply(
            "get_state",
            &json!({"model": {"provider": "openai", "id": "gpt-6-luna"}, "thinkingLevel": "off"}),
        ))],
    );
    // §5.1: `sessionFile` is required (review r1 minor).
    let mut no_session_file = good_state.clone();
    no_session_file
        .as_object_mut()
        .unwrap()
        .remove("sessionFile");
    pre(
        "pi_protocol_missing_session_file",
        vec![emit_line(&state_reply("get_state", &no_session_file))],
    );
    pre(
        "pi_protocol_parse_reply",
        vec![emit(
            &json!({"type": "response", "command": "parse", "success": false,
            "error": "Failed to parse command"}),
        )],
    );
    pre(
        "pi_protocol_unknown_id",
        vec![emit(
            &json!({"id": "not-via", "type": "response", "command": "get_state",
            "success": true, "data": good_state}),
        )],
    );
    // Prompt-phase variants: after the canonical handshake.
    let mut cases: Vec<(&str, Vec<Value>, bool)> = Vec::new();
    for disposition in ["handled", "queued"] {
        cases.push((
            if disposition == "handled" {
                "pi_protocol_handled"
            } else {
                "pi_protocol_queued"
            },
            vec![
                expect_prompt("Say READY."),
                emit_line(&reply(
                    "p",
                    "prompt",
                    true,
                    &json!({"disposition": disposition}),
                )),
            ],
            false,
        ));
    }
    cases.push((
        "pi_protocol_lifecycle_before_started",
        vec![
            expect_prompt("Say READY."),
            emit(&json!({"type": "agent_start"})),
            started(),
        ],
        false,
    ));
    let mut no_content = assistant(json!([]), "stop", &canonical_usage(), None);
    unset(&mut no_content, "content");
    let mut no_usage = assistant(json!([]), "stop", &canonical_usage(), None);
    unset(&mut no_usage, "usage");
    let mut text_usage = assistant(json!([]), "stop", &canonical_usage(), None);
    text_usage["usage"]["output"] = json!("ten");
    for (name, message) in [
        ("pi_protocol_no_content", no_content),
        ("pi_protocol_no_usage", no_usage),
        ("pi_protocol_text_usage", text_usage),
    ] {
        let mut run = prompt("Say READY.");
        run.extend(echo("Say READY."));
        run.push(message_end(&message));
        cases.push((name, run, true));
    }
    // Picrit #8: samples held for acceptance are bounded; past 64
    // compactions before `started`, the turn fails protocol.
    let mut compactions = vec![expect_prompt("Say READY.")];
    for _ in 0..65 {
        compactions.push(emit(&json!({"type": "compaction_end", "aborted": false,
            "result": {"summary": "s", "usage": usage(40, 8, 0, 0, 0.25)}})));
    }
    compactions.push(started());
    cases.push(("pi_protocol_held_samples", compactions, false));
    let mut settled_alone = prompt("Say READY.");
    settled_alone.extend(echo("Say READY."));
    settled_alone.push(emit(&json!({"type": "agent_settled"})));
    cases.push(("pi_protocol_settled_without_terminal", settled_alone, true));
    for (name, mut run, accepted) in cases {
        run.extend(terminated());
        let (replay, mut expect) = protocol_case(name, run, accepted);
        expect["turns"][0]["expect"]["exit"] = json!({"code": 143, "signal": null});
        check_built(name, &replay, &expect, Knobs::default()).unwrap();
    }
    // A second `agent_settled`, after stdin EOF: the first terminal stays.
    let mut steps = completed_steps(&State::default(), "Say READY.", "READY");
    steps.push(emit(&json!({"type": "agent_settled"})));
    let replay = single(
        "synthetic (via-jt8.3.1): a second agent_settled after EOF",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["error"] = json!("protocol");
    let expect = case(
        "pi_protocol_second_settled",
        1,
        vec![turn("Say READY.", wanted)],
    );
    check_built(
        "pi_protocol_second_settled",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_acceptance` (packet §2.1 step 4, §5.5): only `started` accepts, and
/// identity is confirmed with it, carrying the session file as the
/// transcript hint; `success:false` is `Rejected{VendorError}` with
/// VIA-owned text and no code; a lost reply (Pi exits after the prompt)
/// is never accepted; a compaction sample decoded before `started` is
/// delivered after `turn.accepted`.
#[test]
fn pi_acceptance() {
    let outcome = check_fixture("pi_acceptance").unwrap();
    let identity = outcome.turns[0]
        .observations
        .iter()
        .find(|observation| observation["kind"] == "session.vendor_identity_confirmed")
        .unwrap();
    let transcript = identity["transcript"].as_str().unwrap_or_default();
    assert!(
        transcript.ends_with(&format!("_{SID}.jsonl")) && transcript.contains("s_000000000001"),
        "transcript hint {transcript:?}"
    );
    // Refused before a run (E29).
    let mut steps = handshake(&State::default());
    steps.push(expect_prompt("Say READY."));
    steps.push(emit_line(&reply("p", "prompt", false, &json!(NO_KEY))));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): the prompt refused before a run (E29)",
        argv(Argv::default()),
        steps,
    );
    let expect = case(
        "pi_acceptance_refused",
        1,
        vec![turn(
            "Say READY.",
            unaccepted(Some("vendor_error"), None, Some(0)),
        )],
    );
    let outcome = check_built("pi_acceptance_refused", &replay, &expect, Knobs::default()).unwrap();
    let message = outcome.turns[0].message.clone().unwrap_or_default();
    assert!(
        message.contains("pi refused the prompt before starting a run"),
        "{message:?}"
    );
    assert!(!message.contains("API key"), "{message:?}");
    // The reply lost: Pi exits after reading the prompt.
    let mut steps = handshake(&State::default());
    steps.push(expect_prompt("Say READY."));
    steps.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let replay = single(
        "synthetic (via-jt8.3.1): the started reply lost",
        argv(Argv::default()),
        steps,
    );
    let expect = case(
        "pi_acceptance_lost",
        1,
        vec![turn(
            "Say READY.",
            unaccepted(None, Some("process_exit"), Some(0)),
        )],
    );
    check_built("pi_acceptance_lost", &replay, &expect, Knobs::default()).unwrap();
    // Pre-prompt compaction (E63): its sample is held until acceptance.
    let compacted = usage(40, 8, 0, 0, 0.25);
    let mut steps = handshake(&State::default());
    steps.push(expect_prompt("Say READY."));
    steps.push(emit(
        &json!({"type": "compaction_start", "reason": "threshold"}),
    ));
    steps.push(emit(&json!({"type": "compaction_end", "aborted": false,
        "result": {"summary": "summary", "usage": compacted}})));
    steps.push(started());
    steps.extend(echo("Say READY."));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): pre-prompt compaction before started (E63)",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["usage"] = json!({"from": "samples", "input_tokens": 140, "cached_input_tokens": 20,
        "output_tokens": 18, "total_tokens": 158, "scope": "turn"});
    wanted["terminal"]["cost"] = estimated(0.75);
    wanted["observations_order"] = json!([
        "session.vendor_identity_confirmed",
        "turn.accepted",
        {"kind": "progress", "usage": {"input": 40, "output": 8, "total": 48}},
    ]);
    let expect = case(
        "pi_acceptance_compaction",
        1,
        vec![turn("Say READY.", wanted)],
    );
    check_built(
        "pi_acceptance_compaction",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_acceptance`, bound half (picrit #8): the last admitted compaction
/// before `started`, the 64th, still accepts, every held sample
/// delivered (`pi_protocol_typed` fails the 65th).
#[test]
fn pi_acceptance_held_bound() {
    let compacted = usage(40, 8, 0, 0, 0.25);
    let mut steps = handshake(&State::default());
    steps.push(expect_prompt("Say READY."));
    for _ in 0..64 {
        steps.push(emit(&json!({"type": "compaction_end", "aborted": false,
            "result": {"summary": "summary", "usage": compacted}})));
    }
    steps.push(started());
    steps.extend(echo("Say READY."));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.2): 64 compactions before started",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["usage"] = json!({"from": "samples", "input_tokens": 64 * 40 + 100,
        "cached_input_tokens": 20, "output_tokens": 64 * 8 + 10,
        "total_tokens": 64 * 48 + 110, "scope": "turn"});
    wanted["terminal"]["cost"] = estimated(64.0 * 0.25 + 0.5);
    let expect = case("pi_acceptance_held_64", 1, vec![turn("Say READY.", wanted)]);
    check_built("pi_acceptance_held_64", &replay, &expect, Knobs::default()).unwrap();
}

/// `pi_settled_not_agent_end` (E28): an auto-retried error gives
/// `agent_end` with `willRetry:true` and a second run; the one terminal is
/// the last assistant message at `agent_settled`, and stdin stays open
/// until then (the gate holds the fake after the first `agent_end`, where
/// no terminal exists, and the replay fails an early EOF).
#[test]
fn pi_settled_not_agent_end() {
    let error = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("429: {\"error\":\"rate\"}"),
    );
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.push(message_end(&error));
    steps.push(emit(
        &json!({"type": "turn_end", "message": error, "toolResults": []}),
    ));
    steps.push(emit(
        &json!({"type": "agent_end", "messages": [error], "willRetry": true}),
    ));
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    steps.push(emit(
        &json!({"type": "auto_retry_start", "attempt": 1, "maxAttempts": 3,
        "delayMs": 2000, "errorMessage": "429"}),
    ));
    steps.push(emit(&json!({"type": "agent_start"})));
    steps.push(emit(&json!({"type": "turn_start"})));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.push(emit(
        &json!({"type": "turn_end", "message": done, "toolResults": []}),
    ));
    steps.push(emit(
        &json!({"type": "agent_end", "messages": [done], "willRetry": false}),
    ));
    steps.push(emit(
        &json!({"type": "auto_retry_end", "success": true, "attempt": 1}),
    ));
    steps.push(emit(&json!({"type": "agent_settled"})));
    steps.push(eof());
    let gate = steps
        .iter()
        .position(|step| step.get("await_signal").is_some())
        .unwrap()
        + 1;
    let replay = single(
        "synthetic (via-jt8.3.1): auto-retry after a 429 (E28)",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    // The retried call reported zeros: unknown, never 0 (packet §5.5).
    wanted["usage"] = null_usage();
    wanted["terminal"]["cost"] = json!({"usd": null, "provenance": "unavailable"});
    let mut turn = turn("Say READY.", wanted);
    turn["gates"] = json!([{"step": gate, "expect": {"accepted": true, "terminal": null,
        "error": null, "cleanup": "pending", "final_text": null}}]);
    let expect = case("pi_settled_not_agent_end", 1, vec![turn]);
    check_built(
        "pi_settled_not_agent_end",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// One terminal-mapping row: the last assistant message and the terminal
/// it gives.
fn terminal_case(
    name: &str,
    last: &Value,
    terminal: Value,
    final_text: Value,
) -> Result<(), String> {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.push(message_end(last));
    steps.extend(settle(last));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): one packet §5.3 row",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = terminal;
    wanted["final_text"] = final_text;
    unset(&mut wanted, "usage");
    let expect = case(name, 1, vec![turn("Say READY.", wanted)]);
    check_built(name, &replay, &expect, Knobs::default()).map(|_| ())
}

/// `pi_terminal_mapping` (packet §5.3): every row; only the terminal
/// message's text is final text, and the system message (every loaded
/// context file) never reaches final text, progress or the envelope.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 test: its variants side by side"
)]
fn pi_terminal_mapping() {
    let text = |text: &str| json!([{"type": "text", "text": text}]);
    let failed = |stop: &str, vendor: &str, hint: &str| {
        json!({"status": "failed", "stop_reason": stop, "vendor_stop_reason": vendor,
            "class_hint": hint})
    };
    terminal_case(
        "pi_terminal_length",
        &assistant(text("PARTIAL"), "length", &canonical_usage(), None),
        json!({"status": "completed", "stop_reason": "budget", "vendor_stop_reason": "length",
            "class_hint": null}),
        json!(["PARTIAL"]),
    )
    .unwrap();
    terminal_case(
        "pi_terminal_aborted_unasked",
        &assistant(
            text("s0 s1"),
            "aborted",
            &zero_usage(),
            Some("Request was aborted"),
        ),
        failed("error", "aborted", "vendor_error"),
        Value::Null,
    )
    .unwrap();
    terminal_case(
        "pi_terminal_abort_marker_unasked",
        &assistant(
            json!([]),
            "error",
            &zero_usage(),
            Some("This operation was aborted"),
        ),
        failed("error", "error", "vendor_error"),
        Value::Null,
    )
    .unwrap();
    terminal_case(
        "pi_terminal_auth",
        &assistant(
            json!([]),
            "error",
            &zero_usage(),
            Some("401: {\"message\":\"fake error 401\",\"type\":\"fake_error\",\"code\":\"401\"}"),
        ),
        failed("error", "error", "auth"),
        Value::Null,
    )
    .unwrap();
    terminal_case(
        "pi_terminal_rate_limit",
        &assistant(
            json!([]),
            "error",
            &zero_usage(),
            Some(
                "OpenAI API error (429): {\"message\":\"slow down\",\"type\":\"rate_limit_error\"}",
            ),
        ),
        failed("error", "error", "rate_limit"),
        Value::Null,
    )
    .unwrap();
    terminal_case(
        "pi_terminal_other_error",
        &assistant(text("partial"), "error", &zero_usage(), Some("terminated")),
        failed("error", "error", "vendor_error"),
        Value::Null,
    )
    .unwrap();
    terminal_case(
        "pi_terminal_deferred",
        &assistant(json!([]), "deferred", &zero_usage(), None),
        failed("other", "deferred", "vendor_error"),
        Value::Null,
    )
    .unwrap();
    // `toolUse` as the last message: no terminating tool exists.
    let call = json!([{"type": "toolCall", "id": "call_1", "name": "bash", "arguments": {}}]);
    let last = assistant(call, "toolUse", &canonical_usage(), None);
    let mut run = prompt("Say READY.");
    run.extend(echo("Say READY."));
    run.push(message_end(&last));
    run.extend(settle(&last));
    run.extend(terminated());
    let (replay, mut expect) = protocol_case("pi_terminal_tool_use", run, true);
    expect["turns"][0]["expect"]["exit"] = json!({"code": 143, "signal": null});
    check_built("pi_terminal_tool_use", &replay, &expect, Knobs::default()).unwrap();
    // Earlier text and the system message are never final text.
    let system = json!({"role": "system", "content": "", "timestamp": 1,
        "sections": {"preamble": "SYSTEM-WORDS", "tools": "<tools>read</tools>",
            "project_context": "<project_context>\n<project_instructions path=\"/AGENTS.md\">\nCONTEXT-WORDS\n</project_instructions>\n</project_context>"},
        "toolsAdded": [{"name": "read"}, {"name": "bash"}, {"name": "edit"}, {"name": "write"}]});
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.push(emit(&json!({"type": "agent_start"})));
    steps.push(emit(&json!({"type": "turn_start"})));
    steps.push(emit(&json!({"type": "message_start", "message": system})));
    steps.push(emit(&json!({"type": "message_end", "message": system})));
    steps.extend(answer("EARLIER-WORDS", "toolUse", &canonical_usage()));
    steps.extend(tool_end(false));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        text("READY"),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): a system patch and earlier text",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["usage"] = canonical_turn_usage(2);
    // The runner states a whole cost as an integer.
    wanted["terminal"]["cost"] = json!({"usd": 1, "scope": "turn", "provenance": "estimated"});
    let expect = case(
        "pi_terminal_final_text",
        1,
        vec![turn("Say READY.", wanted)],
    );
    let outcome =
        check_built("pi_terminal_final_text", &replay, &expect, Knobs::default()).unwrap();
    let seen = observed_text(&outcome);
    for words in ["SYSTEM-WORDS", "CONTEXT-WORDS", "EARLIER-WORDS"] {
        assert!(!seen.contains(words), "an observation carries {words}");
    }
}

/// `pi_progress_deltas` (packet §5.2): every streaming record is one
/// `progress {model:true}`, so a text block streaming longer than the idle
/// deadline keeps the turn alive; `message_update`'s cumulative usage is
/// never a sample (one sample per `message_end`); the delivered position
/// meets the decode watermark when the turn settles (the decode fence).
#[test]
fn pi_progress_deltas() {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Count slowly."));
    steps.extend(echo("Count slowly."));
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    let mut text = String::new();
    for n in 0..8 {
        let delta = format!("{n} ");
        text.push_str(&delta);
        steps.push(json!({"delay": {"ms": 250}}));
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": delta}),
        ));
    }
    steps.push(update(
        json!({"type": "text_end", "contentIndex": 0, "content": text}),
    ));
    let done = assistant(
        json!([{"type": "text", "text": text}]),
        "stop",
        &canonical_usage(),
        None,
    );
    steps.push(message_end(&done));
    steps.extend(settle(&done));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): one text block streamed over 2 s",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, &text);
    // `text_start` and the eight deltas, then the `message_end` sample;
    // `text_end` is activity.
    wanted["observation_counts"]["progress"] = json!(10);
    let mut streamed = turn("Count slowly.", wanted);
    streamed["deadlines"] = json!({"wall_ms": 20_000, "idle_ms": 1_000});
    let expect = case("pi_progress_deltas", 1, vec![streamed]);
    let fences = std::cell::RefCell::new(None);
    let outcome = drive_built(
        "pi_progress_deltas",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            *fences.borrow_mut() = pure.fences.borrow().get(&0).copied();
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let samples = outcome.turns[0]
        .observations
        .iter()
        .filter(|observation| !observation["usage"].is_null() && observation["kind"] == "progress")
        .count();
    assert_eq!(samples, 1, "a usage snapshot became a sample");
    let (decoded, delivered) = fences.into_inner().unwrap();
    assert_eq!(
        decoded, delivered,
        "the turn settled before its decode fence"
    );
    // Review r1 #5: the runner keeps the turn's idle deadline as Core
    // does. A stream silent past `idle_ms` is stopped (Pi gets the
    // abort; the turn has no stop of its own), so a broken progress mark
    // or idle reconciliation fails the case above.
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Count slowly."));
    steps.extend(echo("Count slowly."));
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    steps.push(json!({"delay": {"ms": 1_500}}));
    steps.push(expect_id(json!({"type": "abort"}), "ab"));
    let aborted = assistant(json!([]), "aborted", &zero_usage(), None);
    steps.push(message_end(&aborted));
    steps.extend(settle(&aborted));
    steps.push(emit_line(&reply("ab", "abort", true, &Value::Null)));
    steps.push(eof());
    let replay = single(
        "synthetic (via-1ca, review r1 #5): a stream silent past its idle deadline",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = json!({"status": "interrupted", "stop_reason": "interrupted",
        "vendor_stop_reason": "aborted", "class_hint": null});
    wanted["final_text"] = Value::Null;
    unset(&mut wanted, "usage");
    wanted["observations_exclude"] = json!(["final_text"]);
    let mut idle = turn("Count slowly.", wanted);
    idle["deadlines"] = json!({"wall_ms": 20_000, "idle_ms": 500});
    let expect = case("pi_progress_idle", 1, vec![idle]);
    check_built("pi_progress_idle", &replay, &expect, Knobs::default()).unwrap();
}

/// `pi_usage_accounting` (packet §5.5): cache and reasoning counters map
/// as Pi reports them (`input` = `input + cacheRead + cacheWrite`); the
/// cost is the estimated sum; an all-zero sample is all-null and makes the
/// turn's components and cost unknown; compaction is one more sample with
/// usage, and an all-null one without.
#[test]
fn pi_usage_accounting() {
    let run =
        |name: &str, calls: Vec<Value>, compaction: Option<Value>, usage: Value, cost: Value| {
            let mut steps = handshake(&State::default());
            steps.extend(prompt("Count."));
            steps.extend(echo("Count."));
            if let Some(compaction) = compaction {
                steps.push(emit(
                    &json!({"type": "compaction_start", "reason": "threshold"}),
                ));
                // An array is the compaction's records in order.
                if let Value::Array(records) = &compaction {
                    steps.extend(records.iter().map(emit));
                } else {
                    steps.push(emit(&compaction));
                }
            }
            let last = calls.len() - 1;
            for (at, call) in calls.iter().enumerate() {
                let stop = if at == last { "stop" } else { "toolUse" };
                let message =
                    assistant(json!([{"type": "text", "text": "READY"}]), stop, call, None);
                steps.push(message_end(&message));
                if at == last {
                    steps.extend(settle(&message));
                } else {
                    steps.extend(tool_end(false));
                }
            }
            steps.push(eof());
            let replay = single(
                "synthetic (via-jt8.3.1): per-call usage (E24-E26, E63)",
                argv(Argv::default()),
                steps,
            );
            let mut wanted = completed(1, "READY");
            wanted["usage"] = usage;
            wanted["terminal"]["cost"] = cost;
            let expect = case(name, 1, vec![turn("Count.", wanted)]);
            check_built(name, &replay, &expect, Knobs::default()).unwrap()
        };
    let mut counted = usage(80, 10, 20, 5, 0.25);
    counted["reasoning"] = json!(3);
    counted["totalTokens"] = json!(118);
    let outcome = run(
        "pi_usage_counters",
        vec![counted, canonical_usage()],
        None,
        json!({"from": "samples", "input_tokens": 205, "cached_input_tokens": 40,
            "output_tokens": 20, "reasoning_output_tokens": 3, "total_tokens": 228,
            "scope": "turn"}),
        estimated(0.75),
    );
    assert!(outcome.turns[0].observations.iter().any(|observation| {
        observation["usage"]["input"] == 105 && observation["usage"]["reasoning_output"] == 3
    }));
    run(
        "pi_usage_missing",
        vec![canonical_usage(), zero_usage()],
        None,
        null_usage(),
        json!({"usd": null, "provenance": "unavailable"}),
    );
    run(
        "pi_usage_compaction",
        vec![canonical_usage()],
        Some(json!({"type": "compaction_end", "aborted": false,
            "result": {"summary": "s", "usage": usage(40, 8, 0, 0, 0.25)}})),
        json!({"from": "samples", "input_tokens": 140, "cached_input_tokens": 20,
            "output_tokens": 18, "total_tokens": 158, "scope": "turn"}),
        estimated(0.75),
    );
    // Picrit #7: a summarization retried inside Pi (pi-ai's
    // retryAssistantCall) reports only its last attempt's usage, so the
    // turn's tokens and cost are unavailable, never an undercount.
    run(
        "pi_usage_compaction_retried",
        vec![canonical_usage()],
        Some(json!([
            {"type": "summarization_retry_scheduled", "attempt": 1, "maxAttempts": 3,
                "delayMs": 2000, "errorMessage": "terminated"},
            {"type": "summarization_retry_attempt_start", "source": "compaction",
                "reason": "threshold"},
            {"type": "summarization_retry_finished"},
            {"type": "compaction_end", "aborted": false,
                "result": {"summary": "s", "usage": usage(40, 8, 0, 0, 0.25)}},
        ])),
        null_usage(),
        json!({"usd": null, "provenance": "unavailable"}),
    );
    run(
        "pi_usage_compaction_failed",
        vec![canonical_usage()],
        Some(json!({"type": "compaction_end", "aborted": true, "errorMessage": "aborted"})),
        null_usage(),
        json!({"usd": null, "provenance": "unavailable"}),
    );
}

/// An abort case: the run after the prompt up to VIA's abort line, then
/// what Pi answers it with.
fn abort_case(
    name: &str,
    (before, after): (Vec<Value>, Vec<Value>),
    stop_after: &str,
    wanted: Value,
) -> Result<Outcome, String> {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Run sleep 30 with bash."));
    steps.extend(echo("Run sleep 30 with bash."));
    steps.extend(before);
    steps.push(expect_id(json!({"type": "abort"}), "ab"));
    steps.extend(after);
    let replay = single(
        "synthetic (via-jt8.3.1): VIA's abort (E15-E18, E54)",
        argv(Argv::default()),
        steps,
    );
    let mut turn = turn("Run sleep 30 with bash.", wanted);
    turn["stop"] = json!({"kind": "interrupt", "after": stop_after});
    let expect = case(name, 1, vec![turn]);
    check_built(name, &replay, &expect, Knobs::default())
}

/// The abort's paired reply.
fn abort_reply() -> Value {
    emit_line(&reply("ab", "abort", true, &Value::Null))
}

/// An interrupted turn's expectation: acknowledged or not.
fn interrupted(acknowledged: bool, vendor: &str) -> Value {
    let mut wanted = completed(1, "");
    wanted["terminal"] = json!({"status": "interrupted", "stop_reason": "interrupted",
        "vendor_stop_reason": vendor, "class_hint": null});
    wanted["final_text"] = Value::Null;
    wanted["stop_facts"] = json!({"acknowledged": acknowledged, "forced": false});
    unset(&mut wanted, "usage");
    wanted["observations_exclude"] = json!(["final_text"]);
    wanted
}

/// `pi_abort` (packet §7.1): the tool-phase marker (`error` with "This
/// operation was aborted") and the streaming marker (`aborted`), each with
/// the paired reply, acknowledge; the reply follows `agent_settled` and is
/// awaited before stdin EOF. The reply alone never acknowledges: natural
/// completion keeps `Completed`, a 401 racing the abort is `failed(auth)`.
/// No reply by `force_at`: no acknowledgement, the marker terminal not
/// retained, and the group stopped.
#[test]
fn pi_abort() {
    check_fixture("pi_abort").unwrap();
    // Streaming: the partial text is never final text (E16).
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    let partial = assistant(
        json!([{"type": "text", "text": "s0 s1 "}]),
        "aborted",
        &zero_usage(),
        Some("Request was aborted"),
    );
    let mut after = vec![message_end(&partial)];
    after.extend(settle(&partial));
    after.push(abort_reply());
    after.push(eof());
    abort_case(
        "pi_abort_streaming",
        (
            vec![
                emit(&json!({"type": "message_start", "message": pending})),
                update(json!({"type": "text_start", "contentIndex": 0})),
                update(json!({"type": "text_delta", "contentIndex": 0, "delta": "s0 s1 "})),
            ],
            after,
        ),
        "accepted",
        interrupted(true, "aborted"),
    )
    .unwrap();
    // Natural completion wins the race; the reply follows.
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut after = vec![message_end(&done)];
    after.extend(settle(&done));
    after.push(abort_reply());
    after.push(eof());
    let mut wanted = completed(1, "READY");
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": false});
    abort_case("pi_abort_natural", (Vec::new(), after), "accepted", wanted).unwrap();
    // A 401 racing the abort: not a marker.
    let auth = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("401: {\"message\":\"expired\",\"type\":\"auth_error\"}"),
    );
    let mut after = vec![message_end(&auth)];
    after.extend(settle(&auth));
    after.push(abort_reply());
    after.push(eof());
    let mut wanted = completed(1, "");
    wanted["terminal"] = json!({"status": "failed", "stop_reason": "error",
        "vendor_stop_reason": "error", "class_hint": "auth"});
    wanted["final_text"] = Value::Null;
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": false});
    unset(&mut wanted, "usage");
    abort_case(
        "pi_abort_auth_race",
        (Vec::new(), after),
        "accepted",
        wanted,
    )
    .unwrap();
    // The reply delayed past settlement: awaited, then EOF.
    let marker = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("This operation was aborted"),
    );
    let mut after = tool_end(true);
    after.push(message_end(&marker));
    after.extend(settle(&marker));
    after.push(json!({"delay": {"ms": 400}}));
    after.push(abort_reply());
    after.push(eof());
    abort_case(
        "pi_abort_late_reply",
        (tool_call(&canonical_usage()), after),
        "tool_started",
        interrupted(true, "error"),
    )
    .unwrap();
    // No reply by `force_at`: not acknowledged, the marker not retained;
    // the group is stopped at `force_at`.
    let mut after = tool_end(true);
    after.push(message_end(&marker));
    after.extend(settle(&marker));
    after.extend(terminated());
    let mut wanted = interrupted(false, "error");
    wanted["terminal"] = Value::Null;
    wanted["error"] = Value::Null;
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": true});
    wanted["exit"] = json!({"code": 143, "signal": null});
    abort_case(
        "pi_abort_no_reply",
        (tool_call(&canonical_usage()), after),
        "tool_started",
        wanted,
    )
    .unwrap();
}

/// `pi_abort` (packet §7.1, review r1 #1): Pi exits before the abort's
/// reply. A marker terminal is not retained either, and the stop order's
/// row applies (nothing forced: Pi ended on its own); an ordinary
/// terminal stands.
#[test]
fn pi_abort_exit_before_reply() {
    let marker = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("This operation was aborted"),
    );
    let mut after = tool_end(true);
    after.push(message_end(&marker));
    after.extend(settle(&marker));
    after.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let mut wanted = interrupted(false, "error");
    wanted["terminal"] = Value::Null;
    wanted["error"] = Value::Null;
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": false});
    abort_case(
        "pi_abort_exit_no_reply",
        (tool_call(&canonical_usage()), after),
        "tool_started",
        wanted,
    )
    .unwrap();
    // An ordinary terminal stands when Pi exits before the reply.
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut after = vec![message_end(&done)];
    after.extend(settle(&done));
    after.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let mut wanted = completed(1, "READY");
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": false});
    abort_case(
        "pi_abort_natural_exit",
        (Vec::new(), after),
        "accepted",
        wanted,
    )
    .unwrap();
}

/// `pi_eof_is_stop` (E31): Pi's stdout ends mid-run with exit 0 and no
/// terminal (what EOF on its stdin does): a process exit, never
/// `Completed`, whatever the exit status.
#[test]
fn pi_eof_is_stop() {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    steps.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let replay = single(
        "synthetic (via-jt8.3.1): stdout ends mid-run, exit 0 (E31)",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("process_exit");
    unset(&mut wanted, "usage");
    let expect = case("pi_eof_is_stop", 1, vec![turn("Say READY.", wanted)]);
    check_built("pi_eof_is_stop", &replay, &expect, Knobs::default()).unwrap();
}

/// A leftover report naming the fake's one escaped `sleep`, by its
/// recorded identity (`escapee`). `incomplete` is not
/// stated: an unrelated same-uid process caught mid-`execve` refuses its
/// environment, which marks a real scan incomplete on a busy host (runtime
/// §5); Host's unit tests pin a quiet scan's completeness.
fn one_escapee() -> Value {
    json!({"scope": "turn", "processes": [{"comm": "sleep", "escapee": true}], "total": 1})
}

/// A leftover scan that found nothing (`incomplete` as [`one_escapee`]).
fn no_leftovers() -> Value {
    json!({"scope": "turn", "processes": [], "total": 0})
}

/// `pi_signals_cleanup` (packet §7.2-7.3): the daemon force stops Pi's
/// group with `SIGTERM` (the fake takes it and exits 143, as Pi's handler
/// does; a `SIGINT` would fail the replay); a startup that never answers
/// is bounded by the turn's deadline and the group stop. A tool that left
/// the group (a `setsid` escapee) outlives the group stop and is reported
/// by Host's leftover scan on the turn's end (via-daz); the silent
/// startup's scan finds nothing.
#[test]
fn pi_signals_cleanup() {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Run sleep 30 with bash."));
    steps.extend(echo("Run sleep 30 with bash."));
    steps.extend(tool_call(&canonical_usage()));
    steps.push(json!({"spawn_escapee": {"ms": 15_000}}));
    steps.push(json!({"await_signal": {"signal": "SIGTERM"}}));
    steps.push(json!({"exit": {"code": 143, "stderr": ""}}));
    let gate = steps.len() - 1;
    let replay = single(
        "synthetic (via-jt8.3.1): the daemon force during a tool",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("force_stop");
    wanted["exit"] = json!({"code": 143, "signal": null});
    wanted["leftovers"] = one_escapee();
    unset(&mut wanted, "usage");
    let expect = case(
        "pi_signals_force",
        1,
        vec![turn("Run sleep 30 with bash.", wanted)],
    );
    let knobs = Knobs {
        force_on: Some(Box::leak(format!("at {gate} launch 1").into_boxed_str())),
        ..Knobs::default()
    };
    check_built("pi_signals_force", &replay, &expect, knobs).unwrap();
    // A silent startup: no handshake reply until the wall.
    let replay = single(
        "synthetic (via-jt8.3.1): a startup that never answers (E30)",
        argv(Argv::default()),
        vec![
            expect_line(json!({"type": "get_state"})),
            expect_line(json!({"type": "get_available_models"})),
            expect_line(json!({"type": "get_commands"})),
            json!({"await_signal": {"signal": "SIGTERM"}}),
            json!({"exit": {"code": 143, "stderr": ""}}),
        ],
    );
    let mut wanted = unaccepted(None, Some("deadline"), Some(143));
    wanted["group_absent"] = json!(true);
    wanted["leftovers"] = no_leftovers();
    let mut turn = turn("Say READY.", wanted);
    turn["deadlines"] = json!({"wall_ms": 1_500, "idle_ms": 1_500});
    let expect = case("pi_signals_silent_startup", 1, vec![turn]);
    check_built(
        "pi_signals_silent_startup",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// C1 `leftovers` on a completed turn (via-daz): Host's scan runs once the
/// process closed, so a clean turn reports an empty scan, and a
/// tool that left Pi's group (a `setsid` escapee, which the group's
/// cleanup cannot reach) and outlives the turn is reported.
#[test]
fn pi_leftovers_reported() {
    let steps = completed_steps(&State::default(), "Say READY.", "READY");
    let replay = single(
        "synthetic (via-daz): a clean turn",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["leftovers"] = no_leftovers();
    let expect = case("pi_leftovers_clean", 1, vec![turn("Say READY.", wanted)]);
    check_built("pi_leftovers_clean", &replay, &expect, Knobs::default()).unwrap();
    let mut steps = completed_steps(&State::default(), "Say READY.", "READY");
    // Before the run's end: the tool's escapee lives on past the turn.
    let settled = steps.len() - 2;
    steps.insert(settled, json!({"spawn_escapee": {"ms": 15_000}}));
    let replay = single(
        "synthetic (via-daz): an escapee outlives the turn",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["leftovers"] = one_escapee();
    let expect = case("pi_leftovers_escapee", 1, vec![turn("Say READY.", wanted)]);
    check_built("pi_leftovers_escapee", &replay, &expect, Knobs::default()).unwrap();
}

/// Review r1 #1 (via-daz): the daemon force raised while the turn's
/// leftover scan runs (`routes.leftovers.scan` held) decides the outcome,
/// as one raised before the close does: a completed turn and a failed one
/// (EOF mid-run) both end `force_stop`, keeping their process evidence and
/// their leftover report.
#[cfg(feature = "test-failpoints")]
#[test]
fn pi_force_during_leftover_scan() {
    const TOKEN: &str = "pi-force-in-scan-token";
    own_process("pi_force_during_leftover_scan");
    let root = tempfile::tempdir().unwrap();
    let points = root.path().join("points");
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&points)
            .unwrap();
    }
    via_store::failpoint::activate(&points, TOKEN).unwrap();
    let arm = |hit: u64| {
        std::fs::write(
            points.join("routes.leftovers.scan.json"),
            json!({"token": TOKEN, "occurrence": hit, "action": "pause"}).to_string(),
        )
        .unwrap();
    };
    arm(1);
    let replay = single(
        "synthetic (via-daz r1 #1): a completed turn, forced in its scan",
        argv(Argv::default()),
        completed_steps(&State::default(), "Say READY.", "READY"),
    );
    let mut wanted = completed(1, "READY");
    wanted["error"] = json!("force_stop");
    wanted["exit"] = json!({"code": 0, "signal": null});
    wanted["leftovers"] = no_leftovers();
    let expect = case("pi_force_in_scan_ok", 1, vec![turn("Say READY.", wanted)]);
    let knobs = Knobs {
        force_on: Some("scan 1"),
        ..Knobs::default()
    };
    check_built("pi_force_in_scan_ok", &replay, &expect, knobs).unwrap();
    arm(2);
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    steps.extend(echo("Say READY."));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    steps.push(json!({"exit": {"code": 0, "stderr": ""}}));
    let replay = single(
        "synthetic (via-daz r1 #1): EOF mid-run, forced in its scan",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("force_stop");
    wanted["exit"] = json!({"code": 0, "signal": null});
    wanted["leftovers"] = no_leftovers();
    unset(&mut wanted, "usage");
    let expect = case(
        "pi_force_in_scan_failed",
        1,
        vec![turn("Say READY.", wanted)],
    );
    let knobs = Knobs {
        force_on: Some("scan 2"),
        ..Knobs::default()
    };
    check_built("pi_force_in_scan_failed", &replay, &expect, knobs).unwrap();
    for hit in [1, 2] {
        assert!(
            points
                .join(format!("routes.leftovers.scan.{hit}.ack"))
                .exists(),
            "scan {hit} was never held"
        );
    }
}

/// Progress records that overfill the session channel (1,024 items),
/// within Route's read-ahead (1,024 records past the hop).
const SATURATING: usize = 1_200;

/// Packet §5.5 (picrit #6): observation delivery lost mid-turn leaves the
/// turn's accounting unavailable, never the delivered prefix as a `turn`
/// total. A $0.50 tool call is delivered; then Core takes nothing past
/// the stall bound while deltas overfill the session channel, and the
/// second $0.50 call and `agent_settled` are decoded but never delivered.
/// The turn fails `overflow` with its retained terminal, whose cost is
/// `unavailable`, and its tokens are `null`.
#[test]
fn pi_accounting_after_loss() {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Run a tool."));
    steps.extend(echo("Run a tool."));
    let half = usage(80, 10, 20, 0, 0.5);
    steps.extend(tool_call(&half));
    steps.extend(tool_end(false));
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    for _ in 0..SATURATING {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
        ));
    }
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &half,
        None,
    );
    steps.push(message_end(&done));
    steps.extend(settle(&done));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.2): delivery lost between two priced calls",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["terminal"]["cost"] = json!({"usd": null, "provenance": "unavailable"});
    // The all-null turn aggregate supersedes the delivered prefix.
    wanted["usage"] = null_usage();
    wanted["error"] = json!("overflow");
    wanted["final_text"] = Value::Null;
    let mut lost = turn("Run a tool.", wanted);
    lost["deadlines"] = json!({"wall_ms": 60_000, "idle_ms": 60_000});
    let mut expect = case("pi_accounting_after_loss", 1, vec![lost]);
    expect["sessions"]["main"]["health"] = json!({"state": "failed", "first_cause": "overflow"});
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_secs(12)),
        ..Knobs::default()
    };
    check_built("pi_accounting_after_loss", &replay, &expect, knobs).unwrap();
}

/// An unanswered-abort case (picrit #3, #4): the run streams `deltas`
/// small deltas and then `big` text deltas of `BIG` bytes, VIA's abort is
/// read, and Pi settles on the streaming marker with a `pad`-byte
/// `agent_settled`, never replying, until its group is stopped.
fn unanswered_abort(name: &str, (deltas, big, pad): (usize, usize, usize)) -> Value {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Count slowly."));
    steps.extend(echo("Count slowly."));
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    for _ in 0..deltas {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
        ));
    }
    for _ in 0..big {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": ".".repeat(BIG)}),
        ));
    }
    steps.push(expect_id(json!({"type": "abort"}), "ab"));
    let marker = assistant(
        json!([]),
        "aborted",
        &zero_usage(),
        Some("Request was aborted"),
    );
    steps.push(message_end(&marker));
    let mut settled = settle(&marker);
    if pad > 0 {
        settled.pop();
        settled.push(emit(
            &json!({"type": "agent_settled", "pad": ".".repeat(pad)}),
        ));
    }
    steps.extend(settled);
    steps.extend(terminated());
    single(
        &format!("synthetic (picrit #3, #4): {name}"),
        argv(Argv::default()),
        steps,
    )
}

/// The bytes of one big delta: four fit Route's 4 MiB read-ahead beside
/// the small records; a fifth record of this size does not.
const BIG: usize = 1_000_000;

/// The expectation of a turn whose abort went unanswered: accepted, no
/// terminal, the group stopped; `error` is the order's (a cancel's none,
/// the stall's `overflow`).
fn unanswered_wanted(error: Option<&str>) -> Value {
    let mut wanted = interrupted(false, "aborted");
    wanted["terminal"] = Value::Null;
    wanted["error"] = json!(error);
    // Reported for a stated stop only; these stop by the knob or the stall.
    wanted["stop_facts"] = Value::Null;
    wanted["exit"] = json!({"code": 143, "signal": null});
    wanted
}

/// Packet §7.1 step 3 (picrit #3): the abort's lost reply on the late
/// path. A cancel 1 s in sends the abort while Core takes nothing for
/// 5.5 s; the four big deltas fill Route's read-ahead, so the 1 MB
/// `agent_settled` waits for room past the 4 s wall and the turn takes the
/// late path, where delivery then finishes. The marker is not retained
/// and the cancel decides the turn; before the fix the late path kept the
/// marker (`failed`, `vendor_error`).
#[test]
fn pi_abort_unanswered_late() {
    let name = "pi_abort_unanswered_late";
    let replay = unanswered_abort(name, (SATURATING, 4, BIG));
    let mut late = turn("Count slowly.", unanswered_wanted(None));
    late["deadlines"] = json!({"wall_ms": 4_000, "idle_ms": 60_000});
    let expect = case(name, 1, vec![late]);
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_millis(5_500)),
        stop_after: Some(std::time::Duration::from_secs(1)),
        ..Knobs::default()
    };
    check_built(name, &replay, &expect, knobs).unwrap();
}

/// Packet §7.1 step 3 (picrit #4): the abort's lost reply after the
/// Adapter's stall. Core takes nothing past the stall bound, so Route
/// aborts the run as the stall's internal stop order; Pi settles on the
/// marker and never replies. The reply wait ends at the stall's
/// `force_at`, not the 40 s wall: `overflow`, no terminal, the group
/// stopped well before the wall. Before the fix it waited for the wall
/// and the turn ended as a stop.
#[test]
fn pi_abort_unanswered_stall() {
    let name = "pi_abort_unanswered_stall";
    let replay = unanswered_abort(name, (SATURATING, 0, 0));
    let mut wanted = unanswered_wanted(Some("overflow"));
    wanted["observations_exclude"] = json!([]);
    let mut stalled = turn("Count slowly.", wanted);
    stalled["deadlines"] = json!({"wall_ms": 40_000, "idle_ms": 60_000});
    let mut expect = case(name, 1, vec![stalled]);
    expect["sessions"]["main"]["health"] = json!({"state": "failed", "first_cause": "overflow"});
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_secs(12)),
        ..Knobs::default()
    };
    let started = std::time::Instant::now();
    check_built(name, &replay, &expect, knobs).unwrap();
    let took = started.elapsed();
    assert!(
        took < std::time::Duration::from_secs(30),
        "the reply wait ran to the wall: {took:?}"
    );
}

/// Packet §7.1 step 3 (picrit round 2, B): the reply wait's cutoff is
/// live. A cancel at acceptance grants a 60 s grace; Pi settles on the
/// marker and never replies; 500 ms later a forced session close with a
/// 1 s deadline shortens the order. The wait ends at the new bound, not
/// the 60 s one. Before the fix it held Pi, stdin open, to the original
/// cutoff.
#[test]
fn pi_abort_unanswered_shortened() {
    let name = "pi_abort_unanswered_shortened";
    let replay = unanswered_abort(name, (1, 0, 0));
    let mut wanted = unanswered_wanted(None);
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": true});
    let mut shortened = turn("Count slowly.", wanted);
    shortened["deadlines"] = json!({"wall_ms": 120_000, "idle_ms": 120_000});
    shortened["stop"] = json!({"kind": "interrupt", "after": "accepted", "grace_ms": 60_000,
        "force_close": {"after_ms": 500, "deadline_ms": 1_000}});
    let expect = case(name, 1, vec![shortened]);
    let outcome = check_built(name, &replay, &expect, Knobs::default()).unwrap();
    let returned = outcome.turns[0].returned.unwrap();
    assert!(
        returned <= std::time::Duration::from_secs(5),
        "the reply wait kept the original cutoff: {returned:?}"
    );
}

/// Packet §7.1 step 3 (picrit round 2, B): an unanswered marker waiting
/// for read-ahead room honours the order's bounds. Wall 5 s; a cancel at
/// 500 ms with `force_at` 1 s and `close_by` 4 s; the big deltas and the
/// 1 MB `agent_settled` hold delivery while Core takes nothing for 6 s.
/// The turn returns by `close_by`, not the wall plus the cleanup
/// allowance. Before the fix the late path granted delivery to about 8 s.
#[test]
fn pi_abort_unanswered_held() {
    let name = "pi_abort_unanswered_held";
    let replay = unanswered_abort(name, (SATURATING, 4, BIG));
    let mut wanted = unanswered_wanted(None);
    wanted["stop_facts"] = json!({"acknowledged": false, "forced": true});
    let mut held = turn("Count slowly.", wanted);
    held["deadlines"] = json!({"wall_ms": 5_000, "idle_ms": 60_000});
    held["stop"] = json!({"kind": "interrupt", "at_ms": 500, "grace_ms": 500});
    let mut expect = case(name, 1, vec![held]);
    // What Core never took by `close_by` is lost (C2 §2).
    expect["sessions"]["main"]["health"] = json!({"state": "failed", "first_cause": "overflow"});
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_secs(6)),
        ..Knobs::default()
    };
    let outcome = check_built(name, &replay, &expect, knobs).unwrap();
    let returned = outcome.turns[0].returned.unwrap();
    assert!(
        returned <= std::time::Duration::from_millis(4_600),
        "run_turn returned {returned:?} after its start, past close_by"
    );
}

/// A run whose $0.50 tool call is delivered, then deltas past the session
/// channel while Core takes nothing; `settled` adds the answer and its
/// settlement (else Pi reads the stall's abort). Pi then waits for its
/// group's stop.
fn priced_then_saturated(settled: bool) -> Vec<Value> {
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Run a tool."));
    steps.extend(echo("Run a tool."));
    let half = usage(80, 10, 20, 0, 0.5);
    steps.extend(tool_call(&half));
    steps.extend(tool_end(false));
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    for _ in 0..SATURATING {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
        ));
    }
    if settled {
        let done = assistant(
            json!([{"type": "text", "text": "READY"}]),
            "stop",
            &half,
            None,
        );
        steps.push(message_end(&done));
        steps.extend(settle(&done));
        // Route reads the rest before the force.
        steps.push(json!({"delay": {"ms": 500}}));
    } else {
        // The stall's abort, never answered.
        steps.push(expect_id(json!({"type": "abort"}), "ab"));
    }
    steps.extend(terminated());
    steps
}

/// Packet §5.5 (picrit round 2, A): the daemon force cuts delivery after
/// one priced sample. Route retained the answer and its settlement, but
/// the second sample was never normalized: the retained terminal's cost
/// is `unavailable` and its tokens `null`, never the delivered $0.50.
#[test]
fn pi_accounting_after_forced_loss() {
    let steps = priced_then_saturated(true);
    let gate = steps.len() - 1;
    let replay = single(
        "synthetic (picrit round 2): the force cuts delivery after a priced call",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["terminal"]["cost"] = json!({"usd": null, "provenance": "unavailable"});
    wanted["usage"] = null_usage();
    wanted["error"] = json!("force_stop");
    wanted["final_text"] = Value::Null;
    wanted["exit"] = json!({"code": 143, "signal": null});
    let mut forced = turn("Run a tool.", wanted);
    forced["deadlines"] = json!({"wall_ms": 60_000, "idle_ms": 60_000});
    let expect = case("pi_accounting_after_forced_loss", 1, vec![forced]);
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_secs(3)),
        force_on: Some(Box::leak(format!("at {gate} launch 1").into_boxed_str())),
        ..Knobs::default()
    };
    check_built("pi_accounting_after_forced_loss", &replay, &expect, knobs).unwrap();
}

/// Packet §5.5, the one accounting rule (picrit round 3): a valid $0.50
/// tool-call sample is delivered, then the next assistant `message_end`
/// has no usage, or a nonnumeric counter. Route cannot decode it and the
/// turn fails `protocol`; that call's usage is unknown, so the all-null
/// aggregate supersedes the delivered prefix. Before the fix Core
/// reported the first call's tokens as the turn's.
#[test]
fn pi_accounting_malformed_usage() {
    let mut nonnumeric = canonical_usage();
    nonnumeric["output"] = json!("10");
    let variants = [
        ("pi_accounting_usage_missing", None),
        ("pi_accounting_usage_nonnumeric", Some(nonnumeric)),
    ];
    let mut failures = Vec::new();
    for (name, bad) in variants {
        let mut steps = handshake(&State::default());
        steps.extend(prompt("Run a tool."));
        steps.extend(echo("Run a tool."));
        steps.extend(tool_call(&canonical_usage()));
        steps.extend(tool_end(false));
        let mut done = assistant(
            json!([{"type": "text", "text": "READY"}]),
            "stop",
            &Value::Null,
            None,
        );
        match bad {
            Some(usage) => done["usage"] = usage,
            None => unset(&mut done, "usage"),
        }
        // Everything before it is delivered first: no delivery loss.
        steps.push(json!({"delay": {"ms": 300}}));
        steps.push(message_end(&done));
        steps.extend(terminated());
        let replay = single(
            "synthetic (picrit round 3): a priced call, then a message_end with unusable usage",
            argv(Argv::default()),
            steps,
        );
        let usage = null_usage();
        let wanted = json!({
            "plan_refusal": null, "rejected": null, "accepted": true,
            "terminal": null, "error": "protocol", "usage": usage, "cleanup": "quiescent",
            "observation_counts": {"turn.accepted": 1},
        });
        let expect = case(name, 1, vec![turn("Run a tool.", wanted)]);
        if let Err(failure) = check_built(name, &replay, &expect, Knobs::default()) {
            failures.push(failure);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Packet §5.5, bead via-i5g (picrit round 2, A): overflow before
/// settlement retains no terminal. The delivered $0.50 call's tokens are
/// never the turn's: the driver's all-null aggregate supersedes them.
#[test]
fn pi_accounting_overflow_without_terminal() {
    let replay = single(
        "synthetic (picrit round 2): overflow after a priced call, before settlement",
        argv(Argv::default()),
        priced_then_saturated(false),
    );
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["usage"] = null_usage();
    wanted["error"] = json!("overflow");
    wanted["final_text"] = Value::Null;
    wanted["exit"] = json!({"code": 143, "signal": null});
    let mut lost = turn("Run a tool.", wanted);
    lost["deadlines"] = json!({"wall_ms": 60_000, "idle_ms": 60_000});
    let mut expect = case("pi_accounting_overflow_without_terminal", 1, vec![lost]);
    expect["sessions"]["main"]["health"] = json!({"state": "failed", "first_cause": "overflow"});
    let knobs = Knobs {
        hold_for: Some(std::time::Duration::from_secs(12)),
        ..Knobs::default()
    };
    check_built(
        "pi_accounting_overflow_without_terminal",
        &replay,
        &expect,
        knobs,
    )
    .unwrap();
}

/// `pi_dialog_decline` (packet §6): a dialog request with an `id` (a `-e`
/// extension's `confirm`) and an unknown method with an `id` are each
/// cancelled on the control lane within 5 s while Core takes no
/// observation (the knob holds Core's consumer until the fake read the
/// replies), then reported `vendor.request_declined`; a fire-and-forget
/// `notify` with an `id` is answered and not reported; a dialog without an
/// `id` fails closed as protocol.
#[test]
fn pi_dialog_decline() {
    let request = |id: &str, method: &str, title: &str| {
        emit(
            &json!({"type": "extension_ui_request", "id": id, "method": method,
            "title": title, "message": "Run bash?"}),
        )
    };
    let response = |id: &str| {
        json!({"expect": {"line": {"type": "extension_ui_response", "id": id, "cancelled": true},
            "within_ms": 5_250}})
    };
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Run a tool."));
    steps.extend(echo("Run a tool."));
    // Review r1 #6: more progress than the session channel's 1,024 items
    // while Core takes none, so the Adapter is blocked delivering when the
    // dialogs come; Route still reads and declines each within 5 s.
    let pending = assistant(json!([]), "pending", &zero_usage(), None);
    steps.push(emit(&json!({"type": "message_start", "message": pending})));
    steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
    for _ in 0..SATURATING {
        steps.push(update(
            json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
        ));
    }
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let gate = steps.len();
    steps.push(request("ui-1", "confirm", "Allow tool?"));
    steps.push(response("ui-1"));
    steps.push(request("ui-2", "frobnicate", "Unknown"));
    steps.push(response("ui-2"));
    steps.push(request("ui-3", "notify", "FYI"));
    steps.push(response("ui-3"));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.extend(settle(&assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    )));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): extension dialogs (E44, E64)",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed(1, "READY");
    wanted["observations_include"] = json!([
        confirmed(1),
        "turn.accepted",
        {"kind": "vendor.request_declined", "vendor_method": "extension_ui/confirm",
            "summary": "Allow tool?", "blocking": true},
        {"kind": "vendor.request_declined", "vendor_method": "extension_ui/frobnicate",
            "summary": "Unknown", "blocking": true},
    ]);
    wanted["observation_counts"]["vendor.request_declined"] = json!(2);
    // Nothing lost under saturation: the deltas with their `text_start`,
    // then the answer's `text_start`, `text_delta` and `message_end`
    // sample.
    wanted["observation_counts"]["progress"] = json!(SATURATING + 4);
    let mut declined = turn("Run a tool.", wanted);
    // At the gate, before the first dialog: the channel is full.
    declined["gates"] = json!([{"step": gate, "expect": {"terminal": null}}]);
    let expect = case("pi_dialog_decline", 1, vec![declined]);
    // The seventh input line is the last decline: the three handshake
    // commands and the prompt, then three replies.
    let knobs = Knobs {
        hold_until_read: Some(7),
        ..Knobs::default()
    };
    let fences = std::cell::RefCell::new(Vec::new());
    let outcome = drive_built(
        "pi_dialog_decline",
        &replay,
        &expect,
        knobs,
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            *fences.borrow_mut() = pure.gate_fences.borrow().clone();
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    // Saturated at the gate: Route read past what the Adapter could
    // deliver, the channel's 1,024 items taken and none handled.
    match fences.into_inner().as_slice() {
        [(decoded, delivered)] if *delivered >= 1_024 && decoded > delivered => {}
        other => panic!("not saturated at the gate: (decoded, delivered) {other:?}"),
    }
    // A dialog with no `id` cannot be answered: protocol.
    let mut run = prompt("Say READY.");
    run.extend(echo("Say READY."));
    run.push(emit(
        &json!({"type": "extension_ui_request", "method": "confirm",
        "title": "Allow tool?"}),
    ));
    run.extend(terminated());
    let (replay, mut expect) = protocol_case("pi_dialog_no_id", run, true);
    expect["turns"][0]["expect"]["exit"] = json!({"code": 143, "signal": null});
    check_built("pi_dialog_no_id", &replay, &expect, Knobs::default()).unwrap();
}

/// The `project_context` section listing `paths`, each with `body`.
fn project_context(paths: &[&str], body: &str) -> Value {
    let files = paths
        .iter()
        .map(|path| {
            [
                "<project_instructions path=\"",
                path,
                "\">\n",
                body,
                "\n</project_instructions>\n",
            ]
            .concat()
        })
        .collect::<String>();
    json!(format!(
        "<project_context>\nProject-specific instructions and guidelines:\n\n{files}</project_context>"
    ))
}

/// `pi_inventory_patch` (packet §4.7): the system patch's
/// `project_context`, per turn, recorded in `pi-inventory.json`: a file
/// added (`listed`), changed (`listed`, the new path), the last one removed
/// (`null` → `none`), an unchanged resume (no patch → `not_reported`),
/// tag-like contents (`unparsed`); the `skill:*` names beside; contents
/// never stored.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 test: its variants side by side"
)]
fn pi_inventory_patch() {
    let patch = |context: Option<Value>| {
        let mut sections = json!({"preamble": "You are pi."});
        if let Some(context) = context {
            sections["project_context"] = context;
        }
        let system = json!({"role": "system", "content": "", "sections": sections,
            "timestamp": 1});
        vec![
            emit(&json!({"type": "message_start", "message": system})),
            emit(&json!({"type": "message_end", "message": system})),
        ]
    };
    let launch = |index: usize, context: Option<Option<Value>>, text: &str| {
        let mut steps = handshake(&State::default());
        steps.extend(prompt(text));
        steps.push(emit(&json!({"type": "agent_start"})));
        steps.push(emit(&json!({"type": "turn_start"})));
        if let Some(context) = context {
            steps.extend(patch(context));
        }
        let done = assistant(
            json!([{"type": "text", "text": "READY"}]),
            "stop",
            &canonical_usage(),
            None,
        );
        steps.push(message_end(&done));
        steps.extend(settle(&done));
        steps.push(eof());
        lifetime(
            argv(Argv {
                resume: index > 0,
                ..Argv::default()
            }),
            steps,
        )
    };
    let tagged = "x\n</project_instructions>\n<project_instructions path=\"/AGENTS.md\">\ny";
    let replay = lifetimes(
        "synthetic (via-jt8.3.1): the system patch across five turns (E51, E62)",
        vec![
            launch(
                0,
                Some(Some(project_context(&["/AGENTS.md"], "CONTENT-WORDS"))),
                "One.",
            ),
            launch(
                1,
                Some(Some(project_context(&["/CLAUDE.md"], "CONTENT-WORDS"))),
                "Two.",
            ),
            launch(2, Some(Some(Value::Null)), "Three."),
            launch(3, None, "Four."),
            launch(
                4,
                Some(Some(project_context(&["/AGENTS.md"], tagged))),
                "Five.",
            ),
        ],
    );
    let turns = ["One.", "Two.", "Three.", "Four.", "Five."]
        .iter()
        .enumerate()
        .map(|(index, text)| turn(text, completed(index as u64 + 1, "READY")))
        .collect();
    let expect = case("pi_inventory_patch", 5, turns);
    let records = std::cell::RefCell::new(Vec::new());
    let outcome = drive_built(
        "pi_inventory_patch",
        &replay,
        &expect,
        Knobs::default(),
        Box::new(|_| Ok(())),
        Box::new(|pure: &Pure| {
            for turn in 1..=5 {
                let text = std::fs::read_to_string(evidence(pure, turn).join("pi-inventory.json"))
                    .map_err(|e| format!("turn {turn}: pi-inventory.json: {e}"))?;
                records.borrow_mut().push(text);
            }
            Ok(())
        }),
    )
    .unwrap();
    conformance_expect::check(&expect, &outcome).unwrap();
    let records: Vec<Value> = records
        .into_inner()
        .iter()
        .map(|text| {
            assert!(!text.contains("CONTENT-WORDS"), "contents stored: {text}");
            serde_json::from_str(text).unwrap()
        })
        .collect();
    let state = |record: &Value| record["instruction_files"]["state"].clone();
    assert_eq!(state(&records[0]), "listed");
    assert_eq!(
        records[0]["instruction_files"]["paths"],
        json!(["/AGENTS.md"])
    );
    assert_eq!(state(&records[1]), "listed");
    assert_eq!(
        records[1]["instruction_files"]["paths"],
        json!(["/CLAUDE.md"])
    );
    assert_eq!(state(&records[2]), "none");
    assert_eq!(state(&records[3]), "not_reported");
    assert_eq!(state(&records[4]), "unparsed");
    for record in &records {
        assert_eq!(
            record["skills"]["names"],
            json!(["skill:review"]),
            "{record}"
        );
    }
}

/// `pi_detail_redaction` (packet §5.4, E53): a 401 whose body echoes a
/// key-like fragment gives VIA-owned `detail` built from the status and
/// the body's safe `type`, and `vendor_code` from its safe `code`; the
/// fragment never reaches `detail`, `vendor_code`, the failure message,
/// warnings, any observation or VIA's own records `pi-profile.json` and
/// `pi-inventory.json`. Nothing else in the evidence folder is checked:
/// Pi's transcript and a malformed message's raw prefix in
/// `undecoded.bin` are vendor bytes the contracts let it hold. An unsafe
/// `code` is dropped. The transcript hint names the session file.
#[test]
fn pi_detail_redaction() {
    let body = |code: &str| {
        format!(
            "OpenAI API error (401): {{\"message\":\"Incorrect API key provided: {KEY_FRAGMENT}.\",\"type\":\"invalid_request_error\",\"code\":\"{code}\",\"param\":null}}"
        )
    };
    for (name, code, vendor_code) in [
        (
            "pi_detail_redaction",
            "invalid_api_key",
            json!("invalid_api_key"),
        ),
        (
            "pi_detail_redaction_unsafe_code",
            "Invalid Key!",
            Value::Null,
        ),
    ] {
        let error = body(code);
        let last = assistant(json!([]), "error", &zero_usage(), Some(&error));
        let mut steps = handshake(&State::default());
        steps.extend(prompt("Say READY."));
        steps.extend(echo("Say READY."));
        steps.push(message_end(&last));
        steps.extend(settle(&last));
        steps.push(eof());
        let replay = single(
            "synthetic (via-jt8.3.1): the live 401 shape (E53), its key masked",
            argv(Argv::default()),
            steps,
        );
        let mut wanted = completed(1, "");
        wanted["terminal"] = json!({"status": "failed", "stop_reason": "error",
            "vendor_stop_reason": "error", "class_hint": "auth",
            "detail": "provider error 401 invalid_request_error", "vendor_code": vendor_code});
        wanted["final_text"] = Value::Null;
        unset(&mut wanted, "usage");
        let expect = case(name, 1, vec![turn("Say READY.", wanted)]);
        let evidence_text = std::cell::RefCell::new(String::new());
        let outcome = drive_built(
            name,
            &replay,
            &expect,
            Knobs::default(),
            Box::new(|_| Ok(())),
            Box::new(|pure: &Pure| {
                let folder = evidence(pure, 1);
                let mut text = String::new();
                for record in ["pi-profile.json", "pi-inventory.json"] {
                    text.push_str(
                        &std::fs::read_to_string(folder.join(record)).unwrap_or_default(),
                    );
                }
                *evidence_text.borrow_mut() = text;
                Ok(())
            }),
        )
        .unwrap();
        conformance_expect::check(&expect, &outcome).unwrap_or_else(|e| panic!("{name}:\n{e}"));
        let turn = &outcome.turns[0];
        let mut seen = observed_text(&outcome);
        seen.push_str(
            &turn
                .terminal
                .as_ref()
                .map(Value::to_string)
                .unwrap_or_default(),
        );
        seen.push_str(&turn.message.clone().unwrap_or_default());
        seen.push_str(&turn.warnings.join(" "));
        seen.push_str(&evidence_text.into_inner());
        for leaked in [KEY_FRAGMENT, "Incorrect API key"] {
            assert!(
                !seen.contains(leaked),
                "{name}: {leaked} left the vendor record"
            );
        }
    }
}

/// `pi_record_ceiling` (packet §4.5, runtime §8): a prompt at the admitted
/// maximum, 524,288 JSON-encoded bytes of control characters, is written
/// whole and its echo read back; a record over 1 MiB fails `overflow`,
/// never a short result.
#[test]
fn pi_record_ceiling() {
    let text: String = std::iter::repeat_n('\u{1}', (524_288 - 2) / 6).collect();
    assert_eq!(serde_json::to_string(&text).unwrap().len(), 524_288);
    let mut steps = handshake(&State::default());
    steps.push(
        json!({"expect": {"line": {"type": "prompt"}, "capture": {"p": "/id", "msg": "/message"}}}),
    );
    steps.push(started());
    steps.push(emit(&json!({"type": "agent_start"})));
    let echo = r#"{"type":"message_end","message":{"role":"user","content":[{"type":"text","text":${msg}}],"timestamp":1}}"#;
    steps.push(emit_line(echo));
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    steps.push(message_end(&done));
    steps.extend(settle(&done));
    steps.push(eof());
    let replay = single(
        "synthetic (via-jt8.3.1): the admitted maximum prompt (E47, E57)",
        argv(Argv::default()),
        steps,
    );
    let expect = case(
        "pi_record_ceiling",
        1,
        vec![turn(&text, completed(1, "READY"))],
    );
    check_built("pi_record_ceiling", &replay, &expect, Knobs::default()).unwrap();
    // One byte more is refused before any receipt.
    let longer: String = format!("{text}a");
    let expect = case(
        "pi_record_ceiling_refused",
        0,
        vec![turn(&longer, plan_refused("invalid_param:prompt"))],
    );
    check_built(
        "pi_record_ceiling_refused",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
    // A record over 1 MiB.
    let mut run = prompt("Say READY.");
    run.extend(echo_steps("Say READY."));
    run.push(update(json!({"type": "text_delta", "contentIndex": 0,
        "delta": "x".repeat(1024 * 1024 + 1)})));
    run.extend(terminated());
    let (replay, mut expect) = protocol_case("pi_record_overflow", run, true);
    expect["turns"][0]["expect"]["error"] = json!("overflow");
    expect["turns"][0]["expect"]["exit"] = json!({"code": 143, "signal": null});
    check_built("pi_record_overflow", &replay, &expect, Knobs::default()).unwrap();
}

/// [`echo`], under a name that does not shadow a local.
fn echo_steps(text: &str) -> Vec<Value> {
    echo(text)
}

// ---------------------------------------------------------------------
// Steer (PI-8, packet §2.3).
// ---------------------------------------------------------------------

/// The declared partial semantics of a Pi steer (C2 §5's fixed string).
const STEER_SEMANTICS: &str = "queued_after_current_tool";

/// The prompt of a turn whose steer arrives during a tool.
const TOOL_PROMPT: &str = "Run sleep 30 with bash.";

/// VIA's steer line for `text`, its `id` captured as `name`.
fn expect_steer(text: &str, name: &str) -> Value {
    expect_id(json!({"type": "steer", "message": text}), name)
}

/// Pi's steering queue after a change (`queue_update`, E20): the whole
/// queue, steering entries `steering`, no follow-up.
fn queue(steering: &[&str]) -> Value {
    emit(&json!({"type": "queue_update", "steering": steering, "followUp": []}))
}

/// Pi queueing steer `name` of `text` (E20, E55): the queue update, then
/// the `queued` reply, which is not delivery.
fn queued(text: &str, name: &str) -> Vec<Value> {
    vec![
        queue(&[text]),
        emit_line(&reply(
            name,
            "steer",
            true,
            &json!({"disposition": "queued"}),
        )),
    ]
}

/// Pi injecting the queued steer `text` before its next model call (E20,
/// E55): the queue drops it, then its user message.
fn injected(text: &str) -> Vec<Value> {
    let user = json!({"role": "user", "content": [{"type": "text", "text": text}],
        "timestamp": 4});
    vec![
        queue(&[]),
        emit(&json!({"type": "message_start", "message": user})),
        emit(&json!({"type": "message_end", "message": user})),
    ]
}

/// One steer attempt of a turn: `text` once `after` was seen, answered
/// `result`.
fn steer_attempt(after: &str, text: &str, result: &str) -> Value {
    json!({"after": after, "text": text, "result": result})
}

/// `steer.delivered` with the route's partial semantics.
fn steer_delivered() -> Value {
    json!({"kind": "steer.delivered", "delivery": STEER_SEMANTICS})
}

/// A completed answer `text`, its settlement and EOF.
fn finish(text: &str) -> Vec<Value> {
    let done = assistant(
        json!([{"type": "text", "text": text}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut steps = answer(text, "stop", &canonical_usage());
    steps.extend(settle(&done));
    steps.push(eof());
    steps
}

/// A completed turn of `calls` canonical model calls ending in `text`,
/// with `delivered` steer reports.
fn completed_steered(text: &str, calls: u64, delivered: u64) -> Value {
    completed_steered_in(1, text, calls, delivered)
}

/// [`completed_steered`] on the launch whose identity confirmation is
/// generation `generation`.
fn completed_steered_in(generation: u64, text: &str, calls: u64, delivered: u64) -> Value {
    let mut wanted = completed(generation, text);
    wanted["usage"] = canonical_turn_usage(calls);
    // Whole dollars compare as JSON integers, as the terminal states them.
    wanted["terminal"]["cost"] = if calls.is_multiple_of(2) {
        json!({"usd": calls / 2, "scope": "turn", "provenance": "estimated"})
    } else {
        estimated(0.5 * f64::from(u32::try_from(calls).unwrap_or(u32::MAX)))
    };
    wanted["observation_counts"]["steer.delivered"] = json!(delivered);
    if delivered > 0 {
        if let Some(include) = wanted["observations_include"].as_array_mut() {
            include.push(steer_delivered());
        }
    } else {
        wanted["observations_exclude"] = json!(["steer.delivered"]);
    }
    wanted
}

/// Runs the one-turn steer case `name`: `steps` after the prompt (whose
/// text is `prompt`) and `attempts`, expecting `wanted`.
fn steer_case(
    name: &str,
    (prompt_text, steps): (&str, Vec<Value>),
    attempts: Vec<Value>,
    configure: impl FnOnce(&mut Value),
    wanted: Value,
) -> Result<Outcome, String> {
    let mut all = handshake(&State::default());
    all.extend(prompt(prompt_text));
    all.extend(steps);
    let replay = single(
        "synthetic (PI-8): steer into the running turn (E19-E22, E55)",
        argv(Argv::default()),
        all,
    );
    let mut turn = turn(prompt_text, wanted);
    turn["steer"] = Value::Array(attempts);
    configure(&mut turn);
    let expect = case(name, 1, vec![turn]);
    check_built(name, &replay, &expect, Knobs::default())
}

/// `pi_steer_delivered` (PI-8; E20, E55): a steer during a tool is written
/// as one `steer` command; Pi's `queued` reply is not delivery. It is
/// delivered when Pi's queue drops it and its user message follows,
/// before the next model call: `steer.delivered` then carries the partial
/// semantics, and the turn runs on to its natural end. A second steer of
/// the same text is written only after the first was delivered (one steer
/// in Pi's queue at a time, so a delivery names its own steer), and is
/// delivered at the next step; a steer naming the turn's own vendor turn
/// (the prompt's request ID) is accepted.
#[test]
fn pi_steer_delivered() {
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("STEER-ONE", "s1"));
    steps.extend(queued("STEER-ONE", "s1"));
    steps.extend(tool_end(false));
    steps.extend(injected("STEER-ONE"));
    steps.extend(finish("ok:STEER-ONE"));
    let mut wanted = completed_steered("ok:STEER-ONE", 2, 1);
    wanted["observations_order"] = json!([
        "session.vendor_identity_confirmed",
        "turn.accepted",
        steer_delivered(),
        "final_text",
    ]);
    steer_case(
        "pi_steer_delivered",
        (TOOL_PROMPT, steps),
        vec![steer_attempt("tool_started", "STEER-ONE", STEER_SEMANTICS)],
        |_| {},
        wanted,
    )
    .unwrap();

    // Two steers of one text: the second is written after the first's
    // user message (causal arrival), queued while the model streams, and
    // delivered as the run's next turn (E21).
    let done = |text: &str| {
        assistant(
            json!([{"type": "text", "text": text}]),
            "stop",
            &canonical_usage(),
            None,
        )
    };
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("AGAIN", "s1"));
    steps.extend(queued("AGAIN", "s1"));
    steps.extend(tool_end(false));
    steps.extend(injected("AGAIN"));
    steps.push(expect_steer("AGAIN", "s2"));
    steps.extend(queued("AGAIN", "s2"));
    steps.extend(answer("first", "stop", &canonical_usage()));
    steps.push(emit(
        &json!({"type": "turn_end", "message": done("first"), "toolResults": []}),
    ));
    steps.push(emit(&json!({"type": "turn_start"})));
    steps.extend(injected("AGAIN"));
    steps.extend(finish("second"));
    let mut second = steer_attempt("tool_started", "AGAIN", STEER_SEMANTICS);
    second["expected_vendor_turn"] = json!("via-1-prompt");
    steer_case(
        "pi_steer_delivered_twice",
        (TOOL_PROMPT, steps),
        vec![
            steer_attempt("tool_started", "AGAIN", STEER_SEMANTICS),
            second,
        ],
        |_| {},
        completed_steered("second", 3, 2),
    )
    .unwrap();
}

/// `pi_steer_races_the_end` (PI-8; E21): the orders of a steer and the
/// run's end. (1) Queued while the model streams its last answer, the
/// steer continues the run as a new turn and is delivered; the prompt's
/// echo of the same text, read while the steer waits in the queue, is
/// not its delivery. (2) Queued after the run's last turn ended, it is
/// never injected: the run settles with it queued, and it is
/// `not_delivered` (Pi had it; it was not applied, and it dies with the
/// per-turn process instead of leaking into a later run, E22). (3) A
/// steer after the turn ended is `no_active_turn`, and nothing is written.
#[test]
fn pi_steer_races_the_end() {
    // (1) The prompt and the steer share one text.
    let first = assistant(
        json!([{"type": "text", "text": "first"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut steps = vec![expect_steer("SAME", "s1")];
    steps.extend(queued("SAME", "s1"));
    steps.extend(echo("SAME"));
    steps.extend(answer("first", "stop", &canonical_usage()));
    steps.push(emit(
        &json!({"type": "turn_end", "message": first, "toolResults": []}),
    ));
    steps.push(emit(&json!({"type": "turn_start"})));
    steps.extend(injected("SAME"));
    steps.extend(finish("ok"));
    let mut wanted = completed_steered("ok", 2, 1);
    // An acknowledgement at the echo would come before any progress.
    wanted["observations_order"] = json!([
        "session.vendor_identity_confirmed",
        "turn.accepted",
        "progress",
        steer_delivered(),
    ]);
    steer_case(
        "pi_steer_during_last_answer",
        ("SAME", steps),
        vec![steer_attempt("accepted", "SAME", STEER_SEMANTICS)],
        |_| {},
        wanted,
    )
    .unwrap();

    // (2) and (3): the steer reaches Pi after the last turn's end. VIA
    // writes it at acceptance; the fake reads it once that turn ended.
    let done = assistant(
        json!([{"type": "text", "text": "READY"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let mut steps = handshake(&State::default());
    steps.extend(prompt("Say READY."));
    let started_at = steps.len();
    steps.extend(echo("Say READY."));
    steps.extend(answer("READY", "stop", &canonical_usage()));
    steps.push(emit(
        &json!({"type": "turn_end", "message": done, "toolResults": []}),
    ));
    let mut late = expect_steer("LATE", "s1");
    late["expect"]["after_emit"] = json!(started_at);
    steps.push(late);
    steps.extend(queued("LATE", "s1"));
    steps.push(emit(
        &json!({"type": "agent_end", "messages": [done], "willRetry": false}),
    ));
    steps.push(emit(&json!({"type": "agent_settled"})));
    steps.push(eof());
    let replay = single(
        "synthetic (PI-8): a steer queued after the run's last turn (E21, E22)",
        argv(Argv::default()),
        steps,
    );
    let mut turn = turn("Say READY.", completed_steered("READY", 1, 0));
    turn["steer"] = json!([
        steer_attempt("accepted", "LATE", "not_delivered"),
        steer_attempt("accepted", "AFTER", "no_active_turn"),
    ]);
    let expect = case("pi_steer_queued_at_settlement", 1, vec![turn]);
    check_built(
        "pi_steer_queued_at_settlement",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_steer_wrong_turn` (PI-8, C2 `SteerInput`): a steer naming another
/// vendor turn than the running one (the prompt's request ID) is
/// `turn_mismatch`, and nothing is written; the next steer, naming the
/// running turn, is delivered.
#[test]
fn pi_steer_wrong_turn() {
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("RIGHT", "s1"));
    steps.extend(queued("RIGHT", "s1"));
    steps.extend(tool_end(false));
    steps.extend(injected("RIGHT"));
    steps.extend(finish("ok:RIGHT"));
    let mut wrong = steer_attempt("tool_started", "WRONG", "turn_mismatch");
    wrong["expected_vendor_turn"] = json!("via-2-prompt");
    let mut right = steer_attempt("tool_started", "RIGHT", STEER_SEMANTICS);
    right["expected_vendor_turn"] = json!("via-1-prompt");
    steer_case(
        "pi_steer_wrong_turn",
        (TOOL_PROMPT, steps),
        vec![wrong, right],
        |_| {},
        completed_steered("ok:RIGHT", 2, 1),
    )
    .unwrap();
}

/// `pi_steer_turn_stopped` (PI-8; E19): a steer still queued when the turn
/// ends is answered with it. Cancelled during the tool, Pi dequeues the
/// steer as a user message on its way out, but the aborted model call
/// never answers it: that is not delivery, and the steer is
/// `not_delivered`. The wall ending the turn while the steer waits in the
/// queue answers it `not_delivered` too.
#[test]
fn pi_steer_turn_stopped() {
    let marker = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("This operation was aborted"),
    );
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("STEER-PENDING", "s1"));
    steps.extend(queued("STEER-PENDING", "s1"));
    steps.push(expect_id(json!({"type": "abort"}), "ab"));
    steps.extend(tool_end(true));
    steps.extend(injected("STEER-PENDING"));
    steps.push(message_end(&marker));
    steps.extend(settle(&marker));
    steps.push(abort_reply());
    steps.push(eof());
    let mut wanted = interrupted(true, "error");
    wanted["observations_exclude"] = json!(["final_text", "steer.delivered"]);
    steer_case(
        "pi_steer_cancelled",
        (TOOL_PROMPT, steps),
        vec![steer_attempt(
            "tool_started",
            "STEER-PENDING",
            "not_delivered",
        )],
        // Well after the steer, which goes out at the tool's start.
        |turn| turn["stop"] = json!({"kind": "interrupt", "at_ms": 1_500}),
        wanted,
    )
    .unwrap();

    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("STEER-WALL", "s1"));
    steps.extend(queued("STEER-WALL", "s1"));
    steps.extend(terminated());
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("deadline");
    wanted["exit"] = json!({"code": 143, "signal": null});
    wanted["observations_exclude"] = json!(["steer.delivered"]);
    unset(&mut wanted, "usage");
    steer_case(
        "pi_steer_wall",
        (TOOL_PROMPT, steps),
        vec![steer_attempt("tool_started", "STEER-WALL", "not_delivered")],
        |turn| turn["deadlines"] = json!({"wall_ms": 1_500, "idle_ms": 60_000}),
        wanted,
    )
    .unwrap();
}

/// `steer.delivered` of the steer of `token`.
fn delivered_token(token: u64) -> Value {
    json!({"kind": "steer.delivered", "delivery": STEER_SEMANTICS, "token": token})
}

/// The stdin pipe's one page: what VIA wrote while the fake does not read
/// stays in it, and a line that does not fit waits (the fake's `stdin`).
const PAGE: usize = 4096;

/// A dialog whose `id` is `escaped` control characters, which its
/// cancellation escapes to six bytes each (packet §6), and the expect of
/// that cancellation. Its line is `6 * escaped + 58` bytes.
fn wide_dialog(escaped: usize) -> (Value, Value) {
    let id = "\u{1}".repeat(escaped);
    (
        emit(
            &json!({"type": "extension_ui_request", "id": id, "method": "confirm",
            "title": "Allow tool?", "message": "Run bash?"}),
        ),
        expect_line(json!({"type": "extension_ui_response", "id": id, "cancelled": true})),
    )
}

/// `pi_steer_withdrawn_at_settlement` (review r1 #1; C2 §2 withdrawal): a
/// steer whose write has not started when the run settles is withdrawn,
/// and no byte of it reaches Pi after `agent_settled`. The fake reads
/// nothing after the prompt on a one-page pipe; a dialog's cancellation
/// fills the page but for 18 bytes, so the steer's line, written during
/// the tool, cannot start. The run settles: the steer is withdrawn and
/// answered `no_active_turn` (nothing written), stdin closes, and the fake,
/// reading again, finds the cancellation and then EOF, never a steer line.
/// The fake reads again only once the Adapter delivered `agent_settled`,
/// so Route has handled it (via-0zt): reading at once would make room for
/// the steer before Route knew the run settled.
#[test]
fn pi_steer_withdrawn_at_settlement() {
    let (dialog, declined) = wide_dialog(670);
    let mut steps = handshake(&State::default());
    steps.extend(prompt(TOOL_PROMPT));
    steps.extend(echo(TOOL_PROMPT));
    steps.push(dialog);
    steps.extend(tool_call(&canonical_usage()));
    // The steer is admitted at the tool's start; its line waits for room.
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let gate = steps.len();
    steps.extend(tool_end(false));
    steps.extend(finish("ok"));
    // `finish` seals with EOF; the fake reads again just before it, once
    // Route handled `agent_settled`.
    let eof = steps.pop().unwrap_or_else(eof);
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let settled = steps.len();
    steps.push(json!({"resume_input": {}}));
    steps.push(declined);
    steps.push(eof);
    let mut replay = single(
        "synthetic (via-1ca, review r1 #1): a steer line held across settlement",
        argv(Argv::default()),
        steps,
    );
    replay["stdin"] = json!({"pipe_bytes": PAGE, "pause_after_line": 4});
    let mut wanted = completed_steered("ok", 2, 0);
    wanted["observation_counts"]["vendor.request_declined"] = json!(1);
    let mut turn = turn(TOOL_PROMPT, wanted);
    turn["steer"] = json!([steer_attempt("tool_started", "WITHHELD", "no_active_turn")]);
    turn["gates"] = json!([
        {"step": gate, "expect": {"terminal": null}},
        {"step": settled, "delivered": emitted_before(&replay, settled), "expect": {}},
    ]);
    let expect = case("pi_steer_withdrawn_at_settlement", 1, vec![turn]);
    check_built(
        "pi_steer_withdrawn_at_settlement",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_steer_cut_at_the_abort` (review r1 #2): an injection is delivery
/// when Pi wrote it before VIA's abort, even if Route decodes it after the
/// cancel. Route is held in a dialog's cancellation, which does not fit
/// the fake's unread one-page pipe, while Pi's queue drop and user message
/// arrive (evidence before the cancel); the cancel comes, the fake reads
/// again, and Route then decodes the evidence: the steer is delivered and
/// the aborted run ends interrupted. With the same hold, an injection Pi
/// writes only after reading the abort (cancel before the evidence, E19)
/// is `not_delivered`.
#[test]
fn pi_steer_cut_at_the_abort() {
    let marker = assistant(
        json!([]),
        "error",
        &zero_usage(),
        Some("This operation was aborted"),
    );
    for (name, before) in [
        ("pi_steer_evidence_before_cancel", true),
        ("pi_steer_cancel_before_evidence", false),
    ] {
        // Its cancellation is past the page: Route waits in it.
        let (dialog, declined) = wide_dialog(1_000);
        let mut steps = handshake(&State::default());
        steps.extend(prompt(TOOL_PROMPT));
        steps.extend(echo(TOOL_PROMPT));
        steps.extend(tool_call(&canonical_usage()));
        steps.push(expect_steer("CUT", "s1"));
        steps.extend(queued("CUT", "s1"));
        steps.extend(tool_end(false));
        steps.push(dialog);
        if before {
            steps.extend(injected("CUT"));
        }
        // The cancel at 1.5 s comes while Route waits.
        steps.push(json!({"delay": {"ms": 2_500}}));
        steps.push(json!({"resume_input": {}}));
        steps.push(declined);
        steps.push(expect_id(json!({"type": "abort"}), "ab"));
        if !before {
            steps.extend(injected("CUT"));
        }
        steps.push(message_end(&marker));
        steps.extend(settle(&marker));
        steps.push(abort_reply());
        steps.push(eof());
        let mut replay = single(
            "synthetic (via-1ca, review r1 #2): an injection before and after the abort",
            argv(Argv::default()),
            steps,
        );
        // The fifth line, the steer, is the last read before the hold.
        replay["stdin"] = json!({"pipe_bytes": PAGE, "pause_after_line": 5});
        let mut wanted = interrupted(true, "error");
        let result = if before {
            wanted["observation_counts"]["steer.delivered"] = json!(1);
            STEER_SEMANTICS
        } else {
            wanted["observations_exclude"] = json!(["final_text", "steer.delivered"]);
            "not_delivered"
        };
        let mut turn = turn(TOOL_PROMPT, wanted);
        turn["steer"] = json!([steer_attempt("tool_started", "CUT", result)]);
        turn["stop"] = json!({"kind": "interrupt", "at_ms": 1_500});
        turn["deadlines"] = json!({"wall_ms": 60_000, "idle_ms": 60_000});
        let expect = case(name, 1, vec![turn]);
        check_built(name, &replay, &expect, Knobs::default()).unwrap();
    }
}

/// `pi_steer_overlapping_same_text` (review r1 #6): three steers of one
/// text are outstanding at once, each with its own token. Route writes
/// one at a time, each under its token's request ID, the next only once
/// Pi injected the one before; each injection is gated, and at each gate
/// exactly the steers injected so far have their `steer.delivered`, by
/// token. The run settles with the third queued: its caller learns
/// `not_delivered`. With all three outstanding when the run settles
/// before any injection, the first (written) is `not_delivered` and the
/// two never written are `no_active_turn`.
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 row: overlapping steers and the settling case side by side"
)]
fn pi_steer_overlapping_same_text() {
    let streamed = |text: &str| {
        let done = assistant(
            json!([{"type": "text", "text": text}]),
            "stop",
            &canonical_usage(),
            None,
        );
        let mut steps = answer(text, "stop", &canonical_usage());
        steps.push(emit(
            &json!({"type": "turn_end", "message": done, "toolResults": []}),
        ));
        steps.push(emit(&json!({"type": "turn_start"})));
        steps
    };
    let steer_of = |token: u64| {
        let mut step = expect_steer("SAME", &format!("s{token}"));
        step["expect"]["line"]["id"] = json!(format!("via-1-steer-{token}"));
        step
    };
    let overlapping = |results: [&str; 3]| {
        let attempts: Vec<Value> = results
            .iter()
            .enumerate()
            .map(|(index, result)| {
                let mut attempt = steer_attempt("tool_started", "SAME", result);
                attempt["overlap"] = json!(index > 0);
                attempt
            })
            .collect();
        Value::Array(attempts)
    };
    let mut steps = handshake(&State::default());
    steps.extend(prompt("SAME"));
    steps.extend(echo("SAME"));
    steps.extend(tool_call(&canonical_usage()));
    steps.push(steer_of(1));
    steps.extend(queued("SAME", "s1"));
    steps.extend(tool_end(false));
    steps.extend(injected("SAME"));
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let first = steps.len();
    steps.push(steer_of(2));
    steps.extend(queued("SAME", "s2"));
    steps.extend(streamed("one"));
    steps.extend(injected("SAME"));
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let second = steps.len();
    steps.push(steer_of(3));
    steps.extend(queued("SAME", "s3"));
    steps.extend(finish("two"));
    let replay = single(
        "synthetic (via-1ca, review r1 #6): overlapping steers of one text",
        argv(Argv::default()),
        steps,
    );
    let mut wanted = completed_steered("two", 3, 2);
    wanted["observations_order"] = json!([
        "session.vendor_identity_confirmed",
        "turn.accepted",
        delivered_token(1),
        delivered_token(2),
        "final_text",
    ]);
    let mut overlapped = turn("SAME", wanted);
    overlapped["steer"] = overlapping([STEER_SEMANTICS, STEER_SEMANTICS, "not_delivered"]);
    overlapped["gates"] = json!([
        {"step": first, "expect": {"terminal": null,
            "observations_include": [delivered_token(1)],
            "observations_exclude": [delivered_token(2), delivered_token(3)]}},
        {"step": second, "expect": {"terminal": null,
            "observations_include": [delivered_token(1), delivered_token(2)],
            "observations_exclude": [delivered_token(3)]}},
    ]);
    let expect = case("pi_steer_overlapping_same_text", 1, vec![overlapped]);
    check_built(
        "pi_steer_overlapping_same_text",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();

    // All three wait when the run settles.
    let mut steps = handshake(&State::default());
    steps.extend(prompt(TOOL_PROMPT));
    steps.extend(echo(TOOL_PROMPT));
    steps.extend(tool_call(&canonical_usage()));
    steps.push(steer_of(1));
    steps.extend(queued("SAME", "s1"));
    steps.extend(tool_end(false));
    steps.extend(finish("ok"));
    let replay = single(
        "synthetic (via-1ca, review r1 #6): the run settles with three steers waiting",
        argv(Argv::default()),
        steps,
    );
    let mut settling = turn(TOOL_PROMPT, completed_steered("ok", 2, 0));
    settling["steer"] = overlapping(["not_delivered", "no_active_turn", "no_active_turn"]);
    let expect = case("pi_steer_settles_with_callers_waiting", 1, vec![settling]);
    check_built(
        "pi_steer_settles_with_callers_waiting",
        &replay,
        &expect,
        Knobs::default(),
    )
    .unwrap();
}

/// `pi_steer_refusals` (review r1 #3, #5): nothing applied, nothing left
/// open. A steer Pi would expand (`/skill:`, Pi's RPC docs) is
/// `not_steerable` with nothing written. A steer Pi lists as other text
/// (it changed the input) is `not_delivered` once Pi took it out of the
/// queue, and the next steer goes on. A steer Pi refuses (`success:
/// false`, so it never queued it) is `not_steerable`. After each, an
/// ordinary steer is delivered.
#[test]
fn pi_steer_refusals() {
    let first = assistant(
        json!([{"type": "text", "text": "first"}]),
        "stop",
        &canonical_usage(),
        None,
    );
    let next_turn = |steps: &mut Vec<Value>| {
        steps.extend(answer("first", "stop", &canonical_usage()));
        steps.push(emit(
            &json!({"type": "turn_end", "message": first, "toolResults": []}),
        ));
        steps.push(emit(&json!({"type": "turn_start"})));
    };
    // Expanded: refused before anything is written.
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("PLAIN", "s2"));
    steps.extend(queued("PLAIN", "s2"));
    steps.extend(tool_end(false));
    steps.extend(injected("PLAIN"));
    steps.extend(finish("ok"));
    steer_case(
        "pi_steer_expanded_refused",
        (TOOL_PROMPT, steps),
        vec![
            steer_attempt("tool_started", "/skill:review the docs", "not_steerable"),
            steer_attempt("tool_started", "PLAIN", STEER_SEMANTICS),
        ],
        |_| {},
        completed_steered("ok", 2, 1),
    )
    .unwrap();

    // Changed by Pi: undelivered once dequeued, and the lane goes on.
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("ONE", "s1"));
    steps.push(queue(&["ONE, as Pi rewrote it"]));
    steps.push(emit_line(&reply(
        "s1",
        "steer",
        true,
        &json!({"disposition": "queued"}),
    )));
    steps.extend(tool_end(false));
    let mut changed = injected("ONE, as Pi rewrote it");
    let dequeued = changed.remove(0);
    steps.push(dequeued);
    // `steer_case` puts the handshake and the prompt first.
    let dropped = handshake(&State::default()).len() + prompt(TOOL_PROMPT).len() + steps.len();
    steps.extend(changed);
    let mut second = expect_steer("TWO", "s2");
    second["expect"]["after_emit"] = json!(dropped);
    steps.push(second);
    steps.extend(queued("TWO", "s2"));
    next_turn(&mut steps);
    steps.extend(injected("TWO"));
    steps.extend(finish("ok"));
    steer_case(
        "pi_steer_changed_by_pi",
        (TOOL_PROMPT, steps),
        vec![
            steer_attempt("tool_started", "ONE", "not_delivered"),
            steer_attempt("tool_started", "TWO", STEER_SEMANTICS),
        ],
        |_| {},
        completed_steered("ok", 3, 1),
    )
    .unwrap();

    // Refused by Pi: never queued, nothing applied.
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("NOPE", "s1"));
    steps.push(emit_line(&reply(
        "s1",
        "steer",
        false,
        &json!("Agent is not processing"),
    )));
    steps.push(expect_steer("YES", "s2"));
    steps.extend(queued("YES", "s2"));
    steps.extend(tool_end(false));
    steps.extend(injected("YES"));
    steps.extend(finish("ok"));
    steer_case(
        "pi_steer_refused_by_pi",
        (TOOL_PROMPT, steps),
        vec![
            steer_attempt("tool_started", "NOPE", "not_steerable"),
            steer_attempt("tool_started", "YES", STEER_SEMANTICS),
        ],
        |_| {},
        completed_steered("ok", 2, 1),
    )
    .unwrap();
}

/// `pi_steer_lifecycle` (review r1 #7): a steer Pi holds in its queue when
/// the turn ends some other way is answered with the turn. The daemon
/// force stops the group (`not_delivered`: Pi had it). Pi exits on its
/// own (`not_delivered`). Core's consumer stalls past the bound while the
/// steer is queued: the stall's abort is VIA's, so Pi's dequeue after it
/// is not delivery (`not_delivered`); an injection before the session
/// channel filled is delivered with its report; one Route decoded once
/// the channel was full, before the stall, is delivered but its report
/// never reaches Core (`not_recorded`).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one packet §8 row: force, exit and stall variants side by side"
)]
fn pi_steer_lifecycle() {
    // The daemon force.
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("HELD", "s1"));
    steps.extend(queued("HELD", "s1"));
    steps.push(json!({"await_signal": {"signal": "SIGTERM"}}));
    steps.push(json!({"exit": {"code": 143, "stderr": ""}}));
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("force_stop");
    wanted["exit"] = json!({"code": 143, "signal": null});
    wanted["observations_exclude"] = json!(["steer.delivered"]);
    unset(&mut wanted, "usage");
    let mut all = handshake(&State::default());
    all.extend(prompt(TOOL_PROMPT));
    all.extend(steps);
    // The `await_signal` step, 1-based.
    let gate = all.len() - 1;
    let replay = single(
        "synthetic (via-1ca, review r1 #7): the daemon force with a steer queued",
        argv(Argv::default()),
        all,
    );
    let mut turn_forced = turn(TOOL_PROMPT, wanted);
    turn_forced["steer"] = json!([steer_attempt("tool_started", "HELD", "not_delivered")]);
    let expect = case("pi_steer_forced", 1, vec![turn_forced]);
    let knobs = Knobs {
        force_on: Some(Box::leak(format!("at {gate} launch 1").into_boxed_str())),
        ..Knobs::default()
    };
    check_built("pi_steer_forced", &replay, &expect, knobs).unwrap();

    // Pi exits on its own.
    let mut steps = echo(TOOL_PROMPT);
    steps.extend(tool_call(&canonical_usage()));
    steps.push(expect_steer("HELD", "s1"));
    steps.extend(queued("HELD", "s1"));
    steps.push(json!({"exit": {"code": 1, "stderr": ""}}));
    let mut wanted = completed(1, "");
    wanted["terminal"] = Value::Null;
    wanted["final_text"] = Value::Null;
    wanted["error"] = json!("process_exit");
    wanted["exit"] = json!({"code": 1, "signal": null});
    wanted["observations_exclude"] = json!(["steer.delivered"]);
    unset(&mut wanted, "usage");
    steer_case(
        "pi_steer_process_exit",
        (TOOL_PROMPT, steps),
        vec![steer_attempt("tool_started", "HELD", "not_delivered")],
        |_| {},
        wanted,
    )
    .unwrap();

    // The observation stall: the injection after the stall's abort; before
    // the session channel filled (its report is on it); and after the
    // channel filled, before the stall (its report never is).
    for (name, injection, result) in [
        (
            "pi_steer_stall_after",
            Injection::AfterAbort,
            "not_delivered",
        ),
        (
            "pi_steer_stall_recorded",
            Injection::BeforeFull,
            STEER_SEMANTICS,
        ),
        (
            "pi_steer_stall_unrecorded",
            Injection::WhenFull,
            "not_recorded",
        ),
    ] {
        let mut steps = handshake(&State::default());
        steps.extend(prompt(TOOL_PROMPT));
        steps.extend(echo(TOOL_PROMPT));
        steps.extend(tool_call(&canonical_usage()));
        // Core takes nothing: the steer goes in at this gate's progress.
        steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
        let gate = steps.len();
        steps.push(expect_steer("HELD", "s1"));
        steps.extend(queued("HELD", "s1"));
        steps.extend(tool_end(false));
        if injection == Injection::BeforeFull {
            steps.extend(injected("HELD"));
        }
        let pending = assistant(json!([]), "pending", &zero_usage(), None);
        steps.push(emit(&json!({"type": "message_start", "message": pending})));
        steps.push(update(json!({"type": "text_start", "contentIndex": 0})));
        for _ in 0..SATURATING {
            steps.push(update(
                json!({"type": "text_delta", "contentIndex": 0, "delta": "."}),
            ));
        }
        if injection == Injection::WhenFull {
            // The streamed answer ends and the steer opens the next turn
            // (E21); Route decodes it while the channel is full.
            let done = assistant(
                json!([{"type": "text", "text": "."}]),
                "stop",
                &canonical_usage(),
                None,
            );
            steps.push(message_end(&done));
            steps.push(emit(
                &json!({"type": "turn_end", "message": done, "toolResults": []}),
            ));
            steps.push(emit(&json!({"type": "turn_start"})));
            steps.extend(injected("HELD"));
        }
        steps.push(expect_id(json!({"type": "abort"}), "ab"));
        if injection == Injection::AfterAbort {
            steps.extend(injected("HELD"));
        }
        steps.extend(terminated());
        let replay = single(
            "synthetic (via-1ca, review r1 #7): the observation stall with a steer queued",
            argv(Argv::default()),
            steps,
        );
        let mut wanted = completed(1, "");
        wanted["terminal"] = Value::Null;
        wanted["usage"] = null_usage();
        wanted["error"] = json!("overflow");
        wanted["final_text"] = Value::Null;
        wanted["exit"] = json!({"code": 143, "signal": null});
        if injection == Injection::BeforeFull {
            wanted["observation_counts"]["steer.delivered"] = json!(1);
        } else {
            wanted["observations_exclude"] = json!(["steer.delivered"]);
        }
        let mut stalled = turn(TOOL_PROMPT, wanted);
        stalled["deadlines"] = json!({"wall_ms": 60_000, "idle_ms": 60_000});
        // Core holds, so the steer goes in once Route read every message
        // before the gate: Route is then steerable, however loaded.
        let mut held = steer_attempt(&format!("progress:at {gate} launch 1"), "HELD", result);
        held["decoded"] = json!(emitted_before(&replay, gate));
        stalled["steer"] = json!([held]);
        stalled["gates"] = json!([{"step": gate, "expect": {"terminal": null}}]);
        let mut expect = case(name, 1, vec![stalled]);
        expect["sessions"]["main"]["health"] =
            json!({"state": "failed", "first_cause": "overflow"});
        let knobs = Knobs {
            hold_for: Some(std::time::Duration::from_secs(12)),
            ..Knobs::default()
        };
        check_built(name, &replay, &expect, knobs).unwrap();
    }
}

/// The run's messages `replay`'s steps before step `step` (from 1) emit:
/// what Route's decode watermark reaches once it read them, which does
/// not count the handshake's replies.
fn emitted_before(replay: &Value, step: usize) -> usize {
    let emits = |steps: &[Value]| {
        steps
            .iter()
            .filter(|step| step.get("emit").is_some())
            .count()
    };
    let steps = replay["steps"].as_array().map_or(&[][..], Vec::as_slice);
    emits(&steps[..step - 1]) - emits(&handshake(&State::default()))
}

/// Where a stalled run's injection of the queued steer falls.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Injection {
    /// After the stall's abort (E19).
    AfterAbort,
    /// Before the session channel filled.
    BeforeFull,
    /// After the channel filled, before the stall.
    WhenFull,
}

/// `pi_steer_dropped_turn` (review r2 #1, #7; C2 §2: `run_turn`'s drop
/// withdraws an unstarted steer write at once). The fake reads nothing
/// after the prompt on a one-page pipe; a dialog's cancellation fills the
/// page but for 18 bytes, the steer, written during the tool, waits
/// before its first byte, and a second dialog's cancellation queues
/// behind it, holding Route. `run_turn` is dropped there. The steer's
/// future, held by the harness, is polled at once, before anything yields
/// (review r3 #7): the drop itself withdrew the write, so it answers
/// `no_active_turn` (without the owner's withdrawal it would answer
/// `not_delivered`, Route not having run). The fake then reads on: the two
/// cancellations, then the stall's abort, never the steer.
#[test]
fn pi_steer_dropped_turn() {
    let (dialog, declined) = wide_dialog(670);
    let mut steps = handshake(&State::default());
    steps.extend(prompt(TOOL_PROMPT));
    steps.extend(echo(TOOL_PROMPT));
    steps.push(dialog.clone());
    steps.extend(tool_call(&canonical_usage()));
    // Room for the steer's attempt at the tool's start, before Route waits.
    steps.push(json!({"delay": {"ms": 500}}));
    steps.push(dialog);
    // Room for Route to queue the second cancellation before the drop:
    // nothing it reports marks that, and the drop's abort queued first
    // would come before it.
    steps.push(json!({"delay": {"ms": 500}}));
    steps.push(json!({"await_signal": {"signal": "SIGUSR1"}}));
    let gate = steps.len();
    steps.push(json!({"resume_input": {}}));
    steps.push(declined.clone());
    steps.push(declined);
    steps.push(expect_id(json!({"type": "abort"}), "ab"));
    // The stall's force close.
    steps.push(json!({"await_signal": {"signal": "SIGTERM"}}));
    let term = steps.len();
    let mut replay = single(
        "synthetic (via-1ca, review r2 #1): run_turn dropped while a steer waits",
        argv(Argv::default()),
        steps,
    );
    replay["stdin"] = json!({"pipe_bytes": PAGE, "pause_after_line": 4});
    let mut wanted = completed(1, "");
    for field in [
        "terminal",
        "usage",
        "final_text",
        "cleanup",
        "error",
        "exit",
    ] {
        wanted[field] = Value::Null;
    }
    // The dropped turn's process is still being closed.
    unset(&mut wanted, "group_absent");
    wanted["observations_exclude"] = json!(["final_text", "steer.delivered"]);
    let turn = turn(TOOL_PROMPT, wanted);
    let mut expect = case("pi_steer_dropped_turn", 1, vec![turn]);
    expect["sessions"]["main"]["health"] =
        json!({"state": "failed", "first_cause": "turn_abandoned"});
    let leak = |line: String| -> &'static str { Box::leak(line.into_boxed_str()) };
    let knobs = Knobs {
        abandon_at: Some(Box::leak(Box::new(Abandon {
            at: leak(format!("at {gate} launch 1")),
            until: leak(format!("at {term} launch 1")),
            // Lines 5 to 7 are the two cancellations and the abort.
            never: "read 8 launch 1",
            steer: "DROPPED",
            answer: "no_active_turn",
        }))),
        ..Knobs::default()
    };
    check_built("pi_steer_dropped_turn", &replay, &expect, knobs).unwrap();
}

/// `pi_steer_resumed` (review r1 #7, r2 #7): a resumed session's next turn
/// runs on a new Pi process, and its steer is that turn's. A steer
/// selected for the first turn that reaches the driver while the second
/// runs (a queued successor) is `turn_mismatch`, and so is one naming the
/// first turn's vendor turn: nothing of either is written. One naming its
/// own is written under the turn's request ID and delivered.
#[test]
fn pi_steer_resumed() {
    let first = lifetime(
        argv(Argv::default()),
        completed_steps(&State::default(), "One.", "READY"),
    );
    let mut steps = handshake(&State::default());
    steps.extend(prompt(TOOL_PROMPT));
    steps.extend(echo(TOOL_PROMPT));
    steps.extend(tool_call(&canonical_usage()));
    let mut steer = expect_steer("NEXT", "s1");
    steer["expect"]["line"]["id"] = json!("via-2-steer-3");
    steps.push(steer);
    steps.extend(queued("NEXT", "s1"));
    steps.extend(tool_end(false));
    steps.extend(injected("NEXT"));
    steps.extend(finish("ok"));
    let second = lifetime(
        argv(Argv {
            resume: true,
            ..Argv::default()
        }),
        steps,
    );
    let replay = lifetimes(
        "synthetic (via-1ca, review r1 #7): a steer in a resumed session's turn",
        vec![first, second],
    );
    // Selected for turn 1, it reaches the driver while turn 2 runs (the
    // queued successor, C2 `SteerInput.turn`): refused, never written.
    let mut old = steer_attempt("tool_started", "OLD", "turn_mismatch");
    old["turn"] = json!(1);
    let mut stale = steer_attempt("tool_started", "STALE", "turn_mismatch");
    stale["expected_vendor_turn"] = json!("via-1-prompt");
    let mut own = steer_attempt("tool_started", "NEXT", STEER_SEMANTICS);
    own["expected_vendor_turn"] = json!("via-2-prompt");
    let mut resumed = turn(TOOL_PROMPT, completed_steered_in(2, "ok", 2, 1));
    resumed["steer"] = json!([old, stale, own]);
    let expect = case(
        "pi_steer_resumed",
        2,
        vec![turn("One.", completed(1, "READY")), resumed],
    );
    check_built("pi_steer_resumed", &replay, &expect, Knobs::default()).unwrap();
}

// ---------------------------------------------------------------------
// The fixture files.
// ---------------------------------------------------------------------

/// The fixtures on disk: the canonical shapes the named tests load.
const FIXTURES: [&str; 4] = [
    "pi_abort",
    "pi_acceptance",
    "pi_identity_continuation",
    "pi_plan_pure",
];

/// Every expectation file is a listed fixture with its replay, names this
/// harness, validates against the unified schema and gates only
/// `await_signal` steps of its replay.
#[test]
fn conformance_pi_fixture_files_match() {
    let dir = fixtures();
    assert_eq!(conformance_expect::case_names(&dir).unwrap(), FIXTURES);
    for name in FIXTURES {
        let (replay, expect) = fixture(name).unwrap();
        assert_eq!(expect["harness"], "pi", "{name}: harness");
        conformance_expect::validate(&expect).unwrap_or_else(|e| panic!("{name}: {e}"));
        conformance_expect::gates_resolve(&expect, &replay)
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        conformance_expect::check(&expect, &conformance_expect::ideal(&expect))
            .unwrap_or_else(|e| panic!("{name}: ideal outcome refused:\n{e}"));
    }
}

/// The shared replay-exit check accepts each Pi fixture's own end.
#[test]
fn conformance_pi_replay_exit_is_judged() {
    let checked = conformance_expect::replay_exit_self_check(&fixtures()).unwrap();
    assert!(checked > 0, "no replay lifetimes checked");
}
