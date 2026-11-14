//! JSON-RPC 2.0 messages of the MCP `initialize` era (spec
//! `docs/specs/mcp.md` §2.1, §4.1): classifying a line, the handshake and
//! the protocol-level replies.

use serde_json::{Value, json};

/// MCP versions served, newest first; an unsupported request gets the first.
pub(super) const VERSIONS: [&str; 2] = ["2025-11-25", "2025-06-18"];

/// JSON-RPC codes this server uses.
pub(super) const PARSE_ERROR: i64 = -32700;
pub(super) const INVALID_REQUEST: i64 = -32600;
pub(super) const METHOD_NOT_FOUND: i64 = -32601;
pub(super) const INVALID_PARAMS: i64 = -32602;

/// One line from the client, classified.
#[derive(Debug)]
pub(super) enum Message {
    /// A request: it has an `id` and gets exactly one reply.
    Request {
        id: Value,
        method: String,
        params: Option<Value>,
    },
    /// A notification: no `id`, never a reply.
    Notification {
        method: String,
        params: Option<Value>,
    },
    /// A response to a request: this server sends none, so it is ignored.
    Response,
    /// Not valid JSON: a parse error with `id: null`.
    Unparsable,
    /// JSON that is no JSON-RPC 2.0 message: `-32600` with its `id` if it
    /// had a usable one, else `null`.
    Invalid { id: Value },
}

/// Classifies one line. Structure limits (C1 §1: depth 64, 65,536 nodes)
/// are checked before any value is built.
pub(super) fn classify(line: &[u8]) -> Message {
    if via_core::json_limits::scan(line).is_err() {
        return Message::Invalid { id: Value::Null };
    }
    let Ok(value) = serde_json::from_slice::<Value>(line) else {
        return Message::Unparsable;
    };
    let Value::Object(mut object) = value else {
        // A batch (removed in MCP 2025-06-18) or a scalar.
        return Message::Invalid { id: Value::Null };
    };
    let id = object.remove("id");
    let usable_id = match &id {
        Some(id @ (Value::String(_) | Value::Number(_))) => Some(id.clone()),
        _ => None,
    };
    let method = match object.remove("method") {
        Some(Value::String(method)) => Some(method),
        Some(_) => {
            return match (id, usable_id) {
                (None, _) => Message::Notification {
                    method: String::new(),
                    params: None,
                },
                (Some(_), id) => Message::Invalid {
                    id: id.unwrap_or(Value::Null),
                },
            };
        }
        None => None,
    };
    let version_ok = object.get("jsonrpc") == Some(&json!("2.0"));
    let params = object.remove("params");
    match (method, id) {
        (Some(method), None) => {
            if version_ok {
                Message::Notification { method, params }
            } else {
                // A malformed notification still gets no reply.
                Message::Notification {
                    method: String::new(),
                    params: None,
                }
            }
        }
        (Some(method), Some(_)) => match usable_id {
            Some(id) if version_ok => Message::Request { id, method, params },
            id => Message::Invalid {
                id: id.unwrap_or(Value::Null),
            },
        },
        (None, _) if object.contains_key("result") || object.contains_key("error") => {
            Message::Response
        }
        (None, _) => Message::Invalid {
            id: usable_id.unwrap_or(Value::Null),
        },
    }
}

/// A JSON-RPC success reply line.
pub(super) fn success(id: &Value, result: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// A JSON-RPC error reply line.
pub(super) fn error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Whether a request's `params` has the shape of every MCP request's:
/// absent, or an object.
pub(super) fn params_shaped(params: Option<&Value>) -> bool {
    matches!(params, None | Some(Value::Object(_)))
}

/// The `initialize` result: the client's version when served, else the
/// newest; `tools` is the only capability; no `instructions` (owner Q2).
/// The request's required members are checked first: `protocolVersion`,
/// `capabilities` and `clientInfo` with its `name` and `version`.
pub(super) fn initialize(params: Option<&Value>) -> Result<Value, &'static str> {
    let Some(Value::Object(params)) = params else {
        return Err("initialize needs params");
    };
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .ok_or("initialize needs params.protocolVersion")?;
    if !params.get("capabilities").is_some_and(Value::is_object) {
        return Err("initialize needs params.capabilities");
    }
    let client = params.get("clientInfo").and_then(Value::as_object);
    let named = |member| {
        client
            .and_then(|client| client.get(member))
            .is_some_and(Value::is_string)
    };
    if !named("name") || !named("version") {
        return Err("initialize needs params.clientInfo with a name and a version");
    }
    let version = VERSIONS
        .iter()
        .find(|version| **version == requested)
        .unwrap_or(&VERSIONS[0]);
    Ok(json!({
        "protocolVersion": version,
        "capabilities": {"tools": {"listChanged": false}},
        "serverInfo": {"name": "via", "version": crate::client::binary_version()},
    }))
}

/// A `notifications/progress` line (§5.2).
pub(super) fn progress(token: &Value, progress: u64, total: u64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/progress",
        "params": {"progressToken": token, "progress": progress, "total": total,
            "message": message}})
}

/// The request a `notifications/cancelled` names, if it is well formed:
/// its `reason`, when given, a string, and its `_meta` an object.
pub(super) fn cancelled_request(params: Option<&Value>) -> Option<&Value> {
    let Some(Value::Object(params)) = params else {
        return None;
    };
    let shaped = params.get("reason").is_none_or(Value::is_string)
        && params.get("_meta").is_none_or(Value::is_object);
    params
        .get("requestId")
        .filter(|id| shaped && matches!(id, Value::String(_) | Value::Number(_)))
}
