# Cross-session event feed: deferred to the MCP design checkpoint

Status: proposed 2026-11-13 (bead via-3ew, design pass), revised after
review r1. Awaiting the owner's decision in §8. It answers next-phase plan
§7.2 item 6 ("Subscription: one global cursor feed, `events --all --after
N`, streamed"), which was written before the ownership mailbox existed. No
code, spec or roadmap follows unless the checkpoint in §6 or a trigger in §7
fires.

Review r1 corrected five claims of the first draft: that a CLI caller can
build only depth-1 trees; that the socket ceiling no longer limits any
coordinator; that "open a root" serves sessions that already exist; that
`list --since` finds changes "in one call"; and that MCP tools are one reply
with no notifications. This version states each fact with its source and
marks what is **unverified**.

## 1. Question

The plan gave two reasons for one global cursor feed, after Agent
Orchestrator's change-log stream (subscribe before replay, resume from the
last event ID, close on overflow so the client replays):

1. coordinators stop polling;
2. the 32-socket ceiling stops being a fan-out limit.

The ownership layer (O1–O6, `docs/specs/ownership.md`) has since merged
into `rust-foundation`. Each parent (a root or a session in a tree) has a
**mailbox**: one completion notice per terminal or revised turn of each
**direct** child, committed with that terminal, read by long-poll and
acknowledged by a cursor (C1 §3.16–§3.17). After it, which caller needs does
a cross-session feed still serve, and which of them have been observed?

## 2. What a feed could carry

A feed carries only what VIA records. Events are durable lifecycle, control
and safety records (C1 §6.1): `session.*`, `turn.queued`, `turn.submitted`,
`turn.started`, `turn.ended`, `turn.revised`, `action.denied`,
`vendor.request_declined`, `steer.delivered`, `cancel.requested`,
`cancel.settled`, `warning`, `process.exited`, `server.lost`. Model text,
tool calls, usage and file changes are not events; a running turn's progress
is the in-memory `progress` snapshot of `status` (C1 §3.7). A durable event
feed is therefore a lifecycle feed. Progress over MCP would be a different,
non-durable mechanism (§6, scenario B).

## 3. Facts, with sources

### 3.1 Socket ceiling and how it is spent

- The daemon serves at most 32 client connections
  (`crates/via-cli/src/server.rs`, `SOCKET_SLOTS`); a further connection is
  closed without bytes (`crates/via-cli/src/server/serving.rs`, `admit`).
  Each connection carries one request at a time (runtime §8). A blocking
  read (`wait`, an `events` or `mailbox` long-poll, at most 30 s for the
  long-polls) holds its socket until it returns. At 32 occupied there is no
  slot left for a `spawn`, `status` or `cancel`.
- **Exhaustion is not observable today.** `daemon/status` reports no client
  count (C1 §3.14). From source, the CLI treats a connection closed before
  `hello` as a daemon still starting and retries every 10 ms until its
  startup budget is spent, then fails "daemon startup timed out"
  (`crates/via-cli/src/client.rs`, `connect`, `before_hello`). Not live-run.
- Before the mailbox, a coordinator learned of N concurrent completions by
  running N `via wait` processes (the next-phase run's `waitall.sh`): N
  sockets.
- With the mailbox, one `via mailbox <root> --wait-ms 30000` covers every
  **direct child** of the root on one socket (the coordinator skill,
  `skills/via-coordinator/SKILL.md` §6). `wait --tree` reports on one socket
  when a whole subtree **settles**; it does not deliver each descendant's
  completion (C1 §3.8).
- Process capacity is not client capacity. `harness_processes.limit`
  (default 8) counts processes; a shared server (Codex app-server, OpenCode)
  holds one slot for all its sessions (runtime §8), and one Codex server is
  qualified for 32 concurrent turns. Concurrent agents can therefore exceed
  8 by a wide margin.

### 3.2 Trees

- A CLI caller can build deep trees today: `via root open --max-depth`
  1–4 (`crates/via-cli/src/ownership.rs`) and `via spawn --parent <s_…>`
  (`crates/via-cli/src/main.rs`); tests build depth-2 and depth-4 trees
  (`crates/via-cli/tests/ownership.rs`). The coordinator skill builds
  depth-1 trees.
- A mailbox holds direct-child notices only; grandchildren report to their
  own parent (ownership §5.1). Following every completion in a tree needs
  one long-poll per parent mailbox. Constructed example: depth 2, 32 parents
  each with one child: 33 mailboxes, more than the 32 sockets if all are
  followed at once.
- Tree history is unbounded (closed sessions stay); only open sessions are
  capped at 256 per tree (ownership §1, runtime §8).

### 3.3 Sessions outside trees

- Ownership is fixed at spawn (ownership §1); the v10 → v11 migration leaves
  every existing session outside every tree (`docs/workstreams/ownership/roadmap.md`
  O1). A session that exists today never gets a mailbox; "open a root"
  serves only new work.
- The ownership verbs are in source, not deployed: the `via` 0.1.1 binary in
  use for orchestration rejects `root` as an unknown subcommand (checked
  2026-11-13). Today's observed orchestration is therefore entirely
  rootless: workers and reviewers spawned with `via spawn`, resumed for fix
  rounds, and waited on with one `via wait` each. The largest observed
  fan-out is nine concurrent explorers, then five concurrent verifiers
  (next-phase report §8, D5): at most nine waiting sockets.
- `list --since T` is a paged discovery scan, not one call: it walks sessions
  in creation order, at most 1,000 examined per page, applies `since` after
  reading each row, and returns summaries only, without events or
  revisions (C1 §3.10; `crates/via-store/src/runtime/sql.rs`, session list).
  A pass costs one page per 1,000 sessions in the Store, followed by
  per-session `events` or `result` reads for the changed ones.

### 3.4 Long-poll behaviour

`mailbox` and `events` long-polls subscribe to the Store's commit signal
before re-reading and return a non-empty page at once
(`crates/via-core/src/engine/tree.rs`, mail long-poll;
`crates/via-core/src/engine/read.rs`, `Wakes`), with a 5 s safety recheck.
A notice committed between two requests is not lost (the next read starts
at the cursor), but it waits for the next request. End-to-end latency
against a stream is **unmeasured**.

### 3.5 MCP

MCP's stdio transport carries requests, responses and notifications, and a
server may send `notifications/progress` during a request that carries a
progress token (MCP specification 2025-11-25, transports and progress).
Whether the first-release harnesses (Claude Code, Codex, OpenCode, Pi) show
a tool call's progress or a server notification to the **model** during a
turn, and how long they let a tool call block, is **unverified**. The MCP
design (plan item 7) is in progress and has settled neither its waiting
model nor its `events` tool; ownership §6.1 and §10.2 leave in-turn waiting
and waking to it.

### 3.6 Store cost

Events are keyed `(session_id, seq)`
(`crates/via-store/src/runtime/schema_v10.sql`) with no order across
sessions (C1 §6.2, D4). Any cross-session cursor needs a new sequence column
and index, assigned in the writing transaction; event inserts go through one
Store function and notices through the terminal transaction, so the change
is localized, but its size is **not estimated**. The `mail` table is part of
v11, which is merged but not deployed. A tree-wide notice sequence added now
would join v11; added later, it is a v12 additive migration on the v10 → v11
machinery (ownership §7.2). Retention (`via-jm4.18`) would add gaps to any
cursor.

A cross-session read can stream to a terminal without daemon notifications:
`events --follow` and `mailbox --follow` already print successive pages by
long-polling (C1 §3.11, §3.16). Only daemon-initiated push would reopen C1's
transport decision D1 (C1 §1: the daemon sends no notifications).

## 4. Needs: observed and constructed

This investigation read C1, runtime §8–§9, the ownership spec, the
coordinator skill, the next-phase report and its dogfood table, the
CLI, Core and Store code paths above, and the deployed binary. It found no
consumer that demonstrated a need for a cross-session feed. Absence of
evidence here is not proof of absence of need.

| Need | Status | Served today by | Gap |
|---|---|---|---|
| Direct-child completions of one coordinator | **observed** (every orchestration run) | root mailbox, once deployed; until then `wait` per child | none within 32 sockets; observed peak nine |
| Continued supervision of existing rootless sessions | **observed** (fix rounds resume the same session) | `wait` per turn; `events` per session | one socket per waited turn; observed peak nine of 32 |
| `unknown` late revisions | tree children: mailbox re-notifies (ownership §5.4); rootless: `turn.revised` per session | as left | rootless sessions need one long-poll each |
| Completions across a deep tree | **constructed**: buildable by CLI and tested, not used by any observed workload | one long-poll per parent mailbox; `wait --tree` for settlement | P parent mailboxes cost P sockets, or a round-robin of `--wait-ms 0` reads without commit wakes |
| Agent parents in deep trees (MCP) | **constructed**, depends on item 7's waiting model | as above | §6 scenario A |
| Push or progress over MCP | **constructed**, harness behaviour unverified | none | §6 scenario B |
| Many blocking MCP tool calls | **constructed** | one socket per blocking call | §6 scenario C |
| Mid-turn lifecycle facts across sessions (`action.denied`, `server.lost`) | no consumer identified | per-session `events`; envelope and notice at turn end | real, unrequested |
| Live progress (dashboards) | not an event | `status` per session | not served by an event feed at all |
| Approval prompts, child questions | excluded by invariant 10; question relay deferred (ownership §11) | — | not a feed question |

The plan's request for a global feed is owner-approved scope; it names no
consumer and predates the mailbox.

## 5. Recommendation (proposed)

**Defer to a checkpoint: the acceptance of the MCP design (plan item 7).**
Build nothing now: no C1 method, no sequence column, no v11 change.

- Every observed need is served by the mailbox for new work and by
  per-session reads for existing rootless sessions, at an observed peak of
  nine waiting sockets of 32.
- Every unserved need is constructed, and the largest of them (agent
  parents, MCP push, MCP socket load) depend on decisions the MCP design is
  making now. Building a feed first would fix its shape before its main
  consumer exists.
- The deferral's cost is bounded: a later tree-wide cursor is a v12 additive
  migration rather than a v11 column (§3.6).

The global, daemon-wide form (plan's option (b)) is not recommended in any
case: under MCP a credential covers one session's subtree (ownership §10.2),
so a daemon-wide stream has no reader with matching authority except the
owner, and its retention and volume are unbounded.

## 6. Checkpoint: MCP design acceptance

The MCP design (`wt/mcp-design`) should answer each scenario before it is
accepted; each answer either closes the need here or fires §7.

**A. Agent parents in a deep tree.** A coordinator opens a root at depth 2;
four Codex lead sessions (depth 1, each with `via mcp`) each delegate three
workers (depth 2). Question: who reads the twelve workers' notices? If a
lead waits for its workers inside its own turn, or is woken, the coordinator
reads only the root mailbox and no aggregation is needed. If the leads'
turns end first and nothing wakes them, the coordinator must follow five
mailboxes, and a subtree notice read (§9) is the candidate.

**B. Push or progress over MCP.** A lead calls a blocking `mailbox` or
`wait_tree` tool. Questions, by a live check on each first-release harness:
does a `notifications/progress` during the call reach the model, or only a
UI? What is the harness's tool-call timeout? If no harness shows progress
to the model, MCP tools stay paged and bounded below the shortest timeout,
and push is out of scope.

**C. Socket budget under MCP.** Same tree on one Codex shared server: 1
coordinator long-poll + 4 leads with one blocking tool call each + any
workers' blocking calls + transient control requests. The MCP design states
the peak count of concurrent blocking connections per agent, and whether a
`via mcp` process shares one connection across its tool calls.

**Lease** ("an MCP parent provisioning writer worktrees") belongs to the
workspace-lease design, not this record.

## 7. Revisit triggers, measurable

Incidents are recorded as a Bead that cites this record and attaches the
evidence (command, counts, timings); the coordinator closes it with the
outcome. "Budget" is the line past which the trigger fires.

| Trigger | Workload | Budget | Measured by |
|---|---|---|---|
| Socket pressure | any real run (CLI or MCP) | peak concurrent client connections above 24 of 32 (8 kept for control), or any refused connection | a client-socket count, which does not exist yet (§8 S3); until then, a `daemon startup timed out` while the daemon is up is a candidate incident |
| Deep-tree completions | a real run with parents at depth ≥ 1 whose children's completions the coordinator must act on as they arrive | more than 4 parent mailboxes followed at once, or a completion acted on more than 10 s after its commit | the run's coordinator log: mailbox count, notice `ended_at` against the time it was read |
| Scenario A answer | MCP design | the design leaves leads' turns ending before their workers without waking | the accepted MCP design |
| Mid-turn lifecycle consumer | a named consumer (dashboard, inspector, coordinator) that acts on an event before its turn ends | discovery of a new event later than 5 s, or a `list --since` pass longer than 1 s or 5 pages | timing the consumer's discovery loop on the owner's Store |
| Rootless supervision | continued supervision of rootless sessions | more than 16 concurrent `wait`s | the coordinator's run directory |
| Progress push | a consumer asks for progress, and scenario B shows a harness surfaces it | — | a separate, non-durable design, not this feed |

## 8. Owner decisions

**S1. Defer to the checkpoint.** Options: (a) build a subtree notice read
now (§9, form 1); (b) build the global feed as planned; (c) defer with no
checkpoint; (d) defer to the MCP design checkpoint (§6) with §7's triggers.
**Recommendation: (d).** via-3ew stays open, blocked on the MCP design's
acceptance, and then closes as either "not needed" or a build bead for
form 1.

**S2. Put scenarios A–C in the MCP design's acceptance.** **Recommendation:
yes.** They are the questions this decision depends on; each needs one
scenario and, for B, a live check on each harness.

**S3. Make the socket ceiling measurable.** **Recommendation:** add a
small client-socket report (`daemon/status` `clients: {limit, in_use,
peak, refused}`) and make the CLI name a refused connection instead of
retrying it as a starting daemon, as one slice of the MCP work, where the
first socket pressure is expected. Without it, the socket trigger in §7
cannot be measured.

**S4. Do not add a tree-wide notice sequence to v11.** **Recommendation:
no v11 change.** It serves only a constructed need; a later v12 additive
migration is acceptable.

**S5. Name.** "Subscription" already means a vendor account plan in VIA
(`.repo-context/invariants.md` 1). It is not forbidden for another use, but
**recommendation:** call any cross-session read a **feed** ("tree feed",
"subtree notices").

## 9. If the checkpoint fires: smaller build, scoped

Only a sketch for the decision; a spec follows a "build" decision.

**Form 1, subtree notices** (completion aggregation, scenario A). `mailbox
<node> --subtree`: the notices of every parent in a node's subtree, in one
order.
- **Authority.** Reads need no handle today (C1 §2, P3). Under MCP, a
  credential reads only nodes in its own subtree; a node outside is refused
  by name, never filtered silently.
- **Cursor and Store.** A per-root `tree_seq` on `mail`, assigned in the
  terminal transaction that commits the notice, so no outbox and no
  second write; an index on `(root, tree_seq)`. Subtree membership is read
  through the session's ancestors (depth ≤ 4). v12 additive migration;
  existing notices backfilled in `(at_ms, owner, seq)` order.
- **Acknowledgement.** The subtree read is read-only and its cursor is the
  caller's: per-mailbox `acked_through` and its at-least-once rule are
  unchanged; a consumer deduplicates by `(turn, revision)` as now.
- **Recovery.** Notices are durable with their terminals; a restart loses
  nothing and needs no replay pass. Long-poll and `--follow` reuse the
  commit signal (§3.4). Retention, when it exists, reports
  `history_pruned` with `earliest` as `events` does.
- **Supervision.** One logical consumer per cursor; pages bounded at 1,000
  notices and 1 MiB; a long-poll holds one socket like `mailbox`.

**Form 2, a per-root lifecycle feed** (`events --root`), only if a
mid-turn consumer appears. It needs a sequence on every event insert, the
same authority rule, a retention rule for event gaps and a volume budget;
larger than form 1 and not recommended first.
