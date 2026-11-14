//! The tools of spec `docs/specs/mcp.md` §3: the reads (M1) and the
//! mutations (M2): their listing, the parsing of their arguments into
//! typed calls, and each call's answer deadline D (§2.2).
//!
//! Descriptions are interface documentation (owner question Q2): what a
//! tool does and returns, never when or whether to delegate.

use std::time::Duration;

use serde_json::{Map, Value, json};

/// The answer bound of a call that is not a blocking read (§2.2).
pub(super) const PLAIN_BOUND: Duration = Duration::from_secs(30);

/// The longest `key` (§3): C1's 64, less the two of `send`'s suffixes.
const KEY_MAX: usize = 62;

/// The largest `deadline_ms` and `force_after_ms` a tool takes.
const GRACE_MAX_MS: u64 = 600_000;

/// The largest prompt: C1's request bound (C1 §1).
const PROMPT_MAX: usize = 1024 * 1024;

/// The per-turn parameters, in the order a refusal names the first
/// (§3.3).
const PER_TURN: [&str; 6] = [
    "effort",
    "bound",
    "output_schema",
    "wall_ms",
    "idle_ms",
    "max_steps",
];

/// The largest `timeout_ms` and `wait_ms` a tool takes (§3.4, §3.6, §3.7).
const WAIT_MAX_MS: u64 = 600_000;

/// `wait`'s `timeout_ms` when absent (§3.4).
const WAIT_DEFAULT_MS: u64 = 30_000;

/// `result`'s `max_text_bytes`: default and largest (§3.5).
const TEXT_DEFAULT: u64 = 32_768;
const TEXT_MAX: u64 = 262_144;

/// A canonical id: its prefix and 12 lowercase Crockford digits (C1 §2).
const ID_DIGITS: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// A session, a root or a turn address, as a tool argument names it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Target {
    Root(String),
    Session(String),
    /// `s_…/N`: the session and the turn number.
    Turn(String, u32),
}

impl Target {
    /// The session a session or turn target names.
    pub(super) fn session(&self) -> Option<&str> {
        match self {
            Self::Root(_) => None,
            Self::Session(session) | Self::Turn(session, _) => Some(session),
        }
    }

    /// The target as C1 writes it: the id, or `s_…/N`.
    pub(super) fn address(&self) -> String {
        match self {
            Self::Root(id) | Self::Session(id) => id.clone(),
            Self::Turn(session, turn) => format!("{session}/{turn}"),
        }
    }
}

/// Whether `text` is `prefix` and 12 id digits.
fn canonical(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix)
        .is_some_and(|rest| rest.len() == 12 && rest.bytes().all(|byte| ID_DIGITS.contains(&byte)))
}

/// Parses a root id, a session id or a turn address.
pub(super) fn parse_target(text: &str) -> Option<Target> {
    if canonical(text, "r_") {
        return Some(Target::Root(text.to_owned()));
    }
    if canonical(text, "s_") {
        return Some(Target::Session(text.to_owned()));
    }
    let (session, turn) = text.split_once('/')?;
    let number = turn
        .parse::<u32>()
        .ok()
        .filter(|number| *number > 0 && !turn.starts_with(['0', '+']))?;
    canonical(session, "s_").then(|| Target::Turn(session.to_owned(), number))
}

/// One parsed tool call.
#[derive(Clone, Debug)]
pub(super) enum Tool {
    Capabilities {
        harness: Option<String>,
    },
    Status {
        target: Option<Target>,
    },
    Children {
        target: Option<Target>,
        state: Option<String>,
        label: Option<String>,
        limit: Option<u64>,
        cursor: Option<String>,
    },
    Wait {
        target: Target,
        tree: bool,
        timeout_ms: u64,
    },
    Result {
        turn: Target,
        max_text_bytes: u64,
    },
    Mailbox {
        after: Option<u64>,
        limit: Option<u64>,
        wait_ms: u64,
        ack_through: Option<u64>,
    },
    Events {
        target: Target,
        after: Option<u64>,
        limit: Option<u64>,
        types: Option<Vec<String>>,
        wait_ms: u64,
    },
    /// §3.2: `spawn` under the node. `spawn` holds the given parameters
    /// in C1's form; the server adds the parent, the handles and the key.
    Delegate {
        key: String,
        spawn: Map<String, Value>,
    },
    /// §3.3.
    Send(SendCall),
    /// §3.8: a plain cancel of a turn address, or with `tree` of a node
    /// and then with `key`.
    Cancel(CancelCall),
    /// §3.8: a plain close, or with `tree` (and then `key`) a subtree's.
    Close(CloseCall),
}

/// `send`'s arguments; `turn` holds the given per-turn parameters in C1's
/// form (`queue` only).
#[derive(Clone, Debug)]
pub(super) struct SendCall {
    pub(super) key: String,
    pub(super) session: Target,
    pub(super) prompt: String,
    pub(super) mode: Mode,
    pub(super) expect_turn: Option<u64>,
    pub(super) turn: Map<String, Value>,
}

/// `cancel`'s arguments.
#[derive(Clone, Debug)]
pub(super) struct CancelCall {
    pub(super) target: Target,
    pub(super) tree: bool,
    pub(super) key: Option<String>,
    pub(super) force_after_ms: Option<u64>,
    pub(super) wait: bool,
}

/// `close`'s arguments.
#[derive(Clone, Debug)]
pub(super) struct CloseCall {
    pub(super) session: Target,
    pub(super) tree: bool,
    pub(super) key: Option<String>,
    pub(super) mode: Option<String>,
    pub(super) deadline_ms: Option<u64>,
}

/// How `send` delivers its prompt (§3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    /// A queued turn (`resume`).
    Queue,
    /// Input into the running turn (`steer`).
    Steer,
    /// The keyed steer, then on a refusal that delivered nothing the keyed
    /// resume.
    Auto,
}

impl Tool {
    /// The tool's name, for logs.
    pub(super) fn name(&self) -> &'static str {
        match self {
            Self::Capabilities { .. } => "capabilities",
            Self::Status { .. } => "status",
            Self::Children { .. } => "children",
            Self::Wait { .. } => "wait",
            Self::Result { .. } => "result",
            Self::Mailbox { .. } => "mailbox",
            Self::Events { .. } => "events",
            Self::Delegate { .. } => "delegate",
            Self::Send(_) => "send",
            Self::Cancel(_) => "cancel",
            Self::Close(_) => "close",
        }
    }

    /// The answer bound from admission (§2.2): a blocking read's own
    /// bound, an acknowledging `mailbox`'s `max(wait_ms, 30 s)` (§3.6);
    /// `close`, and a `cancel` with `wait`, the request's own deadline or
    /// grace (C1's default when absent) plus 30 s; else 30 s.
    pub(super) fn bound(&self) -> Duration {
        let millis = Duration::from_millis;
        match self {
            Self::Close(close) => {
                millis(
                    close
                        .deadline_ms
                        .unwrap_or(via_core::DEFAULT_CLOSE_DEADLINE_MS),
                ) + PLAIN_BOUND
            }
            Self::Cancel(cancel) if cancel.wait => {
                millis(
                    cancel
                        .force_after_ms
                        .unwrap_or(via_core::DEFAULT_FORCE_AFTER_MS),
                ) + PLAIN_BOUND
            }
            Self::Wait { timeout_ms, .. } => millis(*timeout_ms),
            Self::Mailbox {
                wait_ms,
                ack_through,
                ..
            } => match (*wait_ms, ack_through) {
                (0, _) => PLAIN_BOUND,
                (wait, None) => millis(wait),
                (wait, Some(_)) => millis(wait).max(PLAIN_BOUND),
            },
            Self::Events { wait_ms, .. } if *wait_ms > 0 => millis(*wait_ms),
            Self::Capabilities { .. }
            | Self::Status { .. }
            | Self::Children { .. }
            | Self::Result { .. }
            | Self::Events { .. }
            | Self::Delegate { .. }
            | Self::Send(_)
            | Self::Cancel(_) => PLAIN_BOUND,
        }
    }
}

/// An argument that fails the tool's schema or §3's rules: the tool error
/// `invalid_params` naming `field` (§4.2).
#[derive(Debug)]
pub(super) struct Invalid {
    pub(super) field: String,
    pub(super) message: String,
}

fn invalid(field: &str, message: impl Into<String>) -> Invalid {
    Invalid {
        field: field.to_owned(),
        message: message.into(),
    }
}

/// A tool's arguments, checked member by member against its schema.
struct Args<'a>(&'a Map<String, Value>);

impl<'a> Args<'a> {
    /// Refuses the first member the schema does not list
    /// (`additionalProperties: false`).
    fn new(arguments: &'a Map<String, Value>, allowed: &[&str]) -> Result<Self, Invalid> {
        if let Some(name) = arguments
            .keys()
            .find(|name| !allowed.contains(&name.as_str()))
        {
            return Err(invalid(name, format!("unknown argument {name}")));
        }
        Ok(Self(arguments))
    }

    fn string(&self, name: &str, max: usize) -> Result<Option<String>, Invalid> {
        self.text(name, 1, max)
    }

    /// A string of `min` to `max` bytes.
    fn text(&self, name: &str, min: usize, max: usize) -> Result<Option<String>, Invalid> {
        match self.0.get(name) {
            None => Ok(None),
            Some(Value::String(text)) if (min..=max).contains(&text.len()) => {
                Ok(Some(text.clone()))
            }
            Some(_) => Err(invalid(
                name,
                format!("{name} must be a string of {min} to {max} bytes"),
            )),
        }
    }

    fn uint(&self, name: &str, min: u64, max: u64) -> Result<Option<u64>, Invalid> {
        match self.0.get(name) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .filter(|number| (min..=max).contains(number))
                .map(Some)
                .ok_or_else(|| {
                    invalid(
                        name,
                        format!("{name} must be an integer from {min} to {max}"),
                    )
                }),
        }
    }

    fn boolean(&self, name: &str) -> Result<Option<bool>, Invalid> {
        match self.0.get(name) {
            None => Ok(None),
            Some(Value::Bool(value)) => Ok(Some(*value)),
            Some(_) => Err(invalid(name, format!("{name} must be a boolean"))),
        }
    }

    fn target(&self, name: &str) -> Result<Option<Target>, Invalid> {
        match self.0.get(name) {
            None => Ok(None),
            Some(Value::String(text)) => parse_target(text).map(Some).ok_or_else(|| {
                invalid(
                    name,
                    format!("{name} must be a root id, a session id or a turn address"),
                )
            }),
            Some(_) => Err(invalid(name, format!("{name} must be a string"))),
        }
    }

    fn required_target(&self, name: &str) -> Result<Target, Invalid> {
        self.target(name)?
            .ok_or_else(|| invalid(name, format!("{name} is required")))
    }

    fn present(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    fn required_text(&self, name: &str, min: usize, max: usize) -> Result<String, Invalid> {
        self.text(name, min, max)?
            .ok_or_else(|| invalid(name, format!("{name} is required")))
    }

    /// `key` (§3): 1 to 62 printable ASCII characters.
    fn key(&self) -> Result<Option<String>, Invalid> {
        match self.0.get("key") {
            None => Ok(None),
            Some(Value::String(key))
                if (1..=KEY_MAX).contains(&key.len())
                    && key.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) =>
            {
                Ok(Some(key.clone()))
            }
            Some(_) => Err(invalid(
                "key",
                format!("key must be 1 to {KEY_MAX} printable ASCII characters, no spaces"),
            )),
        }
    }

    fn required_key(&self) -> Result<String, Invalid> {
        self.key()?.ok_or_else(|| invalid("key", "key is required"))
    }

    /// The per-turn parameters given (§3.3), in C1's form: `wall_ms` and
    /// `idle_ms` as `deadlines`.
    fn per_turn(&self) -> Result<Map<String, Value>, Invalid> {
        let mut turn = Map::new();
        if let Some(effort) = self.string("effort", 64)? {
            turn.insert("effort".to_owned(), json!(effort));
        }
        if let Some(bound) = self.0.get("bound") {
            turn.insert("bound".to_owned(), checked_bound(bound)?);
        }
        match self.0.get("output_schema") {
            None => {}
            Some(schema @ (Value::Object(_) | Value::Null)) => {
                turn.insert("output_schema".to_owned(), schema.clone());
            }
            Some(_) => {
                return Err(invalid(
                    "output_schema",
                    "output_schema must be a JSON Schema object or null",
                ));
            }
        }
        let mut deadlines = Map::new();
        for name in ["wall_ms", "idle_ms"] {
            if let Some(ms) = self.uint(name, 1, i64::MAX.unsigned_abs())? {
                deadlines.insert(name.to_owned(), json!(ms));
            }
        }
        if !deadlines.is_empty() {
            turn.insert("deadlines".to_owned(), Value::Object(deadlines));
        }
        if let Some(steps) = self.uint("max_steps", 1, i64::MAX.unsigned_abs())? {
            turn.insert("max_steps".to_owned(), json!(steps));
        }
        Ok(turn)
    }

    fn strings(&self, name: &str) -> Result<Option<Vec<String>>, Invalid> {
        match self.0.get(name) {
            None => Ok(None),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
                .map(Some)
                .ok_or_else(|| invalid(name, format!("{name} must be an array of strings"))),
            Some(_) => Err(invalid(name, format!("{name} must be an array of strings"))),
        }
    }
}

/// Whether `target` is a root or a session, not a turn.
fn node_like(target: &Target, field: &str) -> Result<(), Invalid> {
    if matches!(target, Target::Turn(..)) {
        return Err(invalid(
            field,
            format!("{field} must be a root or session id"),
        ));
    }
    Ok(())
}

/// Parses a `tools/call`'s arguments into its tool; `None` for a name this
/// server does not serve.
pub(super) fn parse(name: &str, arguments: &Map<String, Value>) -> Option<Result<Tool, Invalid>> {
    Some(match name {
        "capabilities" => capabilities(arguments),
        "status" => status(arguments),
        "children" => children(arguments),
        "wait" => wait(arguments),
        "result" => result(arguments),
        "mailbox" => mailbox(arguments),
        "events" => events(arguments),
        "delegate" => delegate(arguments),
        "send" => send(arguments),
        "cancel" => cancel(arguments),
        "close" => close(arguments),
        _ => return None,
    })
}

/// `bound` in C1's form (C1 §4): `{mode, extra_write_dirs?, network?}`.
fn checked_bound(bound: &Value) -> Result<Value, Invalid> {
    let refused = || {
        invalid(
            "bound",
            "bound must be {mode: read_only|workspace_write|full, extra_write_dirs?: [path], \
             network?: boolean}",
        )
    };
    let Value::Object(members) = bound else {
        return Err(refused());
    };
    let shaped = members.iter().all(|(name, value)| match name.as_str() {
        "mode" => value
            .as_str()
            .is_some_and(|mode| ["read_only", "workspace_write", "full"].contains(&mode)),
        "extra_write_dirs" => value
            .as_array()
            .is_some_and(|dirs| dirs.iter().all(Value::is_string)),
        "network" => value.is_boolean(),
        _ => false,
    });
    if !shaped || !members.contains_key("mode") {
        return Err(refused());
    }
    Ok(bound.clone())
}

fn delegate(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    // `delegation` is not listed until M4: an unknown argument like any other.
    let args = Args::new(
        arguments,
        &[
            "key",
            "prompt",
            "cwd",
            "model",
            "harness",
            "instructions",
            "bound",
            "effort",
            "output_schema",
            "wall_ms",
            "idle_ms",
            "max_steps",
            "label",
        ],
    )?;
    let key = args.required_key()?;
    let prompt = args.required_text("prompt", 1, PROMPT_MAX)?;
    let cwd = args.required_text("cwd", 1, 4096)?;
    if !cwd.starts_with('/') {
        return Err(invalid("cwd", "cwd must be an absolute path"));
    }
    let model = args.required_text("model", 1, 256)?;
    let mut spawn = Map::new();
    spawn.insert("prompt".to_owned(), json!(prompt));
    spawn.insert("cwd".to_owned(), json!(cwd));
    spawn.insert("model".to_owned(), json!(model));
    if let Some(harness) = args.string("harness", 64)? {
        spawn.insert("harness".to_owned(), json!(harness));
    }
    if let Some(text) = args.string("instructions", PROMPT_MAX)? {
        spawn.insert("instructions".to_owned(), json!({"text": text}));
    }
    if let Some(label) = args.text("label", 0, 120)? {
        spawn.insert("label".to_owned(), json!(label));
    }
    spawn.extend(args.per_turn()?);
    Ok(Tool::Delegate { key, spawn })
}

fn send(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let mut allowed = vec!["key", "session", "prompt", "mode", "expect_turn"];
    allowed.extend(PER_TURN);
    let args = Args::new(arguments, &allowed)?;
    let key = args.required_key()?;
    let session = args.required_target("session")?;
    if !matches!(session, Target::Session(_)) {
        return Err(invalid("session", "session must be a session id (s_...)"));
    }
    let prompt = args.required_text("prompt", 1, PROMPT_MAX)?;
    let mode = match args.string("mode", 16)?.as_deref() {
        None | Some("queue") => Mode::Queue,
        Some("steer") => Mode::Steer,
        Some("auto") => Mode::Auto,
        Some(_) => return Err(invalid("mode", "mode must be queue, steer or auto")),
    };
    // A steer takes text only (C1 §3.4): a per-turn parameter would be
    // dropped, and a narrower bound must never be (invariant 10).
    if mode != Mode::Queue
        && let Some(name) = PER_TURN.iter().find(|name| args.present(name))
    {
        return Err(invalid(
            name,
            format!("{name} applies to a queued turn only: give mode queue, or leave it out"),
        ));
    }
    if mode != Mode::Steer && args.present("expect_turn") {
        return Err(invalid(
            "expect_turn",
            "expect_turn applies to mode steer only",
        ));
    }
    Ok(Tool::Send(SendCall {
        key,
        session,
        prompt,
        mode,
        expect_turn: args.uint("expect_turn", 1, u64::from(u32::MAX))?,
        turn: args.per_turn()?,
    }))
}

/// A plain operation takes no `key`; a tree operation needs one (§4.3).
fn tree_key(args: &Args<'_>, tree: bool) -> Result<Option<String>, Invalid> {
    let key = args.key()?;
    match (tree, key) {
        (true, None) => Err(invalid("key", "key is required with tree: true")),
        (false, Some(_)) => Err(invalid(
            "key",
            "key applies with tree: true only; a plain cancel or close is repeated as it was",
        )),
        (_, key) => Ok(key),
    }
}

fn cancel(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(
        arguments,
        &["target", "tree", "key", "force_after_ms", "wait"],
    )?;
    let target = args.required_target("target")?;
    let tree = args.boolean("tree")?.unwrap_or(false);
    if tree {
        node_like(&target, "target")?;
    } else if !matches!(target, Target::Turn(..)) {
        // C1 resolves a bare session afresh on each call: a repeat could
        // cancel a successor (§3.8).
        return Err(invalid(
            "target",
            "a plain cancel takes a turn address (s_.../N); give tree: true to cancel a subtree",
        ));
    }
    Ok(Tool::Cancel(CancelCall {
        target,
        tree,
        key: tree_key(&args, tree)?,
        force_after_ms: args.uint("force_after_ms", 0, GRACE_MAX_MS)?,
        wait: args.boolean("wait")?.unwrap_or(false),
    }))
}

fn close(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(
        arguments,
        &["session", "tree", "key", "mode", "deadline_ms"],
    )?;
    let session = args.required_target("session")?;
    node_like(&session, "session")?;
    let tree = args.boolean("tree")?.unwrap_or(false);
    let mode = args.string("mode", 16)?;
    if let Some(mode) = &mode
        && !["graceful", "force"].contains(&mode.as_str())
    {
        return Err(invalid("mode", "mode must be graceful or force"));
    }
    Ok(Tool::Close(CloseCall {
        session,
        tree,
        key: tree_key(&args, tree)?,
        mode,
        deadline_ms: args.uint("deadline_ms", 0, GRACE_MAX_MS)?,
    }))
}

fn capabilities(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["harness"])?;
    Ok(Tool::Capabilities {
        harness: args.string("harness", 64)?,
    })
}

fn status(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["target"])?;
    Ok(Tool::Status {
        target: args.target("target")?,
    })
}

fn children(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["target", "state", "label", "limit", "cursor"])?;
    let target = args.target("target")?;
    if let Some(target) = &target {
        node_like(target, "target")?;
    }
    let state = args.string("state", 16)?;
    if let Some(state) = &state
        && !["idle", "active", "closed"].contains(&state.as_str())
    {
        return Err(invalid("state", "state must be idle, active or closed"));
    }
    Ok(Tool::Children {
        target,
        state,
        // C1 `list` matches the empty label too (C1 §4: at most 120 bytes).
        label: args.text("label", 0, 120)?,
        limit: args.uint("limit", 1, 200)?,
        cursor: args.string("cursor", 64)?,
    })
}

fn wait(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["target", "tree", "timeout_ms"])?;
    let target = args.required_target("target")?;
    let tree = args.boolean("tree")?.unwrap_or(false);
    if tree {
        node_like(&target, "target")?;
    } else if matches!(target, Target::Root(_)) {
        return Err(invalid(
            "target",
            "a root has no turns: give tree: true to wait for its tree",
        ));
    }
    Ok(Tool::Wait {
        target,
        tree,
        timeout_ms: args
            .uint("timeout_ms", 0, WAIT_MAX_MS)?
            .unwrap_or(WAIT_DEFAULT_MS),
    })
}

fn result(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["turn", "max_text_bytes"])?;
    let turn = args.required_target("turn")?;
    if matches!(turn, Target::Root(_)) {
        return Err(invalid(
            "turn",
            "turn must be a turn address or a session id",
        ));
    }
    Ok(Tool::Result {
        turn,
        max_text_bytes: args
            .uint("max_text_bytes", 1, TEXT_MAX)?
            .unwrap_or(TEXT_DEFAULT),
    })
}

fn mailbox(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["after", "limit", "wait_ms", "ack_through"])?;
    Ok(Tool::Mailbox {
        after: args.uint("after", 0, i64::MAX.unsigned_abs())?,
        limit: args.uint("limit", 1, 1000)?,
        wait_ms: args.uint("wait_ms", 0, WAIT_MAX_MS)?.unwrap_or(0),
        ack_through: args.uint("ack_through", 0, i64::MAX.unsigned_abs())?,
    })
}

fn events(arguments: &Map<String, Value>) -> Result<Tool, Invalid> {
    let args = Args::new(arguments, &["target", "after", "limit", "types", "wait_ms"])?;
    let target = args.required_target("target")?;
    if matches!(target, Target::Root(_)) {
        return Err(invalid(
            "target",
            "target must be a session id or a turn address",
        ));
    }
    Ok(Tool::Events {
        target,
        after: args.uint("after", 0, i64::MAX.unsigned_abs())?,
        limit: args.uint("limit", 1, 1000)?,
        types: args.strings("types")?,
        wait_ms: args.uint("wait_ms", 0, WAIT_MAX_MS)?.unwrap_or(0),
    })
}

/// The `tools/list` result: every tool with its schema, description and
/// annotations.
#[expect(
    clippy::too_many_lines,
    reason = "one declarative listing of every tool"
)]
pub(super) fn list() -> Value {
    let id = |what: &str| json!({"type": "string", "description": what});
    let ms = |what: &str| json!({"type": "integer", "minimum": 0, "maximum": WAIT_MAX_MS, "description": what});
    let seq = |what: &str| json!({"type": "integer", "minimum": 0, "description": what});
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let schema = |properties: Value, required: &[&str]| {
        json!({"type": "object", "properties": properties, "required": required,
            "additionalProperties": false})
    };
    json!({"tools": [
        {"name": "capabilities",
         "description": "Reads this server's node and its tree: the root, depth, max_depth, \
    can_delegate (depth below max_depth), tree limits, deadline and ceiling, the node's open and \
    active children, the daemon's harness-process limit and use, and the models and harnesses \
    available (each harness with its discovery status).",
         "inputSchema": schema(json!({
             "harness": {"type": "string", "description": "Only this harness's models."}}), &[]),
         "annotations": read_only},
        {"name": "status",
         "description": "Returns VIA's status of the node, of a session or turn below it: \
    state, turns, the running turn's progress, queue, parent, root, depth, children counts and \
    mailbox cursor. For a root node, the root's limits, counts and mailbox.",
         "inputSchema": schema(json!({
             "target": id("A session id (s_...), a turn address (s_.../N) or the root id; the node by default.")}), &[]),
         "annotations": read_only},
        {"name": "children",
         "description": "Lists the direct children of the node or of a session below it, \
    newest first, one page at a time: each session's id, state, harness, model, label and depth, \
    and next_cursor for the next page.",
         "inputSchema": schema(json!({
             "target": id("The parent: the node by default, or a session below it."),
             "state": {"type": "string", "enum": ["idle", "active", "closed"],
                       "description": "Only children in this state."},
             "label": {"type": "string", "description": "Only children with this label."},
             "limit": {"type": "integer", "minimum": 1, "maximum": 200,
                       "description": "Most children returned (default 50)."},
             "cursor": {"type": "string", "description": "next_cursor of the previous page."}}), &[]),
         "annotations": read_only},
        {"name": "wait",
         "description": "Waits until a turn has ended, or with tree: true until no turn below \
    a node is queued or running. A session id means its latest turn when the call starts. \
    Returns the turn's state summary, the tree's settled snapshot, or timed_out: true after \
    timeout_ms; a timeout stops nothing.",
         "inputSchema": schema(json!({
             "target": id("A turn address (s_.../N) or session id; with tree, the node or a session below it."),
             "tree": {"type": "boolean", "description": "Wait for the subtree to settle."},
             "timeout_ms": ms("Longest wait in milliseconds (default 30000).")}), &["target"]),
         "annotations": read_only},
        {"name": "result",
         "description": "Returns the result envelope of a finished turn: state, final text, \
    structured output, failure, stop reason, steps, usage and warnings. final_text longer than \
    max_text_bytes is cut and final_text_truncated gives its full and kept sizes. A turn not yet \
    finished is the error turn_not_finished.",
         "inputSchema": schema(json!({
             "turn": id("A turn address (s_.../N), or a session id for its latest turn."),
             "max_text_bytes": {"type": "integer", "minimum": 1, "maximum": TEXT_MAX,
                                "description": "Longest final_text kept (default 32768)."}}), &["turn"]),
         "annotations": read_only},
        {"name": "mailbox",
         "description": "Reads the node's completion notices, one per ended turn of its \
    children (seq, child, turn, label, state, revision, failure_class, stop_reason), after a \
    sequence number, by default after the acknowledged cursor. With wait_ms it waits up to that \
    long for a notice. With ack_through it first acknowledges every notice up to that seq. \
    Unacknowledged notices are returned again; (turn, revision) identifies one.",
         "inputSchema": schema(json!({
             "after": seq("Return notices after this seq."),
             "limit": {"type": "integer", "minimum": 1, "maximum": 1000,
                       "description": "Most notices returned (default 100)."},
             "wait_ms": ms("Longest wait for a notice in milliseconds (default 0)."),
             "ack_through": seq("Acknowledge every notice up to this seq first.")}), &[]),
         "annotations": {"readOnlyHint": false, "destructiveHint": false,
                         "idempotentHint": true, "openWorldHint": false}},
        {"name": "events",
         "description": "Returns one page of a session's or turn's lifecycle events after a \
    sequence number, optionally only some types. With wait_ms it waits up to that long for a \
    matching event. Returns events, next_after (the after of the next page), more and \
    earliest_seq.",
         "inputSchema": schema(json!({
             "target": id("A session id (s_...) or turn address (s_.../N)."),
             "after": seq("Return events after this seq (default 0)."),
             "limit": {"type": "integer", "minimum": 1, "maximum": 1000,
                       "description": "Most events returned (default 200)."},
             "types": {"type": "array", "items": {"type": "string"},
                       "description": "Only these event types, e.g. turn.ended."},
             "wait_ms": ms("Longest wait for a matching event in milliseconds (default 0).")}), &["target"]),
         "annotations": read_only},
        {"name": "delegate",
         "description": "Starts a new VIA session as a child of the node, running prompt as \
    its first turn on the given model, and returns at once with its receipt: session, turn, \
    state, parent, root, depth, route, effective settings, warnings and key. Nothing is taken \
    from the node: cwd and model are required, and bound is sent only when given. Repeating the \
    call with the same key and arguments returns the same receipt and starts nothing; the same \
    key with other arguments is idempotency_conflict.",
         "inputSchema": schema(json!({
             "key": key("Names this request; reuse it to repeat it."),
             "prompt": {"type": "string", "description": "The first turn's prompt."},
             "cwd": {"type": "string", "description": "Absolute working directory of the session."},
             "model": {"type": "string", "description": "The model, as capabilities lists it."},
             "harness": {"type": "string", "description": "The harness; optional when the model names one."},
             "instructions": {"type": "string", "description": "Session instructions text."},
             "bound": bound(),
             "effort": {"type": "string", "description": "Reasoning effort: low ... max, or a vendor value."},
             "output_schema": schema_value(),
             "wall_ms": positive("Wall-clock limit of the turn in milliseconds (default 3600000)."),
             "idle_ms": positive("Limit on time without activity in milliseconds (default 600000)."),
             "max_steps": positive("Most model steps of the turn."),
             "label": {"type": "string", "maxLength": 120,
                       "description": "A label children can filter by."}}),
             &["key", "prompt", "cwd", "model"]),
         "annotations": {"readOnlyHint": false, "destructiveHint": false,
                         "idempotentHint": true, "openWorldHint": false}},
        {"name": "send",
         "description": "Sends prompt to a session below the node. mode queue (default) adds a \
    turn after the queued ones and returns {delivered_as: queued, turn, state, queue_position, \
    effective, warnings, key}. mode steer adds the prompt to the running turn and returns \
    {delivered_as: steered, turn, delivery, key}. mode auto steers, and queues only when the \
    steer delivered nothing (no running turn, or the route takes no steer); any other steer \
    outcome is returned. effort, bound, output_schema, wall_ms, idle_ms and max_steps apply to \
    queue only; omitted, they keep the previous turn's. Repeating the call with the same key and \
    arguments returns the stored outcome.",
         "inputSchema": schema(json!({
             "key": key("Names this request; reuse it to repeat it."),
             "session": id("A session id (s_...) below the node."),
             "prompt": {"type": "string", "description": "The text to send."},
             "mode": {"type": "string", "enum": ["queue", "steer", "auto"],
                      "description": "queue (default), steer or auto."},
             "expect_turn": {"type": "integer", "minimum": 1,
                             "description": "steer only: the turn number meant; another running turn is turn_mismatch."},
             "effort": {"type": "string", "description": "queue only: reasoning effort."},
             "bound": bound(),
             "output_schema": schema_value(),
             "wall_ms": positive("queue only: wall-clock limit of the turn in milliseconds."),
             "idle_ms": positive("queue only: limit on time without activity in milliseconds."),
             "max_steps": positive("queue only: most model steps of the turn.")}),
             &["key", "session", "prompt"]),
         "annotations": {"readOnlyHint": false, "destructiveHint": false,
                         "idempotentHint": true, "openWorldHint": false}},
        {"name": "cancel",
         "description": "Cancels one turn below the node, named by its turn address s_.../N; a \
    turn already ended answers already_terminal. With tree: true it cancels every queued and \
    running turn below a node (the node itself or a session below it) and then needs key. \
    Returns VIA's cancel result: the turn's state and cancel outcome and cleanup, or the tree \
    operation's targets and outcomes. With wait it returns once the turns ended.",
         "inputSchema": schema(json!({
             "target": id("A turn address (s_.../N); with tree, the node or a session below it."),
             "tree": {"type": "boolean", "description": "Cancel the subtree's turns."},
             "key": key("tree only: names this request; reuse it to repeat it."),
             "force_after_ms": grace("Grace before a running turn is forced, in milliseconds (default 10000)."),
             "wait": {"type": "boolean", "description": "Return once the cancelled turns ended."}}),
             &["target"]),
         "annotations": {"readOnlyHint": false, "destructiveHint": true,
                         "idempotentHint": true, "openWorldHint": false}},
        {"name": "close",
         "description": "Closes a session below the node: its running turn is cancelled, its \
    queued turns are dropped, and it takes no more turns. A session with open children is \
    children_open; with tree: true its children are closed first, deepest first, and then key \
    is required. Returns once closed, with VIA's close result: cancelled turns, cleanup, and the \
    session's mailbox cursor. Repeating a close returns its stored result.",
         "inputSchema": schema(json!({
             "session": id("A session id (s_...) below the node."),
             "tree": {"type": "boolean", "description": "Close the session's subtree with it."},
             "key": key("tree only: names this request; reuse it to repeat it."),
             "mode": {"type": "string", "enum": ["graceful", "force"],
                      "description": "graceful (default) or force."},
             "deadline_ms": grace("How long running work gets to stop, in milliseconds (default 10000).")}),
             &["session"]),
         "annotations": {"readOnlyHint": false, "destructiveHint": true,
                         "idempotentHint": true, "openWorldHint": false}},
    ]})
}

/// A `key` member's schema (§3).
fn key(what: &str) -> Value {
    json!({"type": "string", "minLength": 1, "maxLength": KEY_MAX,
        "pattern": "^[!-~]+$", "description": what})
}

/// `bound`'s schema: C1's form (C1 §4).
fn bound() -> Value {
    json!({"type": "object", "additionalProperties": false, "required": ["mode"],
        "description": "The sandbox bound; a child's must lie within every ancestor's.",
        "properties": {
            "mode": {"type": "string", "enum": ["read_only", "workspace_write", "full"]},
            "extra_write_dirs": {"type": "array", "items": {"type": "string"}},
            "network": {"type": "boolean"}}})
}

/// `output_schema`'s schema: a JSON Schema object, or null to clear one.
fn schema_value() -> Value {
    json!({"type": ["object", "null"],
        "description": "A JSON Schema the final answer must match; null clears the previous one."})
}

fn positive(what: &str) -> Value {
    json!({"type": "integer", "minimum": 1, "description": what})
}

fn grace(what: &str) -> Value {
    json!({"type": "integer", "minimum": 0, "maximum": GRACE_MAX_MS, "description": what})
}
