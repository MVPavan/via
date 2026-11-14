# VIA MCP server (`via mcp`)

Status: proposed design, revision 1, 2026-11-13 (bead via-o7k). Revision 1
applies the first review (`54c1d6ec`). Decision and owner questions:
`docs/brainstorms/mcp-decision.md`; build plan:
`docs/workstreams/mcp/roadmap.md`. Once a slice lands, its C1 parts move into
`docs/specs/via-api-v1.md`, its runtime parts into
`docs/specs/runtime-contracts.md` and its adapter parts into
`docs/specs/adapter-contract.md` and the vendor packets; until then this file
is the source.

M1 (bead via-o7k.1) built §1–§5, §6.1, §6.3 and §7 for the read tools:
`daemon/status.sockets` is now in C1 §3.14, the server's bounds in runtime
§8, and the user text in `docs/usage.md`. As built, a line that is not
JSON at all is answered `-32700` (JSON-RPC's parse error) rather than
`-32600`, and §2.2's 4 MiB queue bound counts each queued call's whole
request line, which is never less than its arguments. Its first review
(rv-mcp-m1) added §2.1's output rule, §2.3's Store check and
`daemon_unreachable` reason `other_store`, and §5.3's ordering rules;
round 2 made the Store check an exchange of its own with the gate before
every exchange (§2.3); round 3 drained the restart's `daemon/stop` too and
answers an unsent mutation at D `daemon_unreachable` (§3.6, §5.3), and fixed §2.1's and §5.3's stdout rules (exact
bounds, writer failure, cancellation up to the first accepted byte).
Its critical review (crit-mcp-m1) wrote stdout directly, with the
cancellation checked just before the line's first `write` (§5.3), had the auto-started
daemon reaped (§2.3), and checked request and cancellation params
(§2.1).

M2 (bead via-o7k.2) built the mutating tools: §3.2, §3.3, §3.8, the
drain of a mutation of §5.3 and §6.3's self-target rule; C1 and the
runtime contract gain nothing but runtime §8's note on queued arguments,
and `docs/usage.md` the user text. As built: the HMAC key of §3.2 is the
authority's text (`h_…`) as given; `bound` takes C1's object form `{mode,
extra_write_dirs?, network?}` and `instructions` the text, sent as C1's
`{text}`; `deadline_ms` and `force_after_ms` take at most 600,000; a `key`
given with a plain `cancel` or `close` is `invalid_params` naming `key`
rather than ignored; a `close` naming a root (the node or another) is
`out_of_scope`; a plain `cancel` with `wait` has the deadline of §2.2's
tree `cancel` with `wait`; and an `auto` whose reply is missing names the
method in flight, `steer` or `resume`, in `outcome_unknown`.

**Rule for every choice below: the smallest mechanism that lets an agent
delegate through VIA without gaining authority or bounds.** "C1 §n" refers
to `docs/specs/via-api-v1.md`, "ownership §n" to `docs/specs/ownership.md`.

Part A (standalone, §1–§5, §6.1, §6.3, §7) is ready to implement. Part B
(injection, §6.2, §6.4–§6.5, §8) needs a focused design review of §6.2's
authorization gate against each mutation path before M4 (roadmap, gate
B-AUTH).

## 1. Model

| Term | Meaning |
|---|---|
| **Server** | One `via mcp` process: an MCP server on stdio and a C1 client of the user's daemon. It serves one MCP client (one agent). |
| **Node** | The root or session the server acts for, fixed at start. It must be a root or a session in a tree: a session outside every tree has no subtree and cannot be a parent (C1 §3.2), so the server refuses every call with `not_authorized`, `data.reason: "not_in_tree"`. |
| **Authority** | The secret the server presents to C1: in **standalone** mode a handle the user gave it (the node's or an ancestor's, C1 §2); in **injected** mode a delegation credential the daemon minted for the node (§6.2). |
| **Scope** | Reads of the node and its descendants (with `capabilities`' named exceptions, §6.3); mutations of strict descendants; and three node operations: spawning a child under the node, acknowledging the node's mailbox, cancelling the node's subtree. Never a mutation of the node itself, its ancestors or anything outside its subtree. |
| **Standalone mode** | `via mcp --node <r_…\|s_…> [--handle-file F]`, configured by a person in an MCP client (part A). |
| **Injected mode** | `via mcp --credential-file F`, started by a VIA-spawned agent from configuration VIA put in that agent's launch (part B). |

```text
agent ──stdio MCP──▶ via mcp ──C1 over the user-only socket, one request at a time──▶ daemon
                      (node, authority)                                                 (Core checks authority)
```

The server holds no durable state. Everything it reports is read from the
daemon at call time. Recovery after a lost response, an MCP cancellation or
a server restart rests on caller-supplied keys (§4.3).

## 2. Transport and lifecycle

### 2.1 MCP framing and protocol

- **Framing:** MCP stdio transport: newline-delimited JSON-RPC 2.0 on
  stdin and stdout, UTF-8. stderr carries diagnostics only. JSON depth and
  node limits follow C1 §1.
- **Frame liveness.** A line must be complete within 10 s of its first
  byte, and at most 1 MiB (C1's request bound). A longer line is discarded
  up to its newline, still within those 10 s, and answered with JSON-RPC
  `-32600` (`id: null`); serving continues. A line that is not complete by
  then (stalled, or oversized with no newline in time) cannot be
  resynchronized: the server writes one `-32600` (`id: null`) and shuts
  down as at stdin EOF (§5.3), exit 1.
- **Protocol era:** the `initialize` handshake. Supported versions:
  `2025-11-25` and `2025-06-18`. The reply carries the client's requested
  version when supported, else `2025-11-25`. A `server/discover` request
  (the 2026-07-28 revision's probe) is answered `-32601` so that dual-era
  clients fall back to `initialize`. A modern-only client fails; that is a
  revisit condition (decision record §7).
- **Capabilities:** `tools` (`listChanged: false`) only. No resources,
  prompts, sampling, elicitation, logging or tasks.
- **Requests served:** `initialize`, `ping`, `tools/list`, `tools/call`.
  Any other request (it has an `id`) gets `-32601`; a request before
  `initialize` gets `-32600`. `params` that are not an object get
  `-32602`, and so does an `initialize` without `protocolVersion`,
  `capabilities` (an object) or `clientInfo` with a string `name` and
  `version`; the server then stays uninitialized.
- **Notifications** (no `id`) **never get a response.** Served:
  `notifications/initialized`, `notifications/cancelled` (§5.3). Any other
  notification, and a malformed or unmatched cancellation, is ignored. A
  cancellation is malformed unless its `params` is an object whose
  `requestId` is a string or number, whose `reason`, when given, is a
  string, and whose `_meta`, when given, is an object.
- **Server info:** `{name: "via", version: <binary version>}`. No
  `instructions` text (owner question Q2).
- **End:** stdin EOF shuts the server down at once (§5.3); exit 0.
- **Output never holds back serving.** stdout and stderr are queues that
  the server never waits on; their writers drain them. A client that stops
  reading stdout therefore delays no deadline, cancellation, EOF or framing
  failure. stdout holds at most 1,024 lines and 16 MiB, the line being
  written included (each line keeps its share until written or dropped);
  past either, the client has stopped reading while it keeps writing, and
  the server ends (exit 1). A stdout write that fails (the reader is gone)
  also ends the server, exit 1, whether or not stdin is still open.
  stderr holds 64 lines; past that a line is dropped and counted,
  and the count is written before the next line that fits. Input is taken
  ahead of a running call's reply (so a cancellation already received
  applies first), but at most 16 frames in a row before the running call
  is polled again, and the queue's deadlines are checked before every
  frame: a flood of input holds back neither.

### 2.2 Admission and the call deadline

- **Admission.** A `tools/call` is admitted when its line is parsed. Each
  admitted call gets **one monotonic deadline D**, fixed at admission:
  - blocking reads (`wait`; `mailbox` and `events` with `wait_ms` > 0):
    admission + the tool's bound (`timeout_ms` or `wait_ms`), except a
    `mailbox` that also acknowledges (§3.6);
  - other reads and `send`, `delegate`, plain `cancel`, tree `cancel`
    without `wait`, `mailbox` with `ack_through` and no `wait_ms`:
    admission + 30 s;
  - `close`, and `cancel` with `wait` (plain or tree): admission + the
    request's own `deadline_ms` or `force_after_ms` (C1 defaults when
    absent) + 30 s.
  Queue residence, scope reads, connect, `hello`, retries and the reply all
  count against D. D bounds **the caller's answer** only; a drain that
  outlives it and shutdown are §5.3's.
- **Queue.** Calls run one at a time (§2.3), in admission order. At most 8
  calls wait behind the running one, holding at most 4 MiB of arguments in
  total. A call past either bound is answered at once with the tool error
  `server_busy` and never queued. A queued call whose D passes before it
  starts (behind a running call or a drain) is answered `expired` at D,
  for every tool, blocking reads included: nothing was sent and nothing
  was read. Cancellations are read and applied while calls queue or run
  (§5.3).

### 2.3 Daemon connection

- **Per request.** Each C1 request opens a connection, sends `hello`
  (`api_version: 1`, `client_version` = the binary's version, `client:
  "via-mcp"`), sends the request, reads the reply and closes. No connection
  is held while idle; a blocking read is a series of bounded requests
  (§5.1).
- **One at a time.** At most one C1 request is in flight per server
  process, including a request still being drained after its call was
  cancelled or timed out (§5.3). So one server holds at most one daemon
  socket while it runs (§5.3 for shutdown).
- **Socket path.** Standalone: the CLI's resolution (`VIA_RUNTIME_DIR`,
  runtime §6.1). Injected: the absolute path in the credential file (§6.2).
- **Starting the daemon.** Standalone: as the CLI does (auto-start, and the
  CLI's idle-restart on `version_mismatch` when the Store path matches).
  A daemon the server started, also one whose startup a call gave up on,
  is waited for by a thread of its own, so that its exit (idle, or a
  restart) leaves no zombie; the server never stops it, and it outlives
  the server. Injected: never; a missing daemon is `daemon_unreachable`.
- **After every `hello`**, before anything else is sent on the connection:
  the guard (§2.4), with `hello`'s `daemon_pid`, or the socket peer's pid
  when `hello` names none (a `version_mismatch` reply), so that no restart
  traffic precedes it. Then, as the CLI (`client.rs` `request_within`), a
  normal `hello` is followed by the **Store check**, `daemon/status` on
  the same connection: a daemon whose `store_path` is not this state
  directory's Store gets no request, and the call is `daemon_unreachable`
  with `data.reason: "other_store"`. The request then follows on that
  connection. The Store check is an exchange of its own: a read the
  daemon does not watch, so once sent it is drained to its reply on
  cancellation or at D like any unwatched read (§5.3), whatever the
  requested method is. So is a mismatched daemon's `daemon/stop`: a
  mutation the daemon does not watch, drained to its reply once sent.
  Before each exchange of a call (`daemon/stop`, the Store check, the
  requested method), and before reconnecting after a restart's stop, the
  server checks the call's cancellation and D: after either, nothing more
  is sent and no connection is opened.
- **Refused connections.** A connection closed before the `hello` reply
  (no free socket slot, or a stopping daemon) is retried with backoff
  (100 ms doubling to 2 s) while D allows, then answered
  `daemon_unreachable`, `data.reason: "no_socket"`. Only `hello` is
  retried (§4.3). Retry is best effort: the daemon admits whichever
  connection finds a free slot (`try_acquire_owned`, no queue), so a
  newcomer can lose to existing pollers every time (§7).
- **Logging.** stderr lines name the tool, the C1 method and the error
  kind. Never a handle, credential, prompt, instructions, result text or
  environment value.

### 2.4 Standalone guard: a heuristic, not a boundary

The problem (decision record §3.4): VIA's Claude and Codex children load
the user's MCP configuration by default, so a standalone server the user
configured for themselves would also start inside every worker, holding the
user's handle. The guard stops that **accidental** inheritance in the
common cases. It is not a security boundary: any same-user process can read
the handle file, run the CLI, or start `via mcp` in a way that evades the
guard (C1 §2's trust model).

A standalone server refuses every call with `not_authorized` when either
of these holds, checked at every `hello`:

1. **Marker.** Its own environment contains `VIA_PROCESS_MARKER`, which
   Host sets in every vendor environment and which children inherit where
   the vendor passes its environment on (C2 §4.2). The server tests the
   name's presence only: the value is never read into a log, compared,
   sent or kept. Reading one's own environment is outside invariant 1's
   exception, which concerns other processes' environments.
   `data.reason: "under_via_agent"`.
2. **Ancestry.** Walking its parent chain (`/proc/<pid>/stat` field 4,
   never environments or command lines) meets the connected daemon's
   `daemon_pid` (from `hello`), or a process whose executable is the same
   file as its own (`stat` of `/proc/<pid>/exe` and `/proc/self/exe`:
   device and inode), which covers VIA's anchor process under any daemon
   and runtime directory of this build. `data.reason: "under_via_agent"`.

**The walk** reads each ancestor's `stat` (readable without a ptrace
access check) and, for the executable rule, its `exe` link, which needs
one (proc_pid_exe(5)). Per ancestor:

- `exe` unreadable (`EACCES`, `EPERM`: another user's process such as
  `sshd` or `sudo`, or the user's own non-dumpable processes such as
  `systemd --user` and ssh agents): **not a match; the walk goes on** to
  its parent. VIA's own daemon and anchor run as the user and stay
  dumpable (VIA never changes that: the code makes no `prctl` call), so their
  `exe` is readable to the same user; continuing, rather than stopping at
  the first such ancestor, also finds a VIA anchor above an `sudo` or a
  non-dumpable wrapper.
- `stat` unreadable or gone (the process exited, or `/proc` is mounted
  with `hidepid`): **the walk ends**.
- The walk also ends at pid 1 (or 0) and after 4,096 steps.

**A walk that ends without a match is never a refusal.** The guard is a
heuristic (above): where the parent chain cannot be read, it has found
nothing and the marker (rule 1) still applies. So a legitimate standalone
client under protected ancestors (an SSH login, `sudo -u`, a desktop
session) is served. Injected servers skip the guard.

**What it does not catch:** a worker whose vendor drops the environment
for MCP servers (Codex forwards only allowed variables, per its `env_vars`
setting; whether the marker passes is unverified for every vendor) **and**
whose server was reparented away from VIA's processes (an intermediate
process exited, a subreaper outside VIA adopted it), sits below an
ancestor whose `stat` cannot be read, or was started by a VIA binary other
than this file (an upgrade replaced the file) under a daemon other than
the connected one; deliberate evasion; and macOS until it has
its own process-table read (invariant 7). Users who need certainty switch
inherited MCP servers off for workers where the route can: Claude
`harnesses.claude.inherit.mcp_servers: off` (`--strict-mcp-config`,
verified); Codex has no switch (Codex packet §4).

## 3. Tools

Each tool's input schema is a JSON Schema object with
`additionalProperties: false`. "Node" means the server's node; "scope"
means §6.3. `key` is 1–62 printable ASCII characters (0x21–0x7E; two more
are kept for §3.3's suffixes). Results are returned twice, per MCP:
`structuredContent` (the object) and one `text` block (its JSON). Handles
and credentials never appear in any result or error.

| Tool | Input (required **bold**) | C1 | Result | Scope | Annotations |
|---|---|---|---|---|---|
| `capabilities` | `harness?` | `models`; `status` of the node and its root; `daemon/status` | §3.1 | read, with §6.3's exceptions | read-only |
| `delegate` | **`key`**, **`prompt`**, **`cwd`**, **`model`**, `harness?`, `instructions?`, `bound?`, `effort?`, `output_schema?`, `wall_ms?`, `idle_ms?`, `max_steps?`, `label?` (M4 adds `delegation?`) | `spawn` with `parent` = node | §3.2 | node (spawn under it) | not read-only |
| `send` | **`key`**, **`session`**, **`prompt`**, `mode?` (`queue` default, `steer`, `auto`), `expect_turn?` (steer only), `effort?`, `bound?`, `output_schema?`, `wall_ms?`, `idle_ms?`, `max_steps?` (queue only) | `resume` or `steer` | §3.3 | strict descendant | not read-only |
| `status` | `target?` (node by default) | `status` | C1 §3.7 result | read | read-only |
| `children` | `target?` (node by default), `state?`, `label?`, `limit?`, `cursor?` | `list` with `parent` (and `label`) | C1 §3.10 page | read | read-only |
| `wait` | **`target`**, `tree?`, `timeout_ms?` | `status` once, then `wait`; or tree `wait` | §3.4 | read | read-only |
| `result` | **`turn`**, `max_text_bytes?` | `result` | §3.5 | read | read-only |
| `mailbox` | `after?`, `limit?`, `wait_ms?`, `ack_through?` | `mailbox/ack` (if `ack_through`), then `mailbox` of the node | C1 §3.16 page + cursor | node | not read-only |
| `events` | **`target`** (session or turn), `after?`, `limit?`, `types?`, `wait_ms?` | `events` | §3.7 | read | read-only |
| `cancel` | **`target`**: a turn address `s_…/N` for a plain cancel; with `tree: true` the node or a strict descendant session, and then **`key`**; `force_after_ms?`, `wait?` | `cancel` | C1 §3.5 or §3.18 result | strict descendant; tree cancel also of the node | destructive |
| `close` | **`session`**, `tree?`, `mode?`, `deadline_ms?`; with `tree: true` **`key`** | `close` | C1 §3.6 or §3.18 result | strict descendant | destructive |

Not exposed: `describe` (a `delegate` refusal is free of side effects and
names the same reasons), `root/open` (a new root would be outside the
server's scope), `logs`, `daemon/stop`, `prompt_file`, `instructions.path`,
`vendor`, `vendor_args`, `require`, `allow_untested`.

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

The node is always in a tree (§1), so `root` and `limits` are never null.
`can_delegate` is `depth < max_depth` (a root has depth 0). `models` can
start discovery processes as C1 `models` does (each within 20 s); a harness
that fails discovery is listed with its status and never fails the call.

### 3.2 `delegate`

Maps to `spawn` with `parent` = node, `parent_handle` = the server's
authority, `idempotency_key` = `key`, and the given parameters
(`wall_ms`/`idle_ms` as `deadlines`). Nothing is filled from the node: `cwd`
and `model` are required, `bound` is sent only when given (an omitted bound
under a restrictive governing bound is refused `bound_exceeds_parent`,
`dimension: "unstated"`, C1 §4.3), and the child inherits no transcript,
instructions, model or handle (ownership §9).

- **Child handle, standalone.** `h_` + base64url, unpadded, of
  HMAC-SHA-256(authority, `"via-mcp-child\0" + node + "\0" + key`), keyed
  by the authority's text: C1 §2's form. The same authority and key give the same handle, so a
  repeated `delegate` sends a byte-identical spawn and replays its receipt
  (C1 P4). The handle is never stored or returned. Like any child handle it
  authorizes the child **and its descendants** (C1 §2); anyone holding the
  standalone authority can recompute it, which gives them nothing their
  ancestor handle did not already give.
- **Child handle, injected.** None is sent: Core mints it (§6.2).
- **Result:** `{session, turn, state, parent, root, depth, route,
  effective, warnings, key}` from the receipt. A `label` the caller sets
  lets `children` find the child later (§4.3), best effort.

### 3.3 `send`

- `queue`: `resume` with `op_key` = `key + "/q"` and the per-turn
  parameters given (an omitted one inherits, C1 P5). Result
  `{delivered_as: "queued", turn, state, queue_position, effective,
  warnings, key}`.
- `steer`: `steer` with `text` = `prompt`, `expect_turn`, `op_key` =
  `key + "/s"`. Result `{delivered_as: "steered", turn, delivery, key}`.
- `auto`: the keyed steer first; only on a refusal that delivered nothing
  (`no_active_turn`, `unsupported_verb`, or `steer_failed` with
  `data.delivery: "none"`) the keyed resume. Any other steer outcome is
  returned as is; an uncertain delivery is never followed by a resume. A
  repeated `auto` call replays the stored steer outcome and then the
  stored receipt.
- **Per-turn parameters** (`effort`, `bound`, `output_schema`, `wall_ms`,
  `idle_ms`, `max_steps`) are accepted with `queue` only. With `steer` or
  `auto` they are the tool error `invalid_params` naming the first one,
  before anything is sent: a steer cannot apply them (C1 §3.4 takes text
  only), and a requested narrower bound must never be silently dropped
  into a running wider turn (invariant 10). `expect_turn` is accepted with
  `steer` only.

### 3.4 `wait`

`target` is a turn address or a session id (turn wait), or, with `tree:
true`, the node or a strict descendant session (tree-settled wait).
`timeout_ms`: default 30,000, at most 600,000.

- **One concrete turn.** A bare session id is resolved once, before the
  loop, to its latest turn number from one `status` read (C1 §3.7
  `turns`); every step then waits on that address `s_…/N`. A successor
  admitted meanwhile is never waited on instead.
- Turn results: `{turn, terminal: true, envelope_summary: {state,
  revision, failure_class, stop_reason}}`, or `{turn, terminal: false,
  timed_out: true}` after a C1 `wait` answered `wait_timeout` (it carries
  no detail, so none is invented; `status` gives it).
- Tree results: C1's settled snapshot with `settled: true`, or `{settled:
  false, timed_out: true, queued, running}` from the last `wait_timeout`'s
  `data` (C1 §3.8).

A timed-out wait is a normal result, not a tool error. A result is only
ever built from a C1 `wait` reply; a call that got none (never started, or
no reply before D, the session's resolution included) is §5.1's error.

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

**Acknowledging and waiting in one call** (`ack_through` and `wait_ms` >
0). The wait budget counts from admission, as for any blocking read, and
the acknowledgement consumes it: the page loop ends at P = admission +
`wait_ms`. The answer deadline is D = max(P, admission + 30 s), so the
ack keeps a mutation's 30 s under a short `wait_ms`. If the ack's reply
arrives at or after P, one page read with `wait_ms: 0` follows, within D.
An ack refusal ends the call with that error and no page read; an ack
sent with no reply before D is `outcome_unknown` (`method: "mailbox/ack"`;
repeating it is safe, the cursor only moves forward). At D before the ack
was sent (its connection still in `hello`, a restart or the Store check,
§2.3) nothing was asked, and the call is `daemon_unreachable`.

### 3.7 `events`

`events` (C1 §3.11) of a session or turn in scope. With `wait_ms` (default
0, at most 600,000) each step sends `after` = the previous step's
`next_after`, which advances past filtered-out events (C1 §3.11), so a long
filtered history is scanned once, not repeatedly. The result is the first
page with events, or the last empty page, with its `next_after`, `more` and
`earliest_seq` as C1 returned them. The node's children's completions are
the `mailbox`'s; `events` is for one session's lifecycle records.

### 3.8 `cancel` and `close`

- Plain `cancel` takes a **turn address**, never a bare session: C1 resolves
  a bare session afresh on each call (running, else latest), so a repeat
  after a lost reply could cancel a successor turn. With a concrete
  address, a repeat finds the same turn and gets `already_terminal` or the
  same order; no key is needed.
- Tree `cancel` (`tree: true`) targets the node or a strict descendant
  session; `key` is its `op_key` (C1 §3.18).
- Plain `close` of a strict descendant needs no key: C1 `close` is
  idempotent and a repeat returns the stored result (C1 §3.6). Tree `close`
  of a strict descendant takes `key` as its `op_key`. Closing the node is
  out of scope: an injected agent never closes itself, and a standalone
  server never closes its root (the person does, with the CLI).
- A plain `close` of a session with open children is `children_open`, as
  in C1.

## 4. Errors

### 4.1 Protocol errors (JSON-RPC `error`)

Only for messages the server cannot treat as a tool call: a malformed
request envelope (no `name`, `arguments` not an object), an unknown tool
name, a request method of §2.1 not served, a request before `initialize`,
`params` of §2.1's wrong shape, an invalid frame (§2.1). Codes `-32600`,
`-32601`, `-32602`.

### 4.2 Tool execution errors (`isError: true`)

Everything else, including arguments that fail the tool's input schema, is
a tool result with `isError: true`, `structuredContent: {error: {kind,
message, data}}` and the same as text, so the model can correct itself
(MCP tools, error handling).

| Kind | Cause |
|---|---|
| `invalid_params` | the arguments fail the tool's schema or §3's rules (a missing `key`, per-turn parameters with `steer`/`auto`, a bare session for plain `cancel`); `data.field` names the first; or the daemon's own `invalid_params` with its `data` |
| any other C1 `data.kind` (C1 §8.1) | the daemon's refusal, passed through with its `data` (for example `bound_exceeds_parent`, `tree_limit`, `invalid_handle`, `children_open`, `queue_full`, `steer_failed`, `idempotency_conflict` as `invalid_params` kind2) |
| `out_of_scope` | §6.3's rule refused the target before any C1 request; `data: {target, node}` |
| `daemon_unreachable` | no connection, no `hello` reply, or (for a read) no reply before D; `data.reason`: `no_daemon`, `no_socket`, `no_reply`, or `other_store` (the daemon uses another Store, §2.3) |
| `outcome_unknown` | a mutation was sent and its reply did not arrive before D, or the connection failed after sending; `data: {method, key}` (`key` absent for plain `cancel` and `close`, which are repeated as they were) |
| `server_busy` | the call queue is full (§2.2) |
| `expired` | the call's D passed before it started (§2.2); nothing was sent |
| `not_authorized` | the server has no usable authority: the node is not in a tree, the guard (§2.4), an unreadable handle or credential file; `data.reason` |

Not errors: an envelope whose state is `failed`, `cancelled` or `unknown`
(the call succeeded; the turn failed); a timed-out `wait`; an empty
`mailbox` or `events` page.

### 4.3 Keys, recovery and no resend

- **One rule for keys.** Every mutation that C1 does not already make
  idempotent takes a caller-supplied `key`, required: `delegate`, `send`,
  tree `cancel`, tree `close`. The server never generates one: a key the
  caller never received (the response was lost, the call cancelled, the
  server restarted) could not be used to recover. Plain `cancel` (on a turn
  address), plain `close` and `mailbox` acks are idempotent or monotonic in
  C1 and take none.
- **Recovery promise.** Repeating a mutation with the same arguments, the
  same `key` and **the same authority** returns its original outcome:
  after `outcome_unknown`, an MCP cancellation, a lost MCP response or a
  server restart. In standalone mode the authority is the user's handle,
  so the promise holds for as long as the key is kept (C1 §3, §3.18). In
  injected mode the authority rotates per lane, which narrows it (§6.4).
- **No resend.** The server sends a mutation once per call; only `hello`
  is retried (§2.3). Repeats are the caller's.
- **Reconciliation, best effort.** `idempotency_conflict` means the key
  was used before with other arguments or another authority; it does not
  say what that request did, and C1 lists no spawn keys. `children` with
  `label` (C1 `list` filters by it) and `status` show what exists now.
  Labels are optional and not unique, so a match does not prove which
  request made a child, and **no match does not prove that none did**:
  it never licenses resubmitting under a new key (the first request may
  still be in flight). Callers that want a match to identify its request
  give each `delegate` a label unique to it.

## 5. Long-running calls

### 5.1 The loop

`wait`, and `mailbox` and `events` with `wait_ms` > 0, loop until their
end E: E = D (§2.2), except an acknowledging `mailbox`, where E = P
(§3.6).

1. Send one C1 blocking read on a fresh connection with its own bound
   b = `min(30,000 ms, E − now − 1 s)`, floored at 0 (the second covers
   connect, `hello` and the reply): `wait` with `timeout_ms`, or
   `mailbox`/`events` with `wait_ms`. **The first step is always sent**
   once the call starts, so a short positive bound sends b = 0: one read
   that C1 answers at once. A later step is sent only while b ≥ 1 s.
2. A terminal, settled or non-empty reply ends the loop and is the result.
3. Otherwise close the connection, carry the cursor forward (`events`:
   `after` = `next_after`; `mailbox`: `after` = `next_after`), send a
   progress notification if one was asked for (§5.2), and repeat.

**Results by case**, for every blocking tool:

| Case | Result |
|---|---|
| Never started: D passed while queued (§2.2) | tool error `expired`; nothing was sent or read |
| Started, but no read of the tool's own C1 method replied before D (no daemon, no socket slot, or a reply that did not come; for a bare-session `wait`, also a resolution that did not complete) | tool error `daemon_unreachable`, `data.reason`: `no_daemon`, `no_socket` or `no_reply`. A read is safe to repeat. For an acknowledging `mailbox` whose ack was answered, `data.acked_through` carries the ack's result |
| At least one reply | the last one: turn `wait` `{turn, terminal: false, timed_out: true}`; tree `wait` `{settled: false, timed_out: true, queued, running}`; `mailbox` the last page with its `next_after`; `events` the last page as C1 returned it (C1's own cut read is the empty page at `after` with `more: true`, C1 §3.11) |

### 5.2 Progress

If the `tools/call` request carried `_meta.progressToken`, the server sends
`notifications/progress` after each step that ended without a result, the
last one included:
`progress` = elapsed ms since admission (increasing), `total` = D −
admission, and a short `message`: for tree waits the last `queued` and
`running` counts, otherwise the elapsed time only; never ids, prompts or
text. No token, no notifications. Progress does not extend Claude Code's
per-server wall-clock `timeout` (its docs); it can reset idle timers.

### 5.3 Cancellation, draining and shutdown

The daemon treats a closed connection in two ways (`server/dispatch.rs`
`handle_client`, `watches_peer`; `server/serving.rs`): for the
**peer-watched** requests (`wait`; `events` and `mailbox` page reads whose
C1 `wait_ms` is above 0, `long_polls()` in `api.rs`; and a tree `cancel`
or `close` once accepted) closing releases the waiter and the socket slot
at once; **every other request** (the reads `status`, `list`, `result`,
`models`, `daemon/status`; `events` and `mailbox` page reads sent with
`wait_ms` 0 or absent, which includes the default non-blocking calls, the
b = 0 first step of §5.1 and the follow-up read of §3.6; every mutation, including
`mailbox/ack` and a tree operation's acceptance) runs to its end whatever
the connection does, and holds its slot until then. `models` alone can
take 20 s (`intake.rs` `DISCOVERY_BOUND`).

**Cancellation.** On `notifications/cancelled` for an admitted call the
server sends no response for it (MCP cancellation): no line of the call
is queued after it, and a line already queued is dropped if the
cancellation comes before the writer's last check of it, also when the
call has ended meanwhile. The server writes its stdout descriptor
directly, from a thread, with no buffer of its own; for a call's line
the writer waits until stdout reports room (`poll`), then checks the
call's cancellation, then makes the line's first `write`. That check is
the boundary: a cancellation applied after it does not stop the line.
Once the first `write` began, the line is finished, since a partial line
would break the framing of every later one. The same holds for the server's own answer
to a call (`expired`, `server_busy`, `invalid_params` or a refused
envelope): a cancellation of its id drops it while stdout holds it. A
cancelled call sends no further C1 exchange (§2.3); one whose reply is
ready together with its cancellation takes the cancellation. Then:

- **queued:** the call is dropped; nothing was sent;
- **a peer-watched read running:** the server closes the connection;
- **any other exchange running** (an unwatched read, a mutation, or the
  Store check before any method): the server keeps the connection and
  **drains** the reply, discarding it; nothing is sent after it.
  Closing early would free no slot, and the next call's connection would
  be a second socket. A mutation's caller learns the outcome by repeating
  the call (§4.3).

Admission moves on to the next queued call only once the connection is
closed or the drain has ended, so one server holds one socket while it
runs. A tree `cancel` or `close` is drained whole (its acceptance is not
peer-watched, and the server cannot see when it ends); with `wait`, that
holds the server until the tree settles or its own `force_after_ms` or
`deadline_ms` acts, so
agents that want to keep working send it without `wait` and call `wait`
with `tree`.

**D and a drain are separate.** D bounds the caller's answer (§2.2): when
it passes during a running call, the call is answered at once
(`outcome_unknown` for a mutation that was sent, `daemon_unreachable` for
one not yet sent, §5.1's table for a read) and its
request is handled as for a cancellation. A reply first seen at D loses to
D; a transport failure seen at D keeps its own reason (`no_socket`). No
exchange is started at or after D: a Store check that replies at D is
followed by no requested method. A drain then lasts until the
daemon replies or closes the connection; the server sets no timer on it.
Each C1 request is bounded by the daemon's own limits (`close`, C1 §3.6,
can outlast its own `deadline_ms` while a lane drains). While a drain
runs, queued calls still expire at their own D, so no caller waits past
its D.

**Shutdown** (stdin EOF, or an unresyncable frame, §2.1). The server
answers nothing more, closes any daemon connection at once, and exits
(0, or 1 after a framing failure), without waiting for a drain. At EOF
nothing more is written; after a framing failure the lines already queued,
its `-32600` last, get at most 1 s to reach stdout. That keeps
exit bounded and **does not withdraw a request already sent**: the daemon
reads the complete request line and serves an unwatched request to its
end even after the peer closes (`handle_client` dispatches before it
writes), and a tree operation's acceptance runs to its end. Only the
reply is lost; the caller recovers by repeating (§4.3). A request whose
line was not completely written is discarded by the daemon as a partial
line and never runs. The daemon keeps that slot until its handler
returns; the server is gone, so its one-socket rule no longer applies.

### 5.4 Client time limits

| Client | Per-call limit (vendor docs) | What VIA does |
|---|---|---|
| Claude Code | per-server `timeout`, else `MCP_TOOL_TIMEOUT`; stdio idle window 30 min. Non-interactive runs do not move long calls to the background unless `CLAUDE_AUTO_BACKGROUND_TASKS=1` is set | injected: `timeout: 660000`; VIA's Claude launch environment is a short allow-list of captured names that does not include that variable (`claude/launch.rs` `env_list`, its test `environment_is_the_allow_list`), so it is absent from the **initial launch environment** only. Claude's settings `env` applies at startup and during a session (settings reference) and can set it; VIA does not read the user's settings (invariant 1), so it cannot rule that out. Whether such a backgrounded injected call breaks a turn, and whether a vendor-supported control exists to pin it off, is an M5 item before Claude injection ships. Standalone: the person's own environment decides; the docs tell them to set `timeout` above the largest `timeout_ms` used |
| Codex | `tool_timeout_sec` 60 | injected: `tool_timeout_sec: 660`. Standalone docs: raise it, or keep bounds ≤ 50,000 ms |
| OpenCode | execution 12 h | not injected (§8.4) |
| Pi | per-server `timeout` | not injected (§8.5) |

Every tool's default bound (30 s) fits each client's default.

### 5.5 Waiting inside the parent's own turn

An agent that calls `wait` or a blocking `mailbox` waits inside its own
turn. On a per-turn route (Claude, Pi) that turn holds a harness-process
slot, and its children need slots too (ownership §6.1). VIA reserves no
capacity (owner question Q3). Every wait is bounded per call; a tree wait
that times out returns `queued` and `running`, so `queued > 0` with
`running = 0` tells the agent its children are waiting for a slot.
`capabilities` reports the slot limit and use. Codex sessions with the same
server key share one slot (runtime §8), but sessions with different launch
settings (for example `vendor_args`) get different servers, each with its
own slot (`codex/launch.rs`), so a Codex parent and its child share a slot
only when their launch settings match.

## 6. Authority

### 6.1 Standalone

The person gives the node and its handle, or an ancestor's: `--handle-file
F` (read once at start, then kept in memory) or `VIA_HANDLE`. There is no
stdin source: stdin is the MCP transport. Putting the handle in an MCP
client's `env` writes it into that client's configuration file; the
documentation recommends the file. The daemon checks the handle on every
mutation exactly as for the CLI (C1 §2); the server additionally applies
§6.3, since an ancestor's handle given with a deeper node would otherwise
reach outside that node's subtree.

### 6.2 Injected: the delegation credential (part B; gate B-AUTH)

**Opt-in (C1 change).** `spawn` gains `delegation?: bool` (default
`false`; session scope, frozen; part of the retry identity; absent in old
rows means `false`; on `resume` `invalid_params` kind2
`session_scope_on_resume`). With `true`, checked after key replay with the
other current-state checks:

- the session must be a child in a tree: else `invalid_params`,
  `data.field: "delegation"`, `data.reason: "not_in_tree"`;
- its depth must be below the root's `max_depth`: else the same with
  `data.reason: "max_depth"`;
- its route must declare `params.delegation` `native`: else
  `invalid_params` naming `delegation` and the route, as an unsupported
  `max_steps` is refused (C1 §4.2).

Support is declared per route, never per bound: a route qualifies for
every bound it admits or declares `unsupported` (§8.3). The receipt's
`effective` and `status` gain `delegation`.

**Minting.** When Core opens the session's lane (the first dispatch, and
every reopen after idle retirement or a restart), it mints a credential:
256 random bits in C1 §2's handle form. It keeps `SHA-256(credential) →
session` in the lane's in-memory **delegation gate** (below), writes the
file, and passes the file's path in the adapter's launch input (§8.1).

**The file.** `<runtime dir>/mcp/<random>.json`, directory 0700, file 0600
(coding-style §6), written before the launch that names it:

```json
{"v":1,"node":"s_b4…","socket":"/…/via.sock","credential":"h_…"}
```

Its path is the only part that reaches vendor configuration.

**Which requests a credential of S can authenticate.** The handle check
(C1 §2) runs as today, against the target's hash and then each ancestor's,
nearest first. A credential of S authenticates only at S's position:

| Request | Authenticates? |
|---|---|
| `spawn` with `parent` = S (as `parent_handle`; `handle` must then be absent, see "Child handles") | yes |
| `resume`, `steer` (with `op_key`, required), `cancel`, `close`, tree operations on a strict descendant of S | yes |
| `mailbox/ack` of S | yes |
| tree `cancel` with node S | yes (its targets are S's descendants, C1 §3.18) |
| tree `close` with node S; plain `close`, `cancel`, `resume`, `steer` of S | no |
| anything on S's ancestors, siblings or another tree | no |

A credential-authorized `steer` without `op_key` is `invalid_params`
naming `op_key`: its acceptance must be a durable intent (below).

**Child handles.** A `spawn` authorized by a credential must omit `handle`
(else `invalid_params` naming `handle`). Core mints a random handle for the
child, stores its hash as for any child, and discards it: no one ever holds
it, and the child stays controllable through its ancestors' handles and,
while live, S's credential. So no authority that outlives the credential
is created through it, whichever client presents it; the retry identity of
such a spawn has no child handle in it.

**The delegation gate: the authorization linearization point.** Each lane
with a credential has one in-memory gate: `{credential hash, open turn N or
none, in-flight uses}`.

1. **Open.** When S's turn N's submission transaction commits (the point
   that makes it `running`, C1 §3.18 "Submission gate"), the lane sets the
   gate's open turn to N.
2. **Use.** A credential-authenticated mutation is checked against the gate
   early (with the other handle checks, so C1's error order is unchanged)
   and then **acquires a use** immediately before its acceptance section,
   re-checking that the hash matches and a turn is open. It holds the use
   through its **acceptance point** and releases it after:

   | Mutation | Acceptance point |
   |---|---|
   | `spawn`, `resume` | the receipt transaction's commit |
   | `steer` (keyed) | the intent commit |
   | plain `cancel` | the order's publication, or the queued turn's cancelled commit |
   | plain `close` | the commit of admission `closing` |
   | tree `cancel`, tree `close` | the intent row's commit (acceptance, C1 §3.18) |
   | `mailbox/ack` | the cursor's commit |

   A request that fails to acquire is `invalid_handle`.
3. **Close.** Before the lane commits any terminal of turn N (natural end,
   cancel, close, deadline, Store-failure resolution, shutdown), it clears
   the open turn, so no new use can start, then waits until in-flight uses
   reach zero, then commits the terminal. Lane end, session close and
   daemon stop also close the gate and drop the hash; the file is deleted.

**Linearization.** A credential-authorized mutation is accepted exactly
when it acquired a use. Every acquisition precedes the gate's close, and the
close precedes the terminal commit of the turn that opened it. So no
mutation authorized by S's credential is accepted after S's turn N ends, or
after the lane that minted the credential ends; and a use acquired while
turn N runs cannot carry into turn N+1, since the gate re-opens only for a
new submission.

**Liveness.** A use is held only across its own acceptance section: one
admission-lock section and Store transaction, or one in-memory order
publication. None of these waits for S's turn to end. The closer waits
holding no lock a use can need (Core's admission lock, other lanes' locks,
the Store writer). A latched Store fails a use's transaction at once,
which releases it. Gate B-AUTH confirms this against each path in the
table, with a pause seam between early check and acquisition and another
inside the hold, for every mutation.

**Accepted work continues.** Revocation stops new authority only. Children
spawned, turns queued, orders sent and tree operations accepted before the
close continue under their own owners (ownership §8), as a turn accepted
under a bound keeps it (invariant 14).

**Rotation and revocation.** A new credential per lane; at most one turn
of the lane can use it at a time. At daemon start the `mcp/` directory is
emptied before admission opens: credentials of a previous run are void with
the memory that held them.

**Never in the transcript.** The agent sees tool names, its own arguments
and VIA's results; results and errors never contain handles or credentials
(§3). The credential reaches the agent's context only if the agent reads
the file with a shell tool (§6.5).

### 6.3 Scope rule (both modes)

Before a request, the server classifies the target:

- the node itself: allowed for reads, `delegate`, `mailbox` (with ack) and
  a tree `cancel`; any other mutation is `out_of_scope`;
- a session or turn: allowed if the session is a strict descendant of the
  node. For a root node: the session's `root` equals the node. For a
  session node at depth d: the target's depth is greater than d and its
  ancestor at depth d is the node, found by following `parent` through
  `status` reads (at most three);
- anything else, including another root: `out_of_scope`.

**Exceptions:** `capabilities` also reads the node's root's `status` (the
tree's limits, ceiling and deadline) and daemon-wide `models` and
`daemon/status` (catalog and capacity). They carry no other session's
prompts or results.

In injected mode the daemon enforces the mutation rule itself (§6.2); the
server's check gives the better error and covers reads, which C1 leaves
unauthenticated (C1 P3). The read rule is hygiene, not a boundary: a
same-user process can call C1 directly.

### 6.4 Keyed retries across lanes (injected mode)

Every keyed C1 mutation's retry identity contains the hash of the handle
it presented (`spawn`'s `parent_handle`, the `handle` of `resume`, `steer`,
`close` and tree operations; C1 §3.2, §3.18, ownership §2). A repeat under
a newer credential (a later lane of S) is therefore
`idempotency_conflict` for every keyed tool: `delegate`, `send`, tree
`cancel`, tree `close`. Within one lane, repeats replay. A lane changes only
between turns of S, so a repeat inside the same turn always replays; a
repeat in a later turn reconciles through `children` and `status` (§4.3).

### 6.5 What the guarantees cover

The credential file, like any handle file, is readable by every process of
the user (C1 §2's trust boundary). A full-bound agent can read it, or run
the `via` CLI directly. What part B guarantees, for **any** client
presenting the credential, is §6.2's: authority only over S's subtree and
the three node operations, only while S's turn runs, and no lasting
authority created through it. What it does not guarantee: isolation from
same-user processes acting outside VIA (ownership §10.2).

## 7. Socket ceiling

The daemon keeps 32 client sockets; admission is opportunistic (a slot is
taken by whichever connection finds one free, `server/serving.rs` `admit`).
Server rules that keep MCP use proportional to agents inside a call: no
idle connection; one request at a time per server, including drains; a
blocking read in steps of at most 30 s on fresh connections; pre-`hello`
retry, best effort, within the call's deadline (§2.3).

**One assumed workload, not a bound.** One coordinator with a standalone
server, children on Claude under the default `harness_processes.limit` of
8, all waiting at once: about 8 + 2 sockets. The populations that add up
independently: injected servers inside a call (per-turn routes: at most
the configured `harness_processes.limit`, which a user can raise; Codex:
the active turns on every Codex server key, with no admission cap per
server; Codex's 32-turn figure is a qualification, not a limit, runtime
§8); standalone servers inside a call (one per configured agent); CLI and
SDK clients. Many Codex agents waiting at once, or a raised slot limit, can
reach 32.

**Measurement (C1 change in part A).** `daemon/status` gains `sockets:
{limit, in_use, refused}`: `refused` counts connections closed for want of
a slot since the daemon started. M1 tests contention; M3 and M5 record the
peak `in_use` of their live runs. A refusal seen in normal use is the
revisit trigger (decision record §7).

## 8. Per-adapter injection (part B)

### 8.1 Common

- **C2 change.** The launch input gains `delegation: Option<{exe,
  credential_file, server_name, tool_timeout_ms}>`; `exe` is the daemon's
  own executable path resolved at daemon start. An adapter that receives
  it adds one stdio MCP server named `server_name` with command `exe` and
  arguments `["mcp", "--credential-file", <path>]`, and nothing else: no
  environment, no prompt text.
- **Server name: per session.** `via_<session id>` (for example
  `via_s_7f3k9q2mzr4c`). User and project configuration cannot plausibly
  define it in advance (60 random bits), so no vendor precedence rule has
  to be qualified, and Claude's allow rule names exactly that server.
  Agents find the tools by their descriptions, not by a fixed name.
- **Capability.** Each route declares `params.delegation`: `native` where
  §8.2–§8.5 inject it, `unsupported` with a reason elsewhere.
- **Inherited configuration.** Injection is not an inherited category and
  does not change any category's requested or effective state (C2 §6.2).
- **Load failure after start** (the vendor reports the injected server did
  not load): the warning `delegation_unavailable` with the vendor's reason
  on the envelope and `status`; the turn runs (the agent may not need to
  delegate). **Refusal at startup** (the vendor exits before its handshake
  because of injection, §8.2): the turn fails as any pre-handshake exit.
- **Process tree: unverified.** Whether the vendor starts the server in its
  own process group is not documented (Claude documents only the signals
  it sends a stdio server on disconnect). Host's group cleanup covers the
  server only if it shares the vendor's group. M5 and M6 measure pid, pgid
  and survival after normal completion, cancel, vendor crash and (Codex)
  server retirement. A server outside the group is left for the leftover
  report (C2 §4.2) and its credential is already revoked; if one is seen,
  ownership of its cleanup is decided then.
- **Reachability.** VIA injects only into vendors it launched (invariant
  11). The server reaches the daemon over the user-only Unix socket named
  in its credential file; on a sandboxed route the sandbox must allow that
  (§8.3).

### 8.2 Claude Code (`claude-cli`): first

| Item | Mechanism | Status |
|---|---|---|
| Add a server per launch | `--mcp-config '<json>'` with `{"mcpServers":{"via_s_…":{"type":"stdio","command":…,"args":[…],"timeout":660000}}}` | **verified** (CLI reference: JSON files or strings) |
| Tools present at the first turn | with `-p`, Claude waits for `--mcp-config` servers, up to `MCP_TIMEOUT` (30 s), v2.1.221+; a server with a cached tool list skips the wait; waiting does not guarantee a connection | **verified** (CLI reference) |
| Tools callable under `dontAsk` | `--tools` does not affect MCP tools; add `mcp__via_s_…__*` to `--allowedTools` (allow globs need a literal `mcp__<server>__` prefix) | **verified** (CLI reference, permissions) |
| MCP requested off (`--strict-mcp-config`) | only `--mcp-config` servers load, so the injected one stays | **verified** (CLI reference) |
| Handshake readback | today the check removes every `mcp__` tool only when MCP servers are not requested off (`claude/driver.rs` `LaunchFacts.mcp`, `claude/normalize.rs`); under MCP off the injected tools would fail it as `ReadbackDiffers("tools")`. M5 tracks the injected server separately: under MCP off, exactly the `mcp__<server_name>__` tools are allowed besides the expected set; with MCP on, as today | design (M5) |
| Refusal cache | the recipe key (`claude/launch.rs` `recipe_key`) gains injection presence (not the per-session name), so a refusal caused by injection is cached only for injecting launches, and vice versa | design (M5) |
| Managed MCP policy | with a deployed `managed-mcp.json`, Claude exits at startup on a workstation when given `--mcp-config` ("You cannot dynamically configure MCP servers when an enterprise MCP config is present"), and with `--strict-mcp-config` too | **verified** (managed-MCP docs). VIA never reads managed configuration (invariant 1), so it learns of this only by the exit: the turn fails `submit_failed` before acceptance, with `failure.data.reason: "vendor_exit_before_init"` and the stderr evidence file; the caller spawns without `delegation`. Managed policy is preserved. The same exit already applies to today's MCP-off switch |
| `--restricted` mode | restricted "loads only managed settings and `--settings`"; whether `--mcp-config` servers still load is not stated | **unverified**: live check L-C2 |
| Load failure visible | `system/init` lists `mcp_servers` with status and reports a skipped `--mcp-config` entry in `mcp_server_errors` | **verified** (MCP docs) |
| Long calls | per-server `timeout` is a hard wall limit; stdio idle window 30 min; §5.4 on backgrounding | **verified** (MCP docs) |
| Caller cannot override | `vendor_args` reserves the `mcp*` and `allowed-tool*` prefixes | **verified** (Claude packet §4, `claude/plan.rs`) |
| Initialize era Claude speaks | not stated | **unverified**: L-A1 |

Bounds: the Claude route admits only `full` (C1 §4.2), so no sandbox stands
between the server and the socket.

### 8.3 Codex (`codex-app-server`): only if probe P-C passes in full

| Item | Mechanism | Status |
|---|---|---|
| Per-thread configuration | `thread/start` and `thread/resume` take `config: object` (free-form) | **verified** for 0.169.0 (schema generated by the installed binary); the checked version is 0.160.1, so P-C runs on the qualified version |
| Server entry fields | `mcp_servers.<id>.command`, `args`, `env`, `cwd`, `tool_timeout_sec` (default 60), `startup_timeout_sec` (default 10), `default_tools_approval_mode` (`auto`, `prompt`, `writes`, `approve`), `required` | **verified** (Codex MCP docs, configuration reference) |
| Entry VIA sends | `config: {"mcp_servers": {"via_s_…": {command, args, "tool_timeout_sec": 660, "default_tools_approval_mode": "approve"}}}` on every `thread/start` and `thread/resume` of the session, with that lane's credential path | design |
| P-C1 per-thread isolation | the entry starts a server for that thread only; another thread on the same app-server neither sees its tools nor starts it | **unverified** |
| P-C2 sandbox reachability | the server reaches a Unix socket under every bound Codex admits (`read_only`, `workspace_write` with `network:false`, `full`) | **unverified** |
| P-C3 approval | `approve` runs calls under `approvalPolicy: "never"` with no approval request | **unverified** |
| P-C4 re-application | `thread/resume` after lane retirement starts the server with the new entry (new credential path), and the old lane's server is gone or unusable | **unverified** |
| Load failure visible | `mcpServer/startupStatus/updated` (seen live on 0.160.0, Codex packet §4) | per-thread shape **unverified** (P-C1) |
| Server sharing | the entry is not a launch setting, so it stays out of `config_hash` (P11) | design |

**Disposition.** Codex declares `params.delegation` `native` only if P-C1
to P-C4 all pass, P-C2 for every bound Codex admits. Any failure keeps it
`unsupported`, with the failing probe as the reason. Bound-sensitive
support (for example `full` only) is not designed: it would need a
bound-dependent check at spawn **and** at every resume, since a resume can
change the bound (C1 §3.3). Revisit only if the owner wants it after a
P-C2 failure.

### 8.4 OpenCode (`opencode-serve`): deferred, mechanism unverified

`params.delegation`: `unsupported`, reason "no per-session MCP server on
OpenCode's shared server". Evidence (OpenCode V2 MCP docs): MCP servers
come from configuration (`mcp.servers`); one OpenCode server can have many
directories open, each connecting to every configured MCP server on its own
(optionally pooled). Connections are per directory, not per session: two
VIA sessions in one directory would share a server and a credential, and
the configuration that defines servers is the project's or the server's,
not a session's. The `POST /mcp` endpoint seen earlier is from the V1 API
docs and is not evidence for the 2.x route VIA runs (2.0.22, 2.2.5). VIA
never calls OpenCode's MCP endpoints (OpenCode packet, OC12b). Revisit with
a documented per-session mechanism on the qualified 2.x version.

### 8.5 Pi (`pi-rpc`): deferred, owner decision

`params.delegation`: `unsupported`, reason "per-launch MCP on Pi needs a
VIA-shipped extension". Evidence: Pi 1.0.2's help (`-ne` disables
discovered and built-in extensions; explicit `-e` paths still load) and
Pi's docs (the built-in `mcp` extension; a per-session server is
registered by an extension with `pi.registerMcpServer`; default exposure is
code mode). A VIA-shipped extension file passed with `-e` would not need a
write to Pi's private agent directory, but shipping and qualifying an
extension (its code, the built-in `mcp` extension it needs, exposure,
invariant 4's packaging) is a decision of its own. Revisit with that owner
decision.

## 9. Versions

- **C1.** The server is a C1 client of `api_version` 1 and sends the
  binary's own version; a daemon of another version is `version_mismatch`
  (standalone: the CLI's idle-restart rule; injected: the error). All C1
  changes here are additive within v1 (C1 §1 "Evolution").
- **MCP.** Negotiated per §2.1, independent of C1.
- **Tools.** Names and meaning are stable. Changes are additive: new
  optional input members, new result members, new tools. A change that
  would break a caller gets a new tool name.

## 10. Changes by layer

| Layer | Part A (M1–M3) | Part B (M4–M6) |
|---|---|---|
| C1 | `daemon/status.sockets` (the only one) | `spawn.delegation`; receipt and `status` `delegation`; `params.delegation`; credential authentication and the gate (§6.2); credential spawns omit `handle`; credential steers need `op_key`; warning `delegation_unavailable` |
| Core | none | the delegation gate, mint at lane open, revoke at lane end, Core-minted child handles |
| Store | none | none: `delegation` is a member of the session's frozen `params` JSON (absent = `false`); no column, table or index; v11 unchanged |
| Runtime | socket counter | `<runtime>/mcp/` directory and its start sweep |
| C2 / adapters | none | launch input `delegation`; Claude argv, handshake readback and refusal key; Codex thread `config` if P-C passes; OpenCode and Pi declare `unsupported` |
| CLI | `via mcp` (standalone) | `--delegation` on `via spawn`; `via mcp --credential-file` |

## 11. Limitations

- Same-user processes can read handles and credential files (§6.5).
- The standalone guard is a heuristic with named gaps (§2.4).
- The read scope is applied by the server only (§6.3).
- Injected keyed repeats replay only within a lane (§6.4).
- No capacity reservation for waiting parents (§5.5).
- Socket admission is not fair; retry is best effort (§2.3, §7).
- A cancelled request the daemon does not watch (an unwatched read, a
  mutation, a tree operation with `wait`) holds the server until its reply
  (§5.3).
- Injected Claude calls may be backgrounded where the user's settings set
  `CLAUDE_AUTO_BACKGROUND_TASKS=1` (§5.4); M5 decides.
- OpenCode and Pi agents cannot be injected (§8.4, §8.5); Codex only after
  P-C.
- Claude under a deployed managed MCP configuration cannot run a
  delegation session (§8.2).
- `initialize`-era MCP only (§2.1).
- An injected server whose binary was replaced on disk after the daemon
  started answers `version_mismatch` until the daemon restarts.

## 12. Live checks

Run with the live-check models (`.repo-context/verification.md`): Claude
Haiku, Codex `gpt-6-luna`.

| Id | Check | Slice |
|---|---|---|
| L-A1 | Claude Code (`claude -p --mcp-config`) and Codex (`codex exec -c mcp_servers.via…`) as clients of a standalone server on a root: the `initialize` version each sends (or a `server/discover` probe), tool listing, a `delegate`, `wait` past 60 s with progress, `mailbox` ack, `close` of the child; peak `sockets.in_use`; tool-description token cost | M3 |
| L-A2 | The guard: a VIA-spawned Claude child and a Codex child whose user configuration lists a standalone `via mcp` get `not_authorized`; record which rule fired (marker or ancestry), which tells whether each vendor passes the marker | M3 |
| L-C1 | Injected Claude parent (depth 1, `max_depth` 2) delegates a Claude child, waits in its turn, reads the result; credential absent from the vendor transcript, VIA's evidence folder and the Store; the server's pid, pgid and survival after normal end, cancel and a killed vendor | M5 |
| L-C2 | The same under `harnesses.claude.restricted` and with MCP requested off | M5 |
| P-C1–P-C4 | Codex per-thread server, sandbox reachability per bound, `approve` under `never`, re-application at `thread/resume` (§8.3) | probe before M6 |
| L-X1 | Injected Codex parent delegates a Codex child in each admitted bound; the server's pgid and survival after server retirement | M6 |
