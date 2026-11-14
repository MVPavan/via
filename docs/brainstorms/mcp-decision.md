# VIA MCP server: standalone first, injection on the caller's opt-in

Status: accepted 2026-11-14 (bead via-o7k, design pass; four review rounds
approved part A, M1–M3, for implementation, with part B gated behind
B-AUTH). Owner decisions: Q1 (b), part A, then B-AUTH, then Claude, then
Codex after its probes; Q2–Q6 as recommended in §8. Design: `docs/specs/mcp.md`; build plan:
`docs/workstreams/mcp/roadmap.md`. It answers next-phase plan §7.2 item 7
(`via mcp` over stdio: tools over C1, injection into VIA-spawned agents, a
scoped per-session credential checked at execution, a reachability
decision for shared servers) and takes over the 32-socket question from the
subscription design (`docs/brainstorms/subscription-decision.md`, S2).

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
  also never gain authority over anything outside its own subtree, nor
  authority that outlives its credential.
- **Authority is checked when each call executes,** by the daemon, at a
  defined linearization point (plan §7.2 item 7; ownership §2).
- **Recovery without resend:** a mutation whose reply was lost is learned by
  repeating it with the same key, never by sending it again unkeyed (C1 P4).
- **Credentials stay out of transcripts, events, envelopes, logs, the Store
  and vendor configuration** (C1 §2 and §9). The daemon stores only handle
  hashes.
- **Vendor configuration is per launch.** VIA never edits the user's vendor
  configuration files and never reads them (invariant 1, vendor packets §4).
- **Own vendor servers only** (invariant 11), and a server shared by many
  sessions must not expose one session's tools or credential to another.
- **Declared support, named refusals** (invariant 3).
- **One static binary** (invariant 4): the MCP server is a `via` subcommand.
- **Simple first, measure later.** No mechanism for an unobserved problem.

## 3. Analysis

### 3.1 What (A) needs

| Need | Source | New in VIA? |
|---|---|---|
| MCP stdio server: `initialize`, `tools/list`, `tools/call`, `ping`, cancellation, progress, bounded framing and admission | MCP 2025-11-25 (`initialize` era) | new subcommand, client side |
| Tool → C1 mapping, error mapping, caller-supplied keys | C1 §3, §8, P4 | client side |
| Authority: a node (a root or a tree session) and its handle, from a file or `VIA_HANDLE` | C1 §2 ancestor handles, ownership §2 | none: C1 already accepts a root's handle for its whole tree |
| Long calls inside vendor tool timeouts, one deadline per call | C1 §3.8, §3.11, §3.16 (`wait_ms` ≤ 30 s) | client-side loop of bounded C1 calls |
| A guard against inheritance by VIA-spawned children (§3.4) | found in this pass | client side |
| A socket counter, to measure §3.5 | §3.5 | **one C1 change:** `daemon/status.sockets` |

Apart from that counter, (A) changes no C1 method, Core, Store or adapter.
It is a C1 client like `via serve --stdio`.

### 3.2 What (B) needs, required versus optional

| Part | Required by | Why |
|---|---|---|
| The caller opts each child in (`spawn` `delegation: true`), default off | invariant 14; invariant 10 | VIA must not decide that an agent may delegate |
| The child is in a tree and below the root's `max_depth` | ownership §1, §6.2 | only tree sessions can own children; with the default `max_depth` 1 delegation would be inert |
| A **VIA-minted** credential per lane, not the caller's handle | C1 §2: the daemon stores only hashes, so it cannot hand the caller's handle to a reopened launch; and that handle authorizes the session itself | the agent needs authority over its subtree, and only that |
| Scope = strict subtree, plus spawn under the session, ack its mailbox, cancel its subtree | invariant 14, ownership §10.2 | the agent must not resume, steer, cancel or close itself, its ancestors or its siblings |
| **A linearization point** synchronizing authorization with revocation (spec §6.2, the delegation gate) | plan; ownership §2 | without it a request authenticated during the turn could be accepted after it (review finding 2) |
| **No lasting authority created through the credential:** Core mints and discards the handles of children the credential spawns | invariant 14 | otherwise a bearer keeps a child's handle after revocation (finding 3) |
| Child bounds checked against every ancestor and the ceiling | invariant 14; C1 §4.3 | **already built** (O3) |
| No context inheritance: `delegate` takes explicit `cwd`, `model`, bound | ownership §9 | the tool defaults nothing from the parent |
| Per-session injection on shared servers, never server-wide | invariant 11 | otherwise sessions on one server share a credential |
| Credential never in argv, env, vendor config or transcript | C1 §2, §9 | a 0600 file in the runtime directory; only its path reaches the vendor |

Optional, deferred by "simple first": time-based rotation; per-node limits;
bound-sensitive delegation support; waking a parent and question relay
(ownership §11, §12); OpenCode and Pi injection (§3.6); a `describe` tool;
an MCP-server Store table.

### 3.3 Is (A) alone useful today?

Partly, and it is the cheapest way to build most of (B).

- **Today's coordinator works without it.** The O6 coordinator skill drives
  roots, children, the mailbox and tree verbs through the CLI. (A) adds no
  capability the CLI lacks.
- **What (A) adds for a human-configured agent:** typed arguments instead of
  shell quoting of prompts; waits not tied to a shell tool's limit (Claude
  Code's Bash tool defaults to 2 minutes and caps at 10 out of the box);
  no handle files on command lines; structured results; agents with no
  shell tool at all.
- **What it shares with (B):** every tool, the error and key rules, the
  long-call loop, admission and socket behaviour, the scope check. (B) adds
  the credential and its gate (Core) and per-adapter injection.

So the smallest useful first slice is (A): read tools, then mutating tools,
then a live check with a human-configured Claude Code and Codex (roadmap
M1–M3).

### 3.4 A hazard found: inherited MCP configuration

VIA's Claude and Codex children load the user's own MCP servers by default
(`crates/via-adapters/src/config.rs` `default_inherit`; Claude and Codex
packets §4). If the user adds (A) to their own configuration, every
VIA-spawned Claude or Codex child loads it too, with the user's handle: a
worker would get authority over its coordinator's tree through a tool the
model sees and will use. Handles are no defence against same-user
processes that deliberately read files (C1 §2); this would be the default
path, not a deliberate one.

**The guard (spec §2.4) is a heuristic against that accident, not a
boundary.** A standalone server refuses when its own environment holds
`VIA_PROCESS_MARKER` (which Host sets in every vendor environment), when
its parent chain reaches the connected daemon or a process running the same
executable file (VIA's anchor). An ancestor whose executable link cannot
be read (another user's, or a non-dumpable one: `sshd`, `sudo`, `systemd
--user`) is passed over, and a chain that cannot be read further ends the
walk without a refusal, so legitimate clients under protected ancestors
are served. The marker check reads only the presence of a name in the server's own
environment, never a value, and so stays within the rules on environment
values (coding-style §8; invariant 1's exception concerns other processes'
environments). Neither signal is guaranteed: a vendor can drop the
environment for MCP servers (Codex forwards only allowed variables), and
reparenting can cut the chain. Users who need certainty switch inherited
MCP servers off for workers where the route can (Claude, verified); Codex
has no switch.

### 3.5 The 32-socket ceiling

Facts: the daemon admits 32 client connections (`SOCKET_SLOTS`,
`crates/via-cli/src/server.rs`), opportunistically (`try_acquire_owned`, no
queue); a 33rd is closed without bytes (`server/serving.rs`, `admit`). One
request is in flight per connection; a blocking read holds its connection
for its bound, and the daemon holds a plain mutation's slot until its
handler returns even if the client disconnects (`server/dispatch.rs`
watches the peer only for reads and tree operations).

What `via mcp` holds, by design (spec §2.3, §5.3, §7): no connection while
idle; one request at a time, including a cancelled mutation it keeps
draining; blocking reads in steps of at most 30 s on fresh connections. So
one server holds at most one socket, and only while inside a call.

**One assumed workload, not a bound:** one coordinator with a standalone
server and Claude children under the default `harness_processes.limit` of
8, all waiting at once, uses about 10 sockets. Independent populations add
up: injected servers (per-turn routes up to a limit the user can raise;
Codex agents on every Codex server key, with no per-server admission cap:
32 active turns is a qualification, not a limit), standalone servers, CLI
and SDK clients. Many waiting Codex agents, or a raised limit, can reach 32.

**Decision:** keep 32 and measure. `daemon/status` gains `sockets: {limit,
in_use, refused}`. `via mcp` retries a refused connection before `hello`
within the call's deadline, best effort: a newcomer can lose every race to
existing pollers. Raising the constant costs 1 MiB of input buffer per
slot; multiplexing would change C1's one-request-per-connection rule.
Neither is warranted before a refusal is observed.

### 3.6 Per-adapter injection, against vendor docs

| Harness | Per-launch mechanism | Verdict |
|---|---|---|
| Claude Code (`claude-cli`, per-turn process) | `--mcp-config <json string>`; `-p` waits for those servers (≤ `MCP_TIMEOUT`); `--tools` does not affect MCP tools; allow with `--allowedTools mcp__<server>__*`; `--strict-mcp-config` keeps `--mcp-config` servers (docs, verified). VIA's handshake readback and refusal cache need injection-aware changes (spec §8.2). A deployed `managed-mcp.json` makes Claude exit at startup when given `--mcp-config` (docs): such sessions fail before acceptance | first injected route |
| Codex (`codex-app-server`, shared) | `thread/start`/`thread/resume` take a free-form `config` (schema from installed 0.169.0); `mcp_servers.<id>` fields documented. Per-thread isolation, sandbox reachability, `approve` under `never` and re-application at resume are **unverified** | `native` only if probe P-C passes in full; otherwise `unsupported` |
| OpenCode (`opencode-serve`, one server for all of VIA) | V2 docs: MCP servers come from configuration and connect **per open directory**, optionally pooled; no per-session server is documented. (The `POST /mcp` endpoint cited in the first draft is V1 API documentation.) | deferred; per-session mechanism unverified |
| Pi (`pi-rpc`) | MCP is the built-in `mcp` extension; a per-session server needs an extension calling `pi.registerMcpServer`, loadable with an explicit `-e` path under `-ne` (no profile write needed) | deferred: shipping and qualifying an extension is an owner decision |

## 4. Decision (proposed)

1. **Build (A) first:** `via mcp --node <r_…|s_…> --handle-file F` (or
   `VIA_HANDLE`), a stdio MCP server that is a C1 client; its one C1 change
   is the socket counter. Eleven tools (spec §3): `capabilities`,
   `delegate`, `send`, `status`, `children`, `wait`, `result`, `mailbox`,
   `events`, `cancel`, `close`. The node must be a root or a tree session.
2. **One scope rule for both parts:** mutations target strict descendants
   of the node, plus three node operations (spawn under it, ack its
   mailbox, cancel its subtree). Reads target the node or its descendants,
   except `capabilities`' reads of the root and daemon-wide data. The daemon
   enforces mutations; the server applies the read rule as hygiene.
3. **Keys:** every mutation C1 does not already make idempotent requires a
   caller-supplied `key` (`delegate`, `send`, tree `cancel`, tree `close`);
   the server never generates one. Plain `cancel` takes a concrete turn
   address. Repeating with the same key and authority returns the original
   outcome.
4. **Bounded server:** one monotonic deadline per call from admission; a
   queue of at most 8 calls and 4 MiB; frames complete within 10 s;
   notifications never answered; tool-input errors as `isError` results;
   cancelled requests the daemon does not watch drained before the next
   call; the deadline bounds the answer, not a drain; shutdown exits at
   once without withdrawing a sent request.
5. **Then (B), on the caller's opt-in,** after design gate B-AUTH: `spawn`
   gains `delegation: true`. Core mints a delegation credential per lane,
   held in daemon memory and written to a 0600 file whose path is the only
   thing the vendor sees. Authorization is linearized by the lane's
   **delegation gate** (spec §6.2): a credential-authorized mutation is
   accepted only if it acquired a use while S's turn was open, and the gate
   closes, after in-flight uses drain, before that turn's terminal commits.
   Children spawned through a credential get Core-minted, discarded
   handles. **No Store schema change.**
6. **Injection per adapter:** Claude first, with a per-session server name
   (`via_<session id>`); Codex only if P-C passes in full; OpenCode and Pi
   deferred.
7. **Standalone guard** as a heuristic (§3.4).
8. **In-turn waiting is allowed with no capacity reservation** (owner
   question Q3).
9. **The 32-socket ceiling stays,** measured (§3.5).
10. **Protocol:** hand-written on `serde_json`, MCP's `initialize` era
    (2025-06-18, 2025-11-25); `server/discover` answers method-not-found so
    dual-era clients fall back. No MCP SDK dependency.

## 5. Alternatives considered

**Inject the session's own handle.** The daemon stores only its hash, so it
cannot supply it to a reopened launch, and it authorizes the session itself.
Rejected.

**Persist the credential.** A VIA-spawned agent's process never survives a
daemon restart (P12), so a persisted credential would serve nothing, and it
would be the first plaintext bearer secret in the Store. Rejected.

**Re-check the credential inside every acceptance transaction** (a durable
predicate "S's turn N is still running" in each Store batch), instead of
the in-memory gate. Sound for receipts, but plain `cancel` publishes an
in-memory order with no transaction before it, and the predicate would add
a condition to six different Store batches. The gate covers every path with
one mechanism in Core. Kept as the fallback if B-AUTH finds a path the gate
cannot hold without risk.

**Server-generated keys.** Simpler for the caller, but a key the caller
never received cannot recover anything (review finding 6). Rejected.

**Server-wide injection on shared servers.** One credential would cover
every session on the server. Rejected; per-session or refused.

**The daemon speaks MCP itself.** A second protocol and possibly a
listener in the daemon (C1 §9), and still a per-session credential.
Rejected.

**An MCP SDK crate.** A dependency tree for features VIA does not use.
Revisit with the 2026-07-28 revision (§7).

**No MCP; CLI and skill only.** Leaves agents without a shell, and
VIA-spawned agents, unable to delegate through VIA. Kept for coordinators
that prefer it.

## 6. Consequences

- C1 gains `daemon/status.sockets` (A); `spawn.delegation`, the
  `params.delegation` capability, a `status` field, credential
  authentication with its gate, Core-minted handles for credential spawns
  and keyed-only credential steers (B); all additive within `api_version` 1.
- The C2 launch input gains an optional injected-server entry.
- A delegation credential is readable by same-user processes that find its
  file, as handles are (C1 §2). For **any** client presenting it, it grants
  only S's subtree and the three node operations, only while S's turn runs,
  and nothing that outlives it.
- In injected mode a keyed repeat replays only within the lane that ran it
  (spec §6.4); within one turn it always does.
- Claude sessions with `delegation` cannot run where a managed MCP
  configuration is deployed.
- Tool descriptions enter the agent's context (owner question Q2).

## 7. Revisit when

- **The socket counter shows refusals** in normal use: raise the constant,
  add fair admission, or multiplex.
- **A target client speaks only the 2026-07-28 MCP revision.**
- **Agents need delegation on OpenCode or Pi:** a documented per-session
  MCP mechanism on OpenCode 2.x, or an owner decision on a Pi extension.
- **Codex fails P-C2 for a limited bound** and the owner wants `full`-only
  delegation: design a bound check at spawn and at every resume.
- **The standalone guard misses an observed inheritance:** a worker-origin
  mechanism stronger than marker and ancestry.
- **Parents' turns observably end before their children** (waking,
  ownership §12); **waiting agents starve their children** (capacity
  reservation, ownership §6.1); **a per-node limit is needed.**

## 8. Open questions for the owner

**Q1. Scope.** Options: (a) (A) only, (B) on a trigger; (b) (A), then a
focused design review of (B)'s authorization gate (B-AUTH), then Claude,
then Codex if its probe passes; (c) everything including OpenCode and Pi.
**Recommendation: (b)**, in roadmap order, with M4 starting only after M3's
live record and B-AUTH's approval.

**Q2. Tool descriptions are not "authoring a prompt".** Injected tools
carry VIA-written descriptions into the agent's context. **Recommendation:**
treat them as interface documentation: neutral text saying what a tool does
and returns, never when or whether to delegate. M1's review checks the
actual strings.

**Q3. In-turn waiting without capacity reservation.** An agent parent on a
per-turn route holds a harness-process slot while it waits.
**Recommendation:** allow it, with every wait bounded per call, the
starvation signal (`queued` children, none `running`) in a timed-out tree
wait, and the advice to set `harness_processes.limit` above the number of
agent parents that wait at once.

**Q4. Socket ceiling.** **Recommendation:** keep 32, add the counter and
the best-effort client retry; revisit on the first observed refusal.

**Q5. Same-user exposure of the credential file.** **Recommendation:**
accept, as C1 §2 accepts it for handles; Core-minted child handles and the
gate keep its reach to S's subtree during S's turns.

**Q6. The standalone guard is a heuristic.** Options: (a) marker plus
ancestry, never refusing where the chain cannot be read, documented as
best effort with the advice to turn inherited MCP off for workers where possible; (b) no
standalone mode until a guaranteed worker-origin mechanism exists.
**Recommendation: (a).** The hazard is accidental, the guard covers the
common paths, and the strong option (MCP off) exists for Claude.
