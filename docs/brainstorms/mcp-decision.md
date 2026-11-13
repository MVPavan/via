# VIA MCP server: standalone first, injection on the caller's opt-in

Status: proposed 2026-11-13 (bead via-o7k, design pass). Awaiting review and
the owner's decisions in §8. Design: `docs/specs/mcp.md`; build plan:
`docs/workstreams/mcp/roadmap.md`. It answers next-phase plan §7.2 item 7
(`via mcp` over stdio: tools over C1, injection into VIA-spawned agents, a
scoped per-session credential checked at execution, a reachability
decision for shared servers) and takes over the 32-socket question from the
subscription design (`docs/brainstorms/subscription-decision.md` on
`wt/sub-design`, S2).

## 1. Question

VIA's callers drive it through the CLI, `via serve --stdio` or a thin SDK.
An agent can delegate through VIA today only by running the `via` CLI from
a shell tool, as the coordination skill does
(`skills/via-coordinator/SKILL.md`). The plan asks for an MCP server so that
agents get typed tools, and for that server to be injected into the agents
VIA itself spawns, so that they too delegate through VIA under the ownership
rules (`docs/specs/ownership.md`).

The plan's item has two parts that can ship separately:

- **(A) a standalone `via mcp`** that any MCP-capable agent can be
  configured to run, acting with a handle its user gives it;
- **(B) automatic injection into VIA-spawned children,** with a credential
  VIA mints for each one.

What does each part need, what is the smallest useful first slice, and which
parts of (B) are required by invariant 14 and the authority model?

## 2. Requirements

- **Ownership in Core, policy with the caller** (invariant 14). Whether a
  child may delegate, and what it delegates, is policy. VIA never chooses a
  harness, model, prompt or bound for a child and never decides to delegate.
- **Delegation cannot widen bounds or authority.** Core already refuses a
  receipt whose bound exceeds any governing bound (C1 §4.3). An agent must
  also never gain authority over anything outside its own subtree: not
  itself, its parent, its siblings or other trees.
- **Authority is checked when each call executes,** by the daemon, not by
  the agent's process (plan §7.2 item 7; ownership §2).
- **Credentials stay out of transcripts, events, envelopes, logs, the Store
  and vendor configuration** (C1 §2 and §9; invariant 1 for vendor
  credentials). The daemon stores only handle hashes.
- **Vendor configuration is per launch.** VIA never edits the user's vendor
  configuration files and never reads them (invariant 1, vendor packets §4).
- **Own vendor servers only** (invariant 11), and a server shared by many
  sessions must not expose one session's tools or credential to another.
- **Declared support, named refusals** (invariant 3). A route that cannot
  inject says so.
- **One static binary** (invariant 4): the MCP server is a `via` subcommand.
- **Simple first, measure later.** No mechanism for an unobserved problem.

## 3. Analysis

### 3.1 What (A) needs

| Need | Source | New in VIA? |
|---|---|---|
| MCP stdio server: `initialize`, `tools/list`, `tools/call`, `ping`, cancellation, progress | MCP 2025-11-25 (legacy `initialize` era) | new subcommand, client side only |
| Tool → C1 method mapping, error mapping | C1 §3, §8 | client side only |
| Authority: a node (root or session) and its handle, from a file or `VIA_HANDLE` | C1 §2 ancestor handles, ownership §2 | none: C1 already accepts a root's handle for its whole tree |
| Long calls (`wait`, mailbox long-poll) inside vendor tool timeouts | C1 §3.8, §3.16 (`wait_ms` ≤ 30 s) | client-side loop of bounded C1 calls |
| A guard so that VIA-spawned children do not inherit it (§3.4) | found in this pass | client side |

(A) needs **no C1, Core, Store or adapter change.** It is a C1 client like
`via serve --stdio`.

### 3.2 What (B) needs, required versus optional

| Part | Required by | Why |
|---|---|---|
| The caller opts each child in (`spawn` `delegation: true`), default off | invariant 14 (when to delegate is policy); invariant 10 (nothing changes silently) | VIA must not decide that an agent may delegate |
| The child is in a tree and below the root's `max_depth` | ownership §1, §6.2 | only tree sessions can own children; with the default `max_depth` 1 a child cannot have children, so delegation would be inert |
| A **VIA-minted** credential per session, not the caller's handle | C1 §2: the daemon stores only hashes, so it cannot hand the caller's handle to a launch after a restart or a reopen; and the caller's handle authorizes the session itself | the agent needs authority over its subtree, and only that |
| Scope = strict subtree of the session (plus spawning under it, acking its own mailbox, cancelling its subtree) | invariant 14, ownership §10.2 | the agent must not resume, steer, cancel or close itself, its ancestors or its siblings |
| Checked by the daemon at execution | plan; ownership §2 ("authority is checked when each request executes") | an agent process cannot be trusted to scope itself |
| Child bounds checked against every ancestor and the ceiling | invariant 14; C1 §4.3 | **already built** (O3): the receipt check needs nothing new |
| No context inheritance: `delegate` takes explicit `cwd`, `model`, bound | ownership §9 | the tool must not default anything from the parent |
| Per-session injection on shared servers, never server-wide | invariant 11; trust between sessions | otherwise every session on a shared server sees every credential |
| Credential never in argv, env, vendor config or transcript | C1 §2, §9 | file in VIA's private runtime directory, path only in the server's arguments |

Optional, deferred by "simple first": time-based credential rotation;
per-node fan-out or depth limits (ownership §6.2 left them to this design;
the root's `max_children`, `max_depth` and 256-session bound already apply);
waking a parent and question relay (ownership §11, §12); OpenCode and Pi
injection (§3.6); a `describe` tool (a `delegate` refusal is side-effect free
and names the same reason); an MCP-server-specific Store table.

### 3.3 Is (A) alone useful today?

Partly, and it is the cheapest way to build most of (B).

- **Today's coordinator works without it.** The O6 coordinator skill drives
  roots, children, the mailbox and tree verbs through the CLI. (A) does not
  add a capability the CLI lacks.
- **What (A) adds for a human-configured agent:** typed arguments instead of
  shell quoting of prompts (prompts are the payload most likely to break a
  shell line); waits not tied to a shell tool's limit (Claude Code's Bash
  tool defaults to 2 minutes and caps at 10 out of the box; the `wait` tool
  here loops 30-second C1 calls up to its own bound); no handle files on
  command lines; structured results; agents with no shell tool at all.
- **What it shares with (B):** every tool, the error mapping, the long-call
  loop, the socket behaviour and the scope check. (B) adds only the
  credential (Core) and per-adapter injection. Building (A) first tests
  most of the server with no Core change and no vendor in the loop.

So the smallest useful first slice is (A), read tools first, then mutating
tools, then a live check with a human-configured Claude Code and Codex
(roadmap M1–M3).

### 3.4 A hazard found: inherited MCP configuration

VIA's Claude and Codex children load the user's own MCP servers by default
(`crates/via-adapters/src/config.rs` `default_inherit`; Claude and Codex
packets §4: MCP servers `on`). If the user adds (A) to their own
configuration (`claude mcp add via -- via mcp --node r_… --handle-file …`),
**every VIA-spawned Claude or Codex child loads it too**, with the user's
root handle: a worker would get authority over its coordinator's whole tree
through a tool the model sees and will use. Handles are no defence against
same-user processes that deliberately read files (C1 §2), but this would be
the default path, not a deliberate one.

The guard: in standalone mode, `via mcp` refuses to act when its own parent
chain reaches the running daemon's pid (from `hello`'s `daemon_pid`), that
is, when an agent VIA launched started it. It reads only `/proc/<pid>/stat`
parent ids, never another process's environment (invariant 1's exception
stays narrow). Injected servers carry a VIA-minted credential instead and
are not affected.

### 3.5 The 32-socket ceiling, measured

Facts: the daemon admits 32 client connections (`SOCKET_SLOTS`,
`crates/via-cli/src/server.rs`); a 33rd is closed without bytes
(`crates/via-cli/src/server/serving.rs`, `admit`). One request is in flight
per connection, and a blocking read holds its connection for its bound
(runtime §8). Global input buffers are 32 × 1 MiB.

What `via mcp` holds, by design (spec §7):

- no connection while idle: it connects per call and closes after;
- at most one connection per server process: tool calls are serialized;
- a blocking call is a loop of C1 reads of at most 30 s, each on a fresh
  connection, so a slot turns over at least every 30 s.

So MCP connections ≤ agents inside a VIA tool call at that moment. Bounds:

| Population | Upper bound | Source |
|---|---|---|
| Claude or Pi agents (per-turn processes) running at once | `harness_processes.limit`, default 8 | runtime §8 |
| Codex agents on one shared server running at once | the active-turn count; qualified to 32 per server | runtime §8, Codex packet |
| Human-configured (A) servers | one per configured agent | — |
| CLI coordinators' long-polls | one per coordinator (one mailbox per root) | subscription decision §3.1 |

With the defaults and Claude children, the worst case is about 8 + a few,
well under 32. Only many Codex agents waiting at once (more than about 25)
can reach it. Raising the constant is a one-line change costing 1 MiB of
buffer per slot; multiplexing would change C1's one-request-per-connection
rule. Neither is warranted before a refusal is observed.

**Decision:** keep 32. `via mcp` retries a refused connection before `hello`
(nothing was sent, so a retry is safe) with backoff for up to 30 s, then
returns a `daemon_unreachable` tool error. `daemon/status` gains a socket
counter (`sockets: {limit, in_use, refused}`) so the first real refusal is
visible; the roadmap's M1 test and M5 live check measure it.

### 3.6 Per-adapter injection, verified against vendor docs

| Harness | Per-launch mechanism | Verdict |
|---|---|---|
| Claude Code (`claude-cli`, per-turn process) | `--mcp-config <json string>`; `-p` waits for those servers (≤ `MCP_TIMEOUT`, 30 s) before the first turn; `--tools` does not affect MCP tools; under `dontAsk` the tools need `--allowedTools mcp__via__*`; `--strict-mcp-config` (VIA's MCP-off switch) keeps `--mcp-config` servers (docs, verified) | first injected route |
| Codex (`codex-app-server`, shared) | `thread/start` and `thread/resume` take a free-form `config` object (schema from the installed binary); `mcp_servers.<id>` takes `command`, `args`, `tool_timeout_sec` (default 60), `default_tools_approval_mode` (docs). Whether a per-thread `mcp_servers` entry starts a per-thread server, and whether a limited-bound sandbox lets it reach the daemon socket, is **unverified** | second, after a probe |
| OpenCode (`opencode-serve`, one server for all of VIA) | MCP servers are server-wide (`mcp.servers` config, or `POST /mcp`); no per-session server in the docs | refused; server-wide injection would expose every session's credential to every session |
| Pi (`pi-rpc`) | MCP is the built-in `mcp` extension, reading `mcp.json`; VIA launches with `-ne`; a per-launch server needs an extension calling `pi.registerMcpServer` (docs) | refused for now; it needs a VIA-written extension file in a profile VIA must not write |

## 4. Decision (proposed)

1. **Build (A) first:** `via mcp --node <r_…|s_…> --handle-file F` (or
   `VIA_HANDLE`), a stdio MCP server that is a C1 client and needs no change
   to C1, Core, the Store or adapters, apart from a socket counter in
   `daemon/status`. Eleven tools (spec §3): `capabilities`, `delegate`,
   `send`, `status`, `children`, `wait`, `result`, `mailbox`, `events`,
   `cancel`, `close`.
2. **One scope rule for both parts:** the server acts for one **node**.
   Mutations target strict descendants of the node, plus three node-level
   operations (spawn under it, ack its mailbox, cancel its subtree). Reads
   target the node or its descendants. The daemon enforces mutations; the
   server applies the same rule to reads, as hygiene, since C1 reads need no
   handle (C1 P3).
3. **Then (B), on the caller's opt-in:** `spawn` gains `delegation: true`
   (session scope, frozen). Core mints a **delegation credential** when it
   opens the session's lane, writes it to a 0600 file in the runtime
   directory, and passes only the file's path to the adapter's injected
   server entry. The credential is daemon memory only (its hash in a map,
   never in the Store), authenticates as an ancestor's handle for the
   session's descendants and, on the session itself, only for the three
   node operations of point 2 (so the agent can never resume, steer,
   cancel or close itself), is accepted only while the session has a
   running turn, and is revoked when the lane ends. **No Store schema
   change.**
4. **Injection per adapter:** Claude first (`--mcp-config`); Codex after a
   live probe of per-thread `config`; OpenCode and Pi declare
   `params.delegation` unsupported with a reason.
5. **Standalone servers refuse to run under a VIA-spawned agent** (§3.4).
6. **Long calls** are client-side loops of ≤ 30 s C1 reads up to the tool's
   own bound (default 30 s, at most 600 s), with MCP progress notifications
   when the client asked for them; MCP cancellation closes the call's
   connection.
7. **In-turn waiting is allowed with no capacity reservation** (settles
   ownership §6.1; owner question Q3).
8. **The 32-socket ceiling stays** (§3.5).
9. **Protocol:** hand-written on `serde_json`, MCP's `initialize` era
   (2025-06-18 and 2025-11-25); `server/discover` (2026-07-28) answers
   method-not-found so that dual-era clients fall back. No MCP SDK
   dependency: the server needs tools only, and VIA already frames JSON-RPC.

## 5. Alternatives considered

**Inject the session's own handle.** The caller generates it and the daemon
stores only its hash, so the daemon cannot supply it to a reopen or after a
restart without storing the plaintext. It also authorizes the session
itself: the agent could close itself or queue turns on itself. Rejected.

**Persist the credential (a Store column or table).** Survives restarts, but
a VIA-spawned agent's process never survives a daemon restart (P12: live
recovery is `unknown` everywhere), so there is nothing for it to serve. It
would also be the first plaintext bearer secret in the Store. Rejected.

**Server-wide injection on shared servers** (one MCP server per Codex or
OpenCode server, routing by session). One credential would cover every
session on the server, or the server would have to trust the agent to say
which session it is. Rejected; per-session or refused.

**The daemon speaks MCP itself** (on its socket or a loopback HTTP
listener). It would add a second protocol and a listener to the daemon,
reverse C1's "no network listener" (C1 §9) for HTTP, and still need a
per-session credential. A stdio subcommand keeps the daemon unchanged.
Rejected.

**An MCP SDK crate.** Brings a dependency tree and features (resources,
prompts, sampling, HTTP) VIA does not use. Revisit if the 2026-07-28
revision or tasks are needed (§7).

**No MCP; CLI and skill only.** Keeps Core unchanged but leaves agents
without a shell, and VIA-spawned agents, unable to delegate through VIA.
Kept for coordinators that prefer it; not a substitute for the plan's item.

## 6. Consequences

- C1 gains one optional `spawn` member (`delegation`), one capability entry
  (`params.delegation`), a `status` field and `daemon/status.sockets`; all
  additive within `api_version` 1. Core's handle check gains one rule.
- The C2 launch input gains an optional injected-server entry; Claude's argv
  and Codex's `thread/start`/`thread/resume` gain it when requested.
- A delegation credential is bearer authority readable by any same-user
  process that finds its file, as handles are (C1 §2). A full-bound agent
  can also run the `via` CLI directly; the credential bounds only callers
  limited to it (ownership §10.2).
- Keyed retries of an injected agent's `delegate` work within one lane;
  after the credential rotates, a retry with the same key is
  `idempotency_conflict` (spec §6.4).
- Tool descriptions enter the agent's context (owner question Q2).

## 7. Revisit when

- **The socket counter shows refusals** in normal use: raise the constant,
  or multiplex.
- **A target client speaks only the 2026-07-28 MCP revision** (no
  `initialize`): add `server/discover` and the modern lifecycle.
- **Agents need delegation on OpenCode or Pi:** a per-session MCP mechanism
  on OpenCode's shared server, or an owner decision on a VIA-written Pi
  extension.
- **Parents' turns observably end before their children** and they need
  waking (ownership §12).
- **Waiting agents starve their children of harness slots** (a tree wait
  times out with `queued` > 0 and `running` = 0 repeatedly): capacity
  reservation (ownership §6.1).
- **A per-node limit is needed** for nested delegation.

## 8. Open questions for the owner

**Q1. Scope.** Options: (a) (A) only, (B) on a trigger; (b) (A), then (B)
for Claude, then Codex after its probe; (c) everything including OpenCode
and Pi. **Recommendation: (b)**, in roadmap order M1–M6, with M4 started
only after M3's live check shows the tools work for a real agent. The plan
asked for injection; Claude's mechanism is verified in its docs and needs
no Store change; Codex needs a one-run probe first.

**Q2. Tool descriptions are not "authoring a prompt".** Invariant 14 says
VIA never authors a prompt in a session. Injected tools carry VIA-written
descriptions into the agent's context. **Recommendation:** treat them as
interface documentation, like a vendor's own tool descriptions: neutral
text saying what a tool does and what it returns, never when or whether to
delegate. The caller's prompt says that.

**Q3. In-turn waiting without capacity reservation.** An agent parent on a
per-turn route holds a harness-process slot while it waits; its children may
need one (ownership §6.1). **Recommendation:** allow it, with every wait
bounded per call, the starvation signal (`queued` children, none `running`)
in the timed-out result, and the rule "set `harness_processes.limit` above
the number of agent parents that wait at once" in the docs. Codex parents
and children share one server slot, so they cannot starve each other this
way.

**Q4. Socket ceiling.** **Recommendation:** keep 32, add the counter and
the client retry (§3.5); revisit on the first observed refusal.

**Q5. Same-user exposure of the credential file.** A full-bound child can
read its own credential file with a shell tool, as it can read any handle
file. **Recommendation:** accept, as C1 §2 accepts it for handles; the file
gives no more than the agent already has over its subtree, only while its
turn runs.
