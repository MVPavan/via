# VIA MCP server (`via mcp`)

Status: proposed design, 2026-11-13 (bead via-o7k). Decision and owner
questions: `docs/brainstorms/mcp-decision.md`; build plan:
`docs/workstreams/mcp/roadmap.md`. Once a slice lands, its C1 parts move into
`docs/specs/via-api-v1.md`, its runtime parts into
`docs/specs/runtime-contracts.md` and its adapter parts into
`docs/specs/adapter-contract.md` and the vendor packets; until then this file
is the source.

**Rule for every choice below: the smallest mechanism that lets an agent
delegate through VIA without gaining authority or bounds.** Section numbers
"C1 §n" refer to `docs/specs/via-api-v1.md`, "ownership §n" to
`docs/specs/ownership.md`.

## 1. Model

| Term | Meaning |
|---|---|
| **Server** | One `via mcp` process: an MCP server on stdio and a C1 client of the user's daemon. It serves one MCP client (one agent). |
| **Node** | The root or session the server acts for, fixed at start. |
| **Authority** | The secret the server presents to C1: in **standalone** mode a handle the user gave it (the node's or an ancestor's, C1 §2); in **injected** mode a delegation credential the daemon minted for the node (§6.2). |
| **Scope** | What the server may address: reads of the node and its descendants; mutations of strict descendants; and three node operations: spawning a child under the node, acknowledging the node's mailbox, cancelling the node's subtree. Never a mutation of the node itself, its ancestors or anything outside its subtree. |
| **Standalone mode** | `via mcp --node <r_…\|s_…> [--handle-file F]`, configured by a person in an MCP client (part A). |
| **Injected mode** | `via mcp --credential-file F`, started by a VIA-spawned agent from configuration VIA put in that agent's launch (part B). |

```text
agent ──stdio MCP──▶ via mcp ──C1 over the user-only socket, one call at a time──▶ daemon
                      (node, authority)                                              (Core checks authority at execution)
```

The server holds no durable state. Everything it reports is read from the
daemon at call time; a restarted server loses nothing but in-flight calls.

## 2. Transport and lifecycle

### 2.1 MCP framing and protocol

- **Framing:** MCP stdio transport: newline-delimited JSON-RPC 2.0 on
  stdin and stdout, UTF-8. stderr carries diagnostics only. A line over
  1 MiB (C1's request bound) is read to its end and answered with
  JSON-RPC `-32600` (`id: null`); the server keeps serving. JSON depth and
  node limits follow C1 §1.
- **Protocol era:** the `initialize` handshake. Supported versions:
  `2025-11-25` and `2025-06-18`. The reply carries the client's requested
  version when supported, else `2025-11-25`. `server/discover` (the
  2026-07-28 revision's probe) is answered `-32601` so that dual-era
  clients fall back to `initialize` (MCP versioning, backward compatibility
  table). A modern-only client fails; that is the revisit condition in the
  decision record §7.
- **Capabilities:** `tools` (with `listChanged: false`) only. No resources,
  prompts, sampling, elicitation, logging or tasks.
- **Methods served:** `initialize`, `notifications/initialized`, `ping`,
  `tools/list`, `tools/call`, `notifications/cancelled`. Others: `-32601`.
- **Server info:** `{name: "via", version: <binary version>}`.
- **Instructions:** none. The server sends no `instructions` text (owner
  question Q2: tool descriptions are interface documentation only).
- **End:** stdin EOF ends the server once in-flight calls are closed (§5.3);
  exit 0.

### 2.2 Daemon connection

- **Per call.** Each C1 request the server makes opens a connection, sends
  `hello` (`api_version: 1`, `client_version` = the binary's version,
  `client: "via-mcp"`), sends the request, reads the reply and closes. No
  connection is held while idle. A long call is a series of bounded C1
  requests, each on its own connection (§5).
- **Serialized.** At most one C1 request in flight per server process. MCP
  `tools/call` requests are queued FIFO and answered in completion order;
  a queued call cancelled by the client is dropped unanswered.
- **Socket path.** Standalone: the CLI's resolution (`VIA_RUNTIME_DIR`,
  runtime §6.1). Injected: the absolute path in the credential file (§6.2),
  so the vendor's environment does not matter.
- **Starting the daemon.** Standalone: as the CLI does (auto-start, and the
  CLI's idle-restart on `version_mismatch` when the Store path matches).
  Injected: never; a missing daemon is `daemon_unreachable`, since the
  credential exists only in the daemon that minted it.
- **Refused connections.** A connection closed before the `hello` reply (the
  daemon's 33rd socket, C1 runtime §8, or a stopping daemon) is retried
  with backoff (100 ms doubling to 2 s) for up to 30 s or the call's own
  bound, whichever is shorter, then answered `daemon_unreachable` with
  `data.reason: "no_socket"`. Nothing but `hello` is ever retried this way
  (§4.3).
- **Standalone guard.** After each `hello`, a standalone server walks its
  own parent-process chain (at most 32 steps; Linux `/proc/<pid>/stat`,
  never another process's environment). If the chain reaches the
  `daemon_pid` from `hello`, the server was started by an agent VIA
  launched (it inherited the user's MCP configuration, decision record
  §3.4) and refuses every call with `not_authorized`,
  `data.reason: "under_via_agent"`. Injected servers skip the guard.
- **Logging.** stderr lines name the tool, the C1 method and the error
  kind. Never a handle, credential, prompt, instructions or result text.

## 3. Tools

Each tool's input schema is a JSON Schema object with
`additionalProperties: false`. "Node" means the server's node; "subtree
check" means §6.3's scope rule; `key` is 1–62 printable ASCII characters
(two are kept for §3.3's suffixes). Results are returned twice, per MCP:
`structuredContent` (the object) and one `text` block (its JSON). Handles
and credentials never appear in any result or error.

| Tool | Input (required **bold**) | C1 | Result | Scope | Annotations |
|---|---|---|---|---|---|
| `capabilities` | `harness?` | `models`; `status` of the node and of its root; `daemon/status` | node summary, limits, ceiling, catalog, capacity (§3.1) | read | read-only |
| `delegate` | **`prompt`**, **`cwd`**, **`model`**, `harness?`, `instructions?`, `bound?`, `effort?`, `output_schema?`, `wall_ms?`, `idle_ms?`, `max_steps?`, `label?`, `delegation?`, `key?` | `spawn` with `parent` = node | receipt subset + `key` (§3.2) | node (spawn under it) | not read-only |
| `send` | **`session`**, **`prompt`**, `mode?` (`queue` default, `steer`, `auto`), `expect_turn?`, `effort?`, `bound?`, `output_schema?`, `wall_ms?`, `idle_ms?`, `max_steps?`, `key?` | `resume` or `steer` | `{delivered_as, turn, …}` (§3.3) | strict descendant | not read-only |
| `status` | `target?` (node by default) | `status` | C1 §3.7 result unchanged | read | read-only |
| `children` | `target?` (node by default), `state?`, `limit?`, `cursor?` | `list` with `parent` | C1 §3.10 page | read | read-only |
| `wait` | **`target`**, `tree?`, `timeout_ms?` | `wait` (turn) or tree `wait` | §3.4 | read | read-only |
| `result` | **`turn`**, `max_text_bytes?` | `result` | envelope, text cut (§3.5) | read | read-only |
| `mailbox` | `after?`, `limit?`, `wait_ms?`, `ack_through?` | `mailbox/ack` (if `ack_through`), then `mailbox` of the node | C1 §3.16 page + cursor | node | not read-only |
| `events` | **`target`** (session or turn), `after?`, `limit?`, `types?`, `wait_ms?` | `events` | C1 §3.11 page | read | read-only |
| `cancel` | **`target`** (turn, session, or a node for a tree cancel), `tree?`, `force_after_ms?`, `wait?`, `key?` | `cancel` | C1 §3.5 or §3.18 result | strict descendant; tree cancel also of the node | destructive |
| `close` | **`session`**, `tree?`, `mode?`, `deadline_ms?`, `key?` | `close` | C1 §3.6 or §3.18 result | strict descendant | destructive |

Not exposed: `describe` (a `delegate` refusal is free of side effects and
names the same reasons), `root/open` (a new root would be a tree outside
the server's scope), `logs`, `daemon/stop`, `prompt_file`,
`instructions.path`, `vendor`, `vendor_args`, `require`, `allow_untested`.

### 3.1 `capabilities`

One call reads `models` (C1 §3.13, with `harness` if given), the node's
`status`, its root's `status` (when the node is a session) and
`daemon/status`. Result:

```json
{"node":"s_b4…","root":"r_9c…","depth":1,"max_depth":2,"can_delegate":true,
 "limits":{"max_children":32,"max_depth":2},"deadline_at":null,"ceiling":null,
 "children":{"open":1,"active":1},
 "capacity":{"harness_processes":{"limit":8,"in_use":3}},
 "models":[…],"harnesses":[…]}
```

`can_delegate` is `depth < max_depth` (a root has depth 0). `models` can
start discovery processes as C1 `models` does (each within 20 s); a
harness that fails discovery is listed with its status and never fails
the call.

### 3.2 `delegate`

Maps to `spawn` with `parent` = node, `parent_handle` = the server's
authority, `handle` = a derived child handle, `idempotency_key` = `key`,
and the given parameters (`wall_ms`/`idle_ms` as `deadlines`). Nothing is
filled from the node: `cwd` and `model` are required, `bound` is sent only
when given (an omitted bound under a restrictive governing bound is
refused `bound_exceeds_parent`, `dimension: "unstated"`, C1 §4.3), and the
child inherits no transcript, instructions, model or handle (ownership §9).
`delegation: true` asks for the child to be injected in turn (§6.2); Core
refuses it where it cannot apply.

- **Key.** Absent, the server generates one (`mcp-` + 26 base32
  characters) and returns it.
- **Child handle.** `h_` + base64url, unpadded, of
  HMAC-SHA-256(authority, `"via-mcp-child\0" + node + "\0" + key`): 43
  characters, C1 §2's form. The same authority and key always give the
  same handle, so a retried `delegate` sends a byte-identical spawn and
  replays its receipt (C1 P4). The handle is never stored or returned: the
  node's authority covers the child from then on (ownership §2).
- **Result:** `{session, turn, state, parent, root, depth, route,
  effective, warnings, key}` from the receipt.

### 3.3 `send`

- `queue`: `resume` with `op_key` = `key + "/q"` and the per-turn
  parameters given (an omitted one inherits, C1 P5). Result
  `{delivered_as: "queued", turn, state, queue_position, effective,
  warnings, key}`.
- `steer`: `steer` with `text` = `prompt`, `expect_turn`, `op_key` =
  `key + "/s"`. Per-turn parameters are `invalid_params`. Result
  `{delivered_as: "steered", turn, delivery, key}`.
- `auto`: the keyed steer first; only on a refusal that delivered nothing
  (`no_active_turn`, `unsupported_verb`, or `steer_failed` with
  `data.delivery: "none"`) the keyed resume. Any other steer outcome is
  returned as is; an uncertain delivery (`steer_failed`,
  `not_delivered`) is never followed by a resume. `expect_turn` is
  `invalid_params` with `auto`. Both keys are derived from one `key`, so a
  repeated `auto` call replays the stored steer refusal and then the
  stored receipt.

### 3.4 `wait`

`target` is a turn address or session id (turn wait, C1 §3.8), or, with
`tree: true`, a root or session id (tree-settled wait). `timeout_ms`:
default 30,000, at most 600,000. §5.1's loop. Results:

- turn: `{terminal: true, envelope_summary: {turn, state, revision,
  failure_class, stop_reason}}`, or `{terminal: false, timed_out: true,
  state}`; the full envelope is `result`'s;
- tree: C1's settled snapshot with `settled: true`, or `{settled: false,
  timed_out: true, queued, running}` from the last `wait_timeout`'s data.

A timed-out wait is a normal result, not a tool error.

### 3.5 `result`

`result` (C1 §3.9) unchanged except `final_text`: past `max_text_bytes`
(default 32,768, at most 262,144) it is cut at a UTF-8 boundary and
`final_text_truncated: {bytes, kept}` is added. A text the envelope already
moved to a file keeps its `final_text_file` path. A turn not yet terminal is
`turn_not_finished`.

### 3.6 `mailbox`

With `ack_through`, `mailbox/ack` of the node first (monotonic, C1 §3.17);
then `mailbox` of the node from `after` (default: the cursor). `wait_ms`
(default 0, at most 600,000) uses §5.1's loop. Notices are delivered at
least once; the agent deduplicates by `(turn, revision)` (C1 §3.16).

### 3.7 `events`

`events` (C1 §3.11) of a session or turn in scope. `wait_ms` (default 0,
at most 600,000) uses §5.1's loop. The node's children's completions are
the `mailbox`'s; `events` is for one session's lifecycle records.

### 3.8 `cancel` and `close`

`cancel` without `tree` cancels a strict descendant's turn (C1 §3.5).
With `tree: true` the target is the node or a strict descendant session,
and `key` becomes the tree operation's `op_key` (generated when absent,
C1 §3.18). `close` closes a strict descendant session (plain, or with
`tree: true` its subtree and then itself); closing the node is out of
scope, so an injected agent can never close itself and a standalone server
never closes its root (the person does, with the CLI). A plain `close` of a
session with open children is `children_open`, as in C1.

## 4. Errors

### 4.1 Protocol errors (JSON-RPC `error`)

Unknown tool, arguments that fail the tool's input schema, a method other
than §2.1's, a request before `initialize`: JSON-RPC `-32602` / `-32601` /
`-32600` with a short message. The model may not see these (MCP tools
§"Error handling").

### 4.2 Tool execution errors (`isError: true`)

Every other failure is a tool result with `isError: true`,
`structuredContent: {error: {kind, message, data}}` and the same as text.

| Kind | Cause |
|---|---|
| any C1 `data.kind` (C1 §8.1) | the daemon's refusal, passed through with its `data` (for example `bound_exceeds_parent`, `tree_limit`, `invalid_handle`, `children_open`, `queue_full`, `steer_failed`) |
| `out_of_scope` | §6.3's rule refused the target before any C1 request; `data: {target, node}` |
| `daemon_unreachable` | no connection or no `hello` reply within §2.2's retry bound; `data.reason`: `no_daemon`, `no_socket` |
| `outcome_unknown` | the connection failed after a mutating request was sent and before its reply; `data: {method, key}`: repeat the tool call with that `key` to learn the outcome |
| `not_authorized` | the server has no usable authority: the standalone guard (§2.2), an unreadable handle or credential file; `data.reason` |

Not errors: an envelope whose state is `failed`, `cancelled` or `unknown`
(the call succeeded; the turn failed); a timed-out `wait`; an empty
`mailbox` or `events` page.

### 4.3 No resend

A mutating request is sent once per tool call. Only `hello` is retried
(§2.2). A retry of a mutation is the agent's, with the same `key`; the
daemon's key replay makes it safe (C1 P4, §3 `op_key`, §3.18).

## 5. Long-running calls

### 5.1 The loop

`wait`, and `mailbox` and `events` with `wait_ms` > 0, run a loop until the
tool's bound B (its `timeout_ms` or `wait_ms`):

1. Send one C1 blocking read on a fresh connection, bounded by
   `min(30,000 ms, time left)`: `wait` with `timeout_ms`, or `mailbox` /
   `events` with `wait_ms`.
2. A terminal, settled or non-empty reply ends the loop and is the result.
3. Otherwise close the connection, send a progress notification if the
   client asked for one (§5.2), and repeat while time is left.

At B the last empty or timed-out reply is the result (§3.4). Each step
holds at most one daemon socket for at most 30 s, so slots turn over
(decision record §3.5).

### 5.2 Progress

If the `tools/call` request carried `_meta.progressToken`, the server sends
`notifications/progress` after each step that ended without a result, with
`progress` = elapsed ms (increasing), `total` = B, and a short `message`
("2 running, 1 queued" from the last reply; no ids, prompts or text). No
token, no notifications. Progress never extends a client's own wall-clock
limit (Claude Code documents this for its per-server `timeout`); it can
reset idle timers.

### 5.3 Cancellation

On `notifications/cancelled` for a running call, the server closes that
call's daemon connection and sends no response (MCP cancellation). For a
read this releases the daemon's waiter and nothing else (C1 §3.8, §3.11).
For a mutation already sent, the daemon carries on as for a disconnected
CLI; the agent can repeat the call with its `key` to learn the outcome. A
cancellation that arrives after the response is ignored.

### 5.4 Client time limits

| Client | Default per-call limit | What VIA does |
|---|---|---|
| Claude Code | per-server `timeout` field, else `MCP_TOOL_TIMEOUT`; stdio idle window 30 min; `-p` runs never auto-background a call (docs) | injected: `timeout: 660000`. Standalone docs: set `timeout` above the largest `timeout_ms` used |
| Codex | `tool_timeout_sec` 60 (docs) | injected: `tool_timeout_sec: 660`. Standalone docs: raise it, or keep `timeout_ms` ≤ 50,000 |
| OpenCode | execution 12 h (docs) | not injected (§8.4) |
| Pi | per-server `timeout` (docs) | not injected (§8.5) |

The tools' default bound (30 s) fits every client's default.

### 5.5 Waiting inside the parent's own turn

An agent that calls `wait` or a blocking `mailbox` waits inside its own
turn. On a per-turn route (Claude, Pi) that turn holds a harness-process
slot, and its children need slots too (ownership §6.1). VIA reserves no
capacity (owner question Q3). Every wait is bounded per call; a tree wait
that times out returns `queued` and `running`, so `queued > 0` with
`running = 0` tells the agent its children are waiting for a slot.
`capabilities` reports the slot limit and use. Codex parents and their
Codex children share one server slot and cannot starve each other this way.

## 6. Authority

### 6.1 Standalone

The person gives the node and its handle, or an ancestor's: `--handle-file
F` (read once at start, then kept in memory) or `VIA_HANDLE`. There is no
stdin source: stdin is the MCP transport. Putting the handle in an MCP
client's `env` writes it into that client's configuration file; the
documentation recommends the file. The daemon checks the handle on every
mutation exactly as for the CLI (C1 §2); the server additionally applies
§6.3's scope, since a root's handle given with a session node would
otherwise reach outside that session's subtree.

### 6.2 Injected: the delegation credential

**Opt-in (C1 change).** `spawn` gains `delegation?: bool` (default
`false`; session scope, frozen; part of the retry identity; on `resume`
`invalid_params` kind2 `session_scope_on_resume`). With `true`, checked
after key replay with the other current-state checks:

- the session must be a child in a tree: else `invalid_params`, `data.field:
  "delegation"`, `data.reason: "not_in_tree"`;
- its depth must be below the root's `max_depth`: else the same with
  `data.reason: "max_depth"`;
- its route must declare `params.delegation` `native`: else
  `invalid_params` naming `delegation` and the route, as an unsupported
  `max_steps` is refused (C1 §4.2).

The receipt's `effective` and `status` gain `delegation`. The capability
DTO gains `params.delegation` (§8).

**Minting.** When Core opens the session's lane (the first dispatch, and
every reopen after idle retirement or a restart), it mints a credential:
256 random bits in C1 §2's handle form. It keeps `SHA-256(credential) →
(session, lane generation)` in daemon memory only, writes the file below,
and passes the file's path to the adapter's launch input (§8.1).

**The file.** `<runtime dir>/mcp/<random>.json`, directory 0700 and file
0600 (coding-style §6), written before the launch that names it:

```json
{"v":1,"node":"s_b4…","socket":"/…/via.sock","credential":"h_…"}
```

Its path is the only thing that reaches vendor configuration (an argument
of the injected server entry). It never reaches argv of the vendor itself
other than as that path, the vendor's environment, the Store, events,
envelopes, tracing or evidence files.

**Check at execution (Core change).** The handle check (C1 §2) runs as
today, against the target's hash and then each ancestor's, nearest first.
At the position of an ancestor A, a presented handle also authenticates if
its hash is a live credential of A **and** A has a `running` turn at that
moment. At the checked node's own position a credential of that node
authenticates, under the same running-turn condition, for exactly three
requests: `spawn` naming it as `parent`, `mailbox/ack` of its mailbox and a
tree `cancel` with it as node; for every other request it never does.
Consequences, for a credential of session S:

| Request | Accepted? |
|---|---|
| `spawn` with `parent` = S (`parent_handle` = the credential) | yes: S is the parent's position |
| `resume`, `steer`, `cancel`, `close`, tree operations on a strict descendant of S | yes |
| `mailbox/ack` of S | yes: ack authority belongs to the parent's position (C1 §3.17) |
| tree `cancel` with node S | yes: its targets are S's descendants only (C1 §3.18) |
| tree `close` with node S, plain `close`/`cancel`/`resume`/`steer` of S | no: S's own position |
| anything on S's ancestors, siblings or another tree | no |
| any of the above while S has no running turn | no: `invalid_handle` |

The rule adds one lookup to the existing ancestor walk (at most three
sessions and the root) and one in-memory turn-state read. The error stays
`invalid_handle`.

**Rotation and revocation.** A new credential per lane. The registry entry
is dropped and the file deleted when the lane ends (idle retirement, close,
the session's tree close, daemon stop). At daemon start the `mcp/`
directory is emptied before admission opens: credentials of a previous run
are void with the memory that held them. There is no time-based rotation;
the running-turn condition bounds use to the agent's own turns.

**Never in the transcript.** The agent sees tool names, its own arguments
and VIA's results; results and errors never contain handles or
credentials (§3). The credential reaches the agent's context only if the
agent reads the file with a shell tool (§6.5).

### 6.3 Scope rule (both modes)

Before a request, the server classifies the target:

- the node itself: allowed for reads, `delegate`, `mailbox` (with ack), a
  tree `cancel`; any other mutation is `out_of_scope`;
- a session or turn: allowed if the session is a strict descendant of the
  node. For a root node: the session's `root` equals the node. For a
  session node at depth d: the target's depth is greater than d and its
  ancestor at depth d is the node, found by following `parent` through
  `status` reads (at most three);
- anything else, including another root: `out_of_scope`.

In injected mode the daemon enforces the same rule for mutations
independently (§6.2); the server's check gives the better error and covers
reads, which C1 leaves unauthenticated (C1 P3). The read rule is hygiene,
not a boundary: a same-user process can call C1 directly.

### 6.4 Keyed retries across lanes

A child handle is derived from the authority (§3.2), and the spawn's retry
identity hashes `parent_handle` (C1 §3.2). A retry of `delegate` with the
same `key` under a newer credential (a later lane) is therefore
`idempotency_conflict`, which tells the agent the spawn exists; `children`
finds it. Within a lane, and in standalone mode with a stable handle,
retries replay.

### 6.5 Same-user limitation

The credential file, like any handle file, is readable by every process of
the user (C1 §2's trust boundary). A full-bound agent can read it, or run
the `via` CLI directly; the credential constrains only callers limited to
it (ownership §10.2). What injection guarantees is the default path: the
agent's VIA tools act only on its subtree, under the tree's bounds, and only
while its turn runs.

## 7. Socket ceiling

The daemon keeps 32 client sockets (decision record §3.5). Server rules
that keep MCP use proportional to agents actually inside a call: no idle
connection, one request at a time per server, blocking reads in steps of at
most 30 s on fresh connections, and pre-`hello` retry of a refused
connection (§2.2).

**Measurement (C1 change).** `daemon/status` gains `sockets: {limit,
in_use, refused}`: `refused` counts connections closed for want of a slot
since the daemon started. The roadmap's M1 test fills the slots and checks
that a server's call waits and then succeeds when one frees; M3 and M5
record the peak `in_use` of their live runs.

## 8. Per-adapter injection (part B)

### 8.1 Common

- **C2 change.** The launch input gains `delegation: Option<{exe,
  credential_file, tool_timeout_ms}>`; `exe` is the daemon's own executable
  path resolved at daemon start. An adapter that receives it adds one MCP
  server named **`via_session`** (a name distinct from a standalone server
  the user may have called `via`) with command `exe` and arguments
  `["mcp", "--credential-file", <path>]`, and nothing else: no environment,
  no prompt text.
- **Capability.** Each route declares `params.delegation`: `native` where
  §8.2–§8.5 inject it, `unsupported` with a reason elsewhere. Core refuses
  `delegation: true` on an `unsupported` route (§6.2).
- **Inherited configuration.** Injection is not an inherited category and
  does not change any category's requested or effective state (C2 §6.2).
- **Evidence.** When the vendor reports that the injected server did not
  load (§8.2, §8.3), the turn's envelope and `status` carry the warning
  `delegation_unavailable` with the vendor's reason; the turn is not
  failed (the agent may not need to delegate).
- **Process tree.** The injected server is the vendor's child, inside the
  vendor's process group, so Host's group cleanup and leftover report cover
  it as any tool child.
- **Reachability.** VIA injects only into vendors it launched (invariant
  11). The server reaches the daemon over the user-only Unix socket named
  in its credential file; on a sandboxed route the sandbox must allow that
  connection (§8.3).

### 8.2 Claude Code (`claude-cli`): first

| Item | Mechanism | Status |
|---|---|---|
| Add a server per launch | `--mcp-config '<json>'` with `{"mcpServers":{"via_session":{"type":"stdio","command":…,"args":[…],"timeout":660000}}}`; "Load MCP servers from JSON files or strings" | **verified** (CLI reference) |
| Tools present at the first turn | with `-p`, Claude waits for `--mcp-config` servers to connect, up to `MCP_TIMEOUT` (30 s), v2.1.221+ | **verified** (CLI reference) |
| Tools callable under `dontAsk` | `--tools` does not affect MCP tools; add `mcp__via_session__*` to `--allowedTools` (allow globs need a literal `mcp__<server>__` prefix) | **verified** (CLI reference, permissions) |
| MCP requested off (`--strict-mcp-config`) | "Only use MCP servers from `--mcp-config`": the injected server stays, the user's are excluded | **verified** (CLI reference) |
| MCP on (default): user servers load alongside | the distinct name `via_session` leaves nothing to resolve against a user server called `via` (Claude merges same-named servers by scope precedence; how `--mcp-config` ranks is not documented); a user-configured standalone `via mcp` refuses under the guard (§2.2) | duplicate-by-name rule **verified** (MCP docs); `--mcp-config` rank **unverified** and avoided; guard is VIA's (L-A2) |
| `--restricted` mode | restricted "loads only managed settings and `--settings`"; whether `--mcp-config` servers still load is not stated | **unverified**: live check L-C2 |
| Load failure visible | `system/init` lists `mcp_servers` with status and reports a skipped `--mcp-config` entry in `mcp_server_errors` | **verified** (MCP docs); VIA reads it for §8.1's warning |
| Long calls | per-server `timeout` is the hard wall limit; stdio idle window 30 min; non-interactive runs do not auto-background calls | **verified** (MCP docs) |
| Caller cannot override | `vendor_args` already reserves the `mcp*` and `allowed-tool*` prefixes (Claude packet §4) | **verified** (packet) |
| Initialize era Claude speaks | not stated | **unverified**: live check L-A1 |

Bounds: the Claude route admits only `full` (C1 §4.2), so no sandbox stands
between the server and the socket.

### 8.3 Codex (`codex-app-server`): after probe P-C

| Item | Mechanism | Status |
|---|---|---|
| Per-thread configuration | `thread/start` and `thread/resume` take `config: object` (free-form) | **verified** (app-server JSON schema generated by the installed binary) |
| Server entry fields | `mcp_servers.<id>.command`, `args`, `env`, `cwd`, `tool_timeout_sec` (default 60), `startup_timeout_sec` (default 10), `default_tools_approval_mode` (`auto`, `prompt`, `writes`, `approve`), `required` | **verified** (Codex MCP docs and configuration reference) |
| Entry VIA sends | `config: {"mcp_servers": {"via_session": {command, args, "tool_timeout_sec": 660, "default_tools_approval_mode": "approve"}}}` on every `thread/start` and `thread/resume` of the session | design |
| A per-thread entry starts a server for that thread only, never for other threads on the same app-server | not documented | **unverified**: probe P-C1 |
| The server can reach the daemon's Unix socket under `read_only` and `workspace_write` (`network: false`) | whether Codex sandboxes MCP server processes is not documented | **unverified**: probe P-C2 |
| `approve` lets calls run under `approvalPolicy: "never"`, with no approval request | documented values only | **unverified**: probe P-C3 |
| `thread/resume` applies the entry again after lane retirement | not documented | **unverified**: probe P-C4 |
| Load failure visible | `mcpServer/startupStatus/updated` (seen live on 0.160.0, Codex packet §4) | per-thread shape **unverified**: P-C1 |
| Server sharing | the entry is not a launch setting, so it stays out of `config_hash` (P11): sessions with and without delegation share a server | design |

The checked Codex version is 0.160.1; the schema above came from the
installed 0.169.0. P-C runs on the version qualified at the time.

### 8.4 OpenCode (`opencode-serve`): refused

`params.delegation`: `unsupported`, reason "one OpenCode server serves every
VIA session and its MCP servers are server-wide". Evidence (docs): servers
live under `mcp.servers` in configuration, and the server API adds them with
`POST /mcp`, for the whole server; no per-session MCP server is documented.
Per-session permission rules could hide other sessions' tools, but every
session's credential would sit in one server's process tree, and VIA never
calls OpenCode's MCP endpoints (OpenCode packet, OC12b). Revisit with a
per-session mechanism.

### 8.5 Pi (`pi-rpc`): refused

`params.delegation`: `unsupported`, reason "Pi's MCP support is an
extension; a per-launch server needs a VIA-written extension". Evidence:
Pi 1.0.2's help (`-ne` disables built-in extensions, explicit `-e` paths
still load) and Pi's docs (the built-in `mcp` extension reads `mcp.json` in
the agent directory and trusted projects; a per-session server needs
`pi.registerMcpServer` from an extension; default exposure is code mode).
VIA's driver never writes Pi's private agent directory (Pi packet §4.2),
and loading the built-in extension would load that directory's
`mcp.json`. Revisit with an owner decision on shipping an extension file.

## 9. Versions

- **C1.** The server is a C1 client of `api_version` 1 and sends the
  binary's own version; a daemon of another version is `version_mismatch`
  (standalone: the CLI's idle-restart rule; injected: the error). All C1
  changes here are additive within v1 (C1 §1 "Evolution").
- **MCP.** Negotiated per §2.1, independent of C1. Adding the 2026-07-28
  revision later changes the handshake, not the tools.
- **Tools.** Tool names and their meaning are stable. Changes are additive:
  new optional input members, new result members, new tools. A change that
  would break a caller gets a new tool name. Clients ignore unknown result
  members, as C1 callers do.

## 10. Changes by layer

| Layer | Part A (M1–M3) | Part B (M4–M6) |
|---|---|---|
| C1 | `daemon/status.sockets` | `spawn.delegation`; receipt and `status` `delegation`; `params.delegation`; handle check rule (§6.2); warning `delegation_unavailable` |
| Core | none | credential registry, mint at lane open, revoke at lane end, auth rule |
| Store | none | none: `delegation` is a member of the session's frozen `params` JSON (runtime §6 `sessions.params`); no column, table or index; v11 unchanged |
| Runtime | socket counter | `<runtime>/mcp/` directory, its start sweep |
| C2 / adapters | none | launch input `delegation`; Claude argv; Codex thread `config`; OpenCode and Pi declare `unsupported` |
| CLI | `via mcp` subcommand | `--delegation` on `via spawn`; `via mcp --credential-file` |

## 11. Limitations

- Same-user processes can read handles and credential files (§6.5).
- The read scope is applied by the server only (§6.3).
- A keyed `delegate` retried after its lane rotated is `idempotency_conflict`
  (§6.4).
- No capacity reservation for waiting parents (§5.5).
- OpenCode and Pi agents cannot be injected (§8.4, §8.5).
- `initialize`-era MCP only (§2.1).
- The standalone guard reads parent pids on Linux; macOS needs its own
  process-table read when macOS ships (invariant 7).
- An injected server whose binary was replaced on disk after the daemon
  started answers `version_mismatch` until the daemon restarts.

## 12. Live checks

Run with the live-check models (`.repo-context/verification.md`): Claude
Haiku, Codex `gpt-6-luna`.

| Id | Check | Slice |
|---|---|---|
| L-A1 | Claude Code (`claude -p --mcp-config`) and Codex (`-c mcp_servers.via…` on `codex exec`) as clients of a standalone server on a root: `initialize` version each sends, tool listing, a `delegate`, `wait` past 60 s with progress, `mailbox` ack, `close` of the child; peak `sockets.in_use` | M3 |
| L-A2 | The guard: a VIA-spawned Claude child whose user configuration lists a standalone `via mcp` gets `not_authorized` from it | M3 |
| L-C1 | Injected Claude parent (depth 1, `max_depth` 2) delegates a Claude child, waits in its turn, reads the result; credential absent from the vendor transcript, VIA's evidence folder and Store | M5 |
| L-C2 | The same under `harnesses.claude.restricted` and with MCP requested off | M5 |
| P-C1–P-C4 | Codex per-thread server, sandbox reachability per bound, `approve` under `never`, re-application at `thread/resume` (§8.3) | probe before M6 |
| L-X1 | Injected Codex parent delegates a Codex child in `full` and each limited bound that P-C2 admits | M6 |
