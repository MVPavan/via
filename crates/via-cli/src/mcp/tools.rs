//! The read tools of spec `docs/specs/mcp.md` §3 (M1): their listing,
//! the parsing of their arguments into typed calls, and each call's
//! answer deadline D (§2.2).
//!
//! Descriptions are interface documentation (owner question Q2): what a
//! tool does and returns, never when or whether to delegate.

use std::time::Duration;

use serde_json::{Map, Value, json};

/// The answer bound of a call that is not a blocking read (§2.2).
pub(super) const PLAIN_BOUND: Duration = Duration::from_secs(30);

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
        }
    }

    /// The answer bound from admission (§2.2): a blocking read's own
    /// bound, an acknowledging `mailbox`'s `max(wait_ms, 30 s)` (§3.6),
    /// else 30 s.
    pub(super) fn bound(&self) -> Duration {
        let millis = Duration::from_millis;
        match self {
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
            | Self::Events { .. } => PLAIN_BOUND,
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
        _ => return None,
    })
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
    ]})
}
