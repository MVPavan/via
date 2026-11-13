# Global event feed: deferred after the mailbox

Status: proposed 2026-11-13 (bead via-3ew, design pass). Awaiting review and
the owner's decision in §7. No code, spec or roadmap follows from it unless
§6 triggers. It answers next-phase plan §7.2 item 6 ("Subscription: one
global cursor feed, `events --all --after N`, streamed"), which was written
before the ownership mailbox existed.

## 1. Question

The plan gave two reasons for one global cursor feed, following Agent
Orchestrator's change-log stream (subscribe before replay, resume from the
last event ID, close on overflow so the client replays):

1. coordinators stop polling;
2. the 32-socket ceiling stops being a fan-out limit.

Since then the ownership layer (O1–O6, `docs/specs/ownership.md`) has
merged. A root's **mailbox** holds one completion notice per terminal or
revised turn of each direct child, committed with that terminal, readable
by a long-poll and acknowledged by a cursor (C1 §3.16–§3.17). After it,
what concrete caller need does a global feed still serve?

## 2. What a feed could carry

A feed can carry only what VIA records. **Events are durable lifecycle,
control and safety records only** (C1 §6.1): `session.*`, `turn.queued`,
`turn.submitted`, `turn.started`, `turn.ended`, `turn.revised`,
`action.denied`, `vendor.request_declined`, `steer.delivered`,
`cancel.requested`, `cancel.settled`, `warning`, `process.exited`,
`server.lost`. Model text, reasoning, tool calls, usage and file changes are
not events; a running turn's progress is the in-memory `progress` snapshot
in `status` (C1 §3.7). So a global *event* feed is a feed of lifecycle facts,
not of progress.

## 3. The two reasons, measured

### 3.1 The socket ceiling

- **The ceiling.** The daemon serves at most 32 client connections
  (`crates/via-cli/src/server.rs`, `SOCKET_SLOTS = 32`); a 33rd is closed
  without bytes (`crates/via-cli/src/server/serving.rs`, `admit`). Each
  connection carries one request at a time (runtime §8, "Client sockets /
  in-flight requests: 32 / 1 per socket"). Every blocking read (`wait`, an
  `events` or `mailbox` long-poll) therefore holds one socket for its
  duration, up to its bound.
- **Before the mailbox.** A coordinator learned of N concurrent completions
  by running N `via wait` processes at once, one per child (the next-phase
  run's `waitall.sh` did exactly this). N concurrent children cost N
  sockets, so the ceiling was a real fan-out limit, about 30 once spawns and
  status reads took their share.
- **After the mailbox.** One `via mailbox <root> --wait-ms 30000` covers
  every direct child of the root: one socket per root, however many
  children (the coordinator skill, `skills/via-coordinator/SKILL.md` §6,
  does this). Fan-out is bounded elsewhere first: at most 32 open children
  per root and 256 open sessions per tree (runtime §8), and at most
  `harness_processes.limit` running harness processes, default 8. `wait
  --tree` answers "has the whole subtree stopped?" on one socket too.

The ceiling is no longer a fan-out limit for a coordinator. It still caps
the number of **concurrently blocking clients** daemon-wide (about 30), but
a global feed does not change that count for the clients that exist:
separate processes (several coordinators, future per-agent MCP servers)
each hold their own connection, feed or no feed.

### 3.2 Polling

A mailbox long-poll is not polling: the server re-reads when the Store's
commit signal changes and returns as soon as a notice commits, with a 5 s
safety recheck (runtime §9). An idle coordinator sends one request per
`wait_ms` (at most 30 s). A stream would save that one round trip per 30 s
of idleness; completion latency is the same.

## 4. The remaining candidates

| Candidate | Served today by | Gap a global feed would close |
|---|---|---|
| Child completions in a tree | root mailbox (C1 §3.16), `wait --tree` (C1 §3.8) | none |
| `unknown` late revisions, tree children | a second notice with `revision`, pending even after the first was acknowledged (ownership §5.4) | none |
| `unknown` late revisions, sessions outside trees | `turn.revised` in that session's `events`; `result` shows the revision | one long-poll per watched session; a caller can open a root instead (one call, no agent) |
| Sessions outside trees in general | `list --since T` finds every session with a durable event since T in one call (C1 §3.10); `wait` per turn | none observed; a caller that wants completions delivered spawns under a root |
| Live progress (dashboards, a coordinator's progress view) | `status` per session; `status <root>` counts queued and running turns | **none**: progress is not an event (§2), so an event feed cannot carry it |
| Approval prompts | none, by invariant: VIA never turns a permission callback into an approval UI; requests are declined and recorded | none |
| Child questions (question relay) | auto-declined, counted in each notice | deferred by ownership §11; a feed would not answer a question either |
| Steer | the `steer` reply and `steer.delivered` in the session's events | none |
| Grandchildren in a deep tree | each parent's own mailbox; `wait --tree` for the whole subtree | one long-poll per parent mailbox. Depth above 1 needs agent parents, which arrive with the MCP server; not observed |
| MCP server `events` tool (plan item 7) | `events` page and `mailbox` page per call | none: an MCP tool call is one request and one reply, so the tool maps to today's paged reads (ownership §10.2) |
| Mid-turn safety facts across many sessions (`action.denied`, `server.lost`) | each session's `events`; the envelope and notice at the end of the turn | real but unrequested: no caller reacts to them mid-turn today |

The last row is the only need a global feed serves that nothing else does,
and no caller has asked for it.

## 5. Decision (proposed)

**Defer the global feed (outcome (c)).** Build nothing now: no new C1
method, no global sequence, no schema change. Runtime §9 ("There is no
follow stream and no subscription") and C1 §1 ("the daemon sends no
notifications") stand unchanged.

Reasons:

- Both stated reasons are already met by the mailbox (§3).
- The candidates left are either served by existing reads, outside what a
  durable event can carry (progress), excluded by invariant (approvals),
  deferred elsewhere (question relay, waking), or not observed.
- The cost is not small. Events are keyed `(session_id, seq)`
  (`crates/via-store/src/runtime/schema_v10.sql`) with no order across
  sessions (C1 §6.2, decision D4); a durable global cursor needs a new
  column, index and assignment in every event-writing transaction, so a
  schema change, plus a retention rule for its gaps (`via-jm4.18`). A
  *streamed* feed also reverses C1's transport decision D1 (C1 §1: the
  daemon sends no notifications).
- "Simple first, measure later": no mechanism for a problem nobody has
  observed.

The smaller form considered, outcome (a) (`events --root R`, one cursor
across a tree), falls to the same test: for a depth-1 tree, which is all a
CLI coordinator can build today, its only additions over the root mailbox
are mid-turn lifecycle events no caller consumes, and it still needs a
cross-session order, so the same schema change.

## 6. Revisit when

Each trigger names what to measure first and where the design would start.

- **A consumer needs cross-session lifecycle events mid-turn** (a dashboard,
  the inspector, a coordinator that reacts to `action.denied` or
  `server.lost` before the turn ends) and `list --since` plus `status`
  polling is measured too slow or too costly for it. Start from a per-root
  feed (`events --root`), not a global one: a tree is the unit with
  authority and bounded size. It needs a per-tree or global sequence on
  `events` (a schema version of its own), subscribe-before-replay in the
  form the `events` and `mailbox` long-polls already use (read a page from
  the cursor, then re-read on the Store's commit signal, runtime §9), and a
  page-and-long-poll reply, not a stream, unless C1's D1 is reopened.
- **Agent parents observe the whole tree.** With the MCP server, if a
  parent at depth 1 must follow notices of its grandchildren and one
  long-poll per parent mailbox is observed to exhaust sockets or be
  unworkable, consider a subtree notice read before a general event feed.
- **The socket ceiling is hit.** If concurrent blocking clients (several
  coordinators, per-agent `via mcp` processes holding blocking tool calls)
  are observed to reach 32, size it in the MCP design: the slot count, or
  multiplexing several requests on one connection. A global feed does not
  merge connections from separate processes.
- **Live progress push is requested** by a real consumer. That is a
  separate, non-durable design (progress is not an event), not this feed.
- **A caller cannot use a root** and needs completion delivery for sessions
  outside every tree.

## 7. Owner decisions

**S1. Defer plan item 6.** Options: (a) a per-root event feed; (b) the
global feed as planned; (c) defer with §6's revisit conditions.
**Recommendation: (c).** Bead via-3ew would then close as decided, and the
next item (the MCP server) proceeds with its `events` tool mapped to the
existing `events` and `mailbox` pages.

**S2. The socket ceiling moves to the MCP design.** One `via mcp` process
per VIA-spawned agent is the first realistic way to exceed 32 concurrent
blocking clients. **Recommendation:** the MCP design brief measures it
(agents per daemon × blocking tool calls) and owns any change to the slot
count or to multiplexing.

**S3. Name.** "Subscription" already means a vendor account plan in VIA
(`.repo-context/invariants.md` 1, `docs/brainstorms/README.md` §7).
**Recommendation:** if a cross-session event read is ever built, call it a
**feed** (`events --root`, "tree feed"), never a subscription.
