# Ownership layer: roots, children, mailbox and tree operations

Status: proposed design, 2026-11-13 (bead via-dz3, phase 1), for review
before implementation. Boundary decision:
`docs/brainstorms/ownership-decision.md`. Build plan:
`docs/workstreams/ownership/roadmap.md`. Once a slice lands, its part of
this design moves into C1 (`docs/specs/via-api-v1.md`) and the runtime
contract (`docs/specs/runtime-contracts.md` §6, §8); until then this file is
the source.

**Rule for every choice below: the smallest mechanism that serves a
coordinator now.** Today's coordinator is an interactive agent that calls the
`via` CLI (`skills/via-coordinator/SKILL.md`). Agent parents that delegate
through a future VIA MCP server (next-phase plan §7.2 item 7) are designed
for, but nothing here is built only for them.

## 1. Model

| Term | Meaning |
|---|---|
| **Root** | The caller-held top of an ownership tree: id `r_` + 12 lowercase Crockford base32, a caller handle (hashed at rest), the tree's limits, an optional permission ceiling and a mailbox. It has no agent, no turns and no events. States `open`, `closing`, `closed`. |
| **Child** | A session spawned with a `parent`. Its owner is fixed at spawn and never changes. A session spawned without `parent` is outside every tree, exactly as today. |
| **Parent** (owner) | The root or the session named by a child's `parent`. A session can be a parent only if it is itself in a tree. |
| **Tree** | A root and every session below it. Every tree has exactly one root; a session belongs to at most one tree. |
| **Depth** | A child of the root has depth 1; a child of a depth-*d* session has depth *d*+1. |
| **Subtree** of a node | The node's descendants. A session node's own turns are *not* part of its subtree (§3.7, §3.8). |
| **Mailbox** | Per parent: an ordered list of completion notices from its direct children, with a dense `seq` from 1 and an acknowledgement cursor `acked_through`. |
| **Notice** | One record that a direct child's turn reached a terminal state, or that an `unknown` turn was revised. Identity: (turn address, revision). |
| **Tree operation** | A subtree cancel or close, recorded as a durable intent before it acts. |

```text
r_9c… (root: handle, limits, ceiling, mailbox)
├── s_a…  depth 1  (worker; its turns' notices → root's mailbox)
├── s_b…  depth 1  (lead; may own children only if max_depth ≥ 2)
│   └── s_c…  depth 2  (notices → s_b…'s mailbox)
└── s_d…  depth 1
```

What does not change: a session still has one route, one queue and one
handle; turns, envelopes, events and their states are untouched except for
the aggregate-deadline failure (§6.4). Ownership is a relation between
sessions and adds no turn-level state.

## 2. Authority

- **Own handle.** As today, a session's handle authorizes `resume`, `steer`,
  `cancel` and `close` of that session.
- **Ancestor handles.** The handle of a node also authorizes those
  mutations, and the ownership verbs, on every descendant: a root's handle
  covers its whole tree; a session's handle covers its subtree. A
  descendant's handle never authorizes an ancestor or a sibling. No new
  parameter is needed: the existing `handle` member is checked against the
  target's hash, then each ancestor's (at most three sessions and the
  root, §6.2). The error stays `invalid_handle`.
- **Spawning a child** needs authority over the parent: `parent_handle` is
  the parent's handle or an ancestor's. The child still gets its own
  `handle` (required, as today; the CLI generates one when absent), so its
  receipt and later per-session tooling are unchanged.
- Edges are immutable and authority is checked when each request is
  executed, so a later cancel needs no recheck beyond this rule.
- Reads (`list`, `status`, `mailbox`, tree `wait`) need no handle, as all C1
  reads (P3). A notice holds metadata only (§3.5).

*Why the parent's handle and not a new credential:* the caller already holds
it, it is already hashed and never returned, and its trust boundary (C1 §2)
is the right one for a caller-side coordinator. An agent parent behind MCP
will get a VIA-minted credential scoped to its own subtree (§10.2); that is
part of the MCP design, not this one.

## 3. C1 surface

### 3.1 Summary

| Method / change | CLI | Handle | Retry-safe by | Result |
|---|---|---|---|---|
| `root/open` (new) | `via root open` | caller-supplied | `idempotency_key` + same handle | root receipt |
| `spawn` + `parent`, `parent_handle` | `via spawn … --parent ID --parent-handle-file F` | child's + parent's | `idempotency_key` (identity covers both) | spawn receipt + `parent`, `depth` |
| `resume`, `steer`, `cancel`, `close` | unchanged | own or an ancestor's | unchanged | unchanged; `resume` rechecks child ≤ parent |
| `close` refuses open children | `via close ID` | as above | idempotent | `children_open` unless `tree` |
| `mailbox` (new) | `via mailbox ID` | no | read-only | notices page, long-poll |
| `mailbox/ack` (new) | `via mailbox ack ID --through N` | parent's or an ancestor's | idempotent (monotonic) | cursor |
| `wait` + `tree` | `via wait --tree ID` | no | read-only | settled snapshot |
| `cancel` + `tree` | `via cancel ID --tree` | node's or an ancestor's | idempotent | subtree cancel summary |
| `close` + `tree`; any `close` of a root | `via close ID --tree`; `via close r_…` | node's or an ancestor's | idempotent | subtree close summary |
| `status` + ownership fields; accepts `root` | `via status ID` | no | read-only | session or root status |
| `list` + `parent`, `root` filters | `via list --parent ID`, `--root R` | no | read-only | page + `parent`, `depth` |

`ID` is a session id or a root id; the CLI maps an `r_` id to the `root`
member and an `s_` id to `session` (or `parent`). On the wire, methods that
accept either take exactly one of `session` and `root`; both or neither is
`invalid_params`.

### 3.2 `root/open`

CLI: `via root open [--label L] [--max-children N] [--max-depth N]
[--deadline-ms N] [--ceiling-bound B [--ceiling-write-root D]…
[--ceiling-network]] [--idempotency-key K] [--handle-file F|--handle-stdin]`

Params: `handle` (required), `label?` (≤ 120), `limits?: {max_children?,
max_depth?}`, `deadline_ms?` (positive; converted once to an absolute
`deadline_at` at receipt), `ceiling?: {mode, network, write_roots?:
[abs path]}`, `idempotency_key?`. Defaults: `max_children` 32 (range 1–32),
`max_depth` 1 (range 1–4), no deadline, no ceiling. `write_roots` is
required with `mode: workspace_write`, forbidden otherwise.

```json
{"root_id":"r_9c2kq7m1zt4a","state":"open","label":"auth-fixes",
 "limits":{"max_children":32,"max_depth":1},"deadline_at":"2026-11-13T18:00:00Z",
 "ceiling":{"mode":"workspace_write","network":false,"write_roots":["/work/repo"]},
 "created_at":"…"}
```

Committed in one transaction (root row, handle hash, key) before the reply.
Idempotency as C1 P4: same key, same handle hash, byte-identical params →
the stored receipt; otherwise `idempotency_conflict`. A replay returns the
original `deadline_at`; a retry never moves a deadline. The CLI prints a
generated handle in the receipt line, once, as for `spawn` (C1 P2).
`max_depth` 1 means the root's children cannot own children; a caller that
wants agent-led nesting raises it. Errors: `invalid_params`, `store_error`,
`admission_refused` (disk floor, WAL limit, as other receipts).

### 3.3 `spawn` with a parent

New params: `parent?` (`s_…` or `r_…`) and `parent_handle?` (required when
`parent` is given, else `invalid_params`). The CLI reads it from
`--parent-handle-file F` or `VIA_PARENT_HANDLE`, never argv by default. The
retry identity is the params byte slice with both handles replaced by their
hashes (runtime §6).

Checked after the existing spawn checks and before the receipt commits, all
inside the receipt transaction so concurrent spawns cannot both pass
(§8.1):

1. the parent exists (`session_not_found` / `root_not_found`), and
   `parent_handle` authorizes it (`invalid_handle`, `data.field:
   "parent_handle"`);
2. the parent is open: a root in state `open`, a session with admission
   `open` (`session_closed`, `data.field: "parent"`); no open tree operation
   covers the parent (`admission_refused`, `data.reason: "tree_operation"`);
3. the tree's deadline has not passed (`tree_deadline_passed`);
4. depth: the parent's depth + 1 ≤ the root's `max_depth` (`tree_limit`,
   `data.limit: "max_depth"`);
5. fan-out: the parent's open children < `max_children` (`tree_limit`,
   `"max_children"`); tree size: the tree's open sessions < 256
   (`tree_limit`, `"tree_sessions"`);
6. bound: the child's effective bound ≤ the parent's (§4)
   (`bound_exceeds_parent`).

The receipt gains `parent`, `root` and `depth`; `effective` gains
`tree_deadline_at` (nullable). Nothing is inherited from the parent (§9).

### 3.4 Changes to `resume`, `steer`, `cancel` and `close`

- Authority per §2.
- `resume` of a child rechecks the bound (§4) against the parent's current
  bound, whether the child's bound is given or inherited, and refuses a
  resume after the tree deadline (`tree_deadline_passed`). `resume` and
  `steer` are refused while an open tree operation covers the session
  (`admission_refused`, `tree_operation`).
- Plain `close` of a session that has open children is refused
  `children_open` (`data.open_children`). The caller closes the tree
  (`tree: true`) or the children first. This applies to modes `graceful` and
  `force`. `daemon/stop --force` is the exception (§8.5).

### 3.5 `mailbox`

CLI: `via mailbox ID [--after N] [--limit N] [--wait-ms N] [--follow]`

Params: `parent` (`s_…` or `r_…`), `after?` (default: the current
`acked_through`, so a bare read returns what is not yet acknowledged),
`limit?` (default 100, max 1000), `wait_ms?` (default 0, max 30,000).
Result:

```json
{"parent":"r_9c2kq7m1zt4a","notices":[
  {"seq":7,"child":"s_7f3k9q2mzr4c","turn":"s_7f3k9q2mzr4c/2","label":"fix-login",
   "state":"completed","revision":0,"failure_class":null,"stop_reason":"end_turn",
   "cleanup":null,"ended_at":"…","auto_declined_requests_total":0,"warnings":[]}],
 "next_after":7,"head":9,"acked_through":6,"more":true}
```

- A notice is metadata of the terminal: `state`, `failure_class`,
  `stop_reason`, `cancel.cleanup` (or `null`), the envelope's warning codes,
  the count of auto-declined vendor requests (§11), the child's `label`. It is
  at most 4 KiB encoded and never carries text, structured output or vendor
  data. The caller reads the envelope with `result <turn>`.
- Paging and long-poll follow `events` (C1 §3.11): a bounded Store scan in
  `seq` order, cut at `limit` and 1 MiB; `wait_ms` long-polls until a notice
  after `after` commits, with the 5 s safety recheck; `daemon_stopping` at
  final shutdown. `--follow` long-polls from each `next_after` until Ctrl-C.
- Reading changes nothing. A closed parent's mailbox stays readable.

### 3.6 `mailbox/ack`

CLI: `via mailbox ack ID --through N [--handle-file F]`

Params: `parent`, `handle` (the parent's or an ancestor's), `through`
(integer ≥ 0). Effect: `acked_through := max(acked_through, through)`.
`through` above `head` is `invalid_params` (`data.field: "through"`).
Result `{parent, acked_through, head, pending}` where `pending = head −
acked_through`. Idempotent and monotonic, so a lost reply is retried
unchanged; an ack lower than the cursor is a no-op that returns the current
cursor. Allowed on a closing or closed parent. After the Store latch:
`store_error`.

### 3.7 Tree-settled `wait`

CLI: `via wait --tree ID [--timeout-ms N]`

Params: `session` or `root`, `tree: true`, `timeout_ms?` (as `wait`). A
node's subtree is **settled** when no session in it has a `queued` or
`running` turn (a turn whose cleanup is `pending` is still `running`, C1 P7)
and no open tree operation covers it. A session node's own turns do not
count, so an agent can wait on its children from inside its own turn.

```json
{"node":"r_9c2kq7m1zt4a","settled":true,
 "sessions":{"open":3,"closed":2},
 "latest":{"completed":4,"failed":0,"cancelled":0,"unknown":1},
 "mailbox":{"head":9,"acked_through":6}}
```

`latest` counts each descendant session by the state of its latest turn.
Returns as soon as the commit that settles the subtree lands; otherwise
re-reads every 5 s until `timeout_ms`, then `wait_timeout` with
`data: {queued, running}`. Exit code 0 when settled, whatever the children's
states; the caller reads the mailbox for outcomes. Settled is a snapshot: a
spawn after the reply makes the subtree unsettled again.

### 3.8 Subtree `cancel`

CLI: `via cancel ID --tree [--force-after MS] [--wait]`

Params: `session` or `root`, `handle`, `tree: true`, `force_after_ms?`,
`wait?`; `turn` with `tree` is `invalid_params`. Scope: every queued and
running turn of every session in the node's subtree (not a session node's
own turns: cancel those with a plain `cancel`). Sessions stay open for later
rounds.

Order: commit the intent (§7, `tree_ops`), which fences the subtree against
spawn, resume and steer; drop every queued turn as a C1 queued cancel
(`cancelled`, `acknowledged`, `quiescent`); send each running turn the
existing cancel order (C1 §3.5) with the same `force_after_ms`; with `wait`,
wait for every one to settle; mark the intent done, which lifts the fence.
Without `wait` the reply comes after the queued turns are dropped and every
order is sent; the fence lifts when the last running turn settles.

```json
{"node":"s_b4…","tree":true,"queued_cancelled":5,"running":2,
 "turns":[{"turn":"s_c1…/3","state":"cancelled","cancel":{"outcome":"acknowledged","cleanup":"quiescent", "…":"…"}}],
 "total":2,"cleanup":"quiescent"}
```

`turns` lists at most 64 running turns (`total` counts all); `cleanup` is
`pending` until every running turn has settled, then `quiescent` only if
every one is. A repeat while the operation runs waits for it and returns its
result; a repeat after it ends starts a new one (and, on a settled subtree,
cancels nothing). Errors as `cancel`, plus `root_not_found`.

### 3.9 Subtree `close`

CLI: `via close ID --tree [--mode graceful|force] [--deadline-ms N]`;
`via close r_…` (a root close is always a tree close).

Params: `session` or `root`, `handle`, `tree?`, `mode?`, `deadline_ms?`;
`op_key?` only with `session`, as today. Order: commit the intent, which
sets the node's subtree admission to `closing` (a root's state to
`closing`) so nothing new enters; close every session bottom-up, deepest
first, each through the existing close path with the given mode and
deadline; then close the node itself (a session through its own close, a
root by setting `closed`). Bottom-up means an owner closes only after all
its children did, so every child's last notice is in its mailbox first.

```json
{"node":"r_9c2kq7m1zt4a","state":"closed","closed_sessions":5,"cancelled_turns":2,
 "cleanup":"uncertain","uncertain_sessions":["s_a…"],"uncertain_total":1}
```

`cleanup` is `quiescent` only if every closed session's cleanup was;
`uncertain_sessions` lists at most 64 (each session's own close result,
with its `leftovers`, is in that session's `status` and close replay).
Idempotent: a repeat during the operation waits for it; after it, returns
the stored result. Errors as `close`, plus `root_not_found`.

### 3.10 `status` and `list`

- Session `status` adds `parent` (nullable), `root` (nullable), `depth` (0
  outside a tree), `children: {open, active}` and `mailbox: {head,
  acked_through}` (zeros when it has never had children).
- `status` with `root` returns `{root_id, state, label, limits, ceiling,
  deadline_at, created_at, children: {open, active}, tree: {open_sessions,
  queued_turns, running_turns, operation}, mailbox: {head, acked_through}}`;
  `operation` is the open tree operation's kind or `null`.
- `list` adds `parent?` (direct children) and `root?` (the whole tree); at
  most one of them. Summaries add `parent` and `depth`. Paging is
  unchanged (C1 §3.10).

### 3.11 New error kinds

| Code | `kind` | When |
|---|---|---|
| -32022 | `root_not_found` | an `r_` id that does not exist |
| -32023 | `bound_exceeds_parent` | §4; `data: {field, dimension, parent}`, `dimension` ∈ `mode`, `network`, `write_roots`, `passthrough` |
| -32024 | `tree_limit` | §6; `data: {limit, max}`, `limit` ∈ `max_children`, `max_depth`, `tree_sessions` |
| -32025 | `tree_deadline_passed` | a receipt in a tree whose `deadline_at` has passed; `data.deadline_at` |
| -32026 | `children_open` | plain `close` of a session with open children; `data.open_children` |

Reused: `invalid_handle` (`data.field: "parent_handle"`), `session_closed`
(`data.field: "parent"`, also for a closing or closed root),
`admission_refused` (`data.reason: "tree_operation"`), `wait_timeout`
(`data: {queued, running}` for a tree wait). New failure class
`deadline_tree` (§6.4). Enums decode unknown values as today (C1 §1).

## 4. Bounds: child ≤ parent

The **parent's bound** is the root's ceiling (absent: no ceiling) or the
parent session's latest accepted turn's effective bound (queued turns
included: the same turn whose values P5 inheritance uses). The **child's bound** is its spawn's or
resume's effective bound as the route will enforce it (the plan's
`effective_bound`). The check runs at the child's spawn receipt and at every
child resume receipt; it refuses and never clamps.

| Dimension | Order | Child ≤ parent when |
|---|---|---|
| `mode` | `read_only` < `workspace_write` < `full` | child mode ≤ parent mode |
| `network` | `false` < `true` | child `network` ≤ parent `network` |
| write roots | `read_only`: none; `workspace_write`: the session's `cwd` plus `extra_write_dirs` (a root ceiling: its `write_roots`); `full`: everything | when the child's mode is `workspace_write`, each of its write roots lies inside one of the parent's (after resolving symlinks at check time; equal paths count), unless the parent is `full` |
| passthrough | none → any | a child with non-empty `vendor_args` needs a parent bound of `full` with `network: true` (or no ceiling) |

*Not bound dimensions*, by design:

- **Deadlines** (`wall_ms`, `idle_ms`). Children outliving the parent's turn
  is the point of the mailbox. The tree-wide limit in time is the aggregate
  deadline (§6.4).
- **`max_steps`, `effort`, `output_schema`, model, harness.** These shape a
  turn's work, not what it is allowed to touch; comparing them across
  harnesses has no defined meaning. They are caller policy.

*Passthrough:* VIA's reserved-flag matching for `vendor_args` is
best-effort, not a security boundary (C1 §4). Under a narrower parent it
would be the one way to widen a child's bound, so a bounded parent refuses
it outright.

*Re-checks:*

- **Every resume**, including a resume whose bound is inherited, because
  the parent's bound may have narrowed since. A resume that would exceed it
  is refused; the caller passes an explicit narrower bound
  (`.repo-context/invariants.md` 10: nothing changes a bound silently).
- **Turns already accepted are not re-checked.** A queued or running child
  turn keeps the bound frozen at its receipt (C1 §7.3) when the parent later
  narrows; the parent's narrowing does not retroactively stop it. A caller
  who wants that cancels the subtree.
- **Cancel** needs no bound check: it only reduces activity, and authority
  (§2) is checked when it executes.

*Limitation:* write-root containment is a path check at receipt. The
vendor's own sandbox enforces the child's bound at run time (C1 §4.2); a
directory replaced by a symlink after the check is not re-examined. On
routes that only admit `full`, a bounded parent cannot have children on
those routes at all; that is the honest result of the rule.

## 5. Mailbox semantics

### 5.1 What is delivered

Each direct child's turn produces exactly one notice when it reaches a
terminal state, whatever the state (`completed`, `failed`, `cancelled`,
`unknown`) and whatever ended it (vendor terminal, cancel, close, deadline,
a queued turn dropped, restart recovery). A late revision of an `unknown`
turn (C1 §7.6) produces one more notice with the new `revision`. Notices of
grandchildren go to the child's mailbox, not the root's; tree `wait` covers
the whole subtree.

The notice row commits **in the same Store transaction** as the turn's
terminal (or revision), with the owner's `head` advanced. A terminal and its
notice therefore exist together or not at all: no outbox, no dispatcher, no
replay pass.

### 5.2 State machine

```text
            child terminal / revision commits (same transaction)
 (none) ───────────────────────────────────────────────────▶ pending   (seq > acked_through)
                                                                 │
                                    mailbox/ack through ≥ seq    ▼
                                                            acknowledged (seq ≤ acked_through)
```

Reading is not a transition. There is no claimed, delivered or disposed
state and no generation, for these reasons:

- **Claims and generations** in T3 fence a *push*: a cohort injected into a
  parent's turn must not be injected twice, or into a turn that was
  interrupted. VIA delivers by *pull* (the decision record, §3 point 3), and
  one monotonic cursor per owner already says what is handled. A notice is
  identified by (turn address, revision), so a revision is a new notice, not
  a new generation of the old one.
- **"Delivered"** (shown to a reader) would need a write on every read and
  would mean nothing VIA acts on. Reads stay side-effect-free, like every C1
  read.
- **Disposal** has nothing to dispose: no notice is ever in flight to a
  parent's turn. What the brief's cases do:
  - *Parent's turn cancelled or interrupted:* nothing; the mailbox belongs
    to the parent, not to a turn.
  - *Parent's turn ended while children run:* notices accumulate; the parent
    (or its caller) reads them when it next acts. Nothing is lost and nothing
    is woken (§12).
  - *Parent closed:* by tree close, all children closed first, so no new
    notice can arrive; pending ones stay readable and can still be
    acknowledged. The close result reports `mailbox.pending`.

### 5.3 At least once, and why

A notice is returned by every read after `acked_through` until the owner
acknowledges it. At-most-once would mean marking a notice consumed when it
is read, and a lost reply, a crashed coordinator or a compacted context
would then lose a completion, which is the failure the mailbox exists to
remove. A duplicate costs one idempotent `result` read. Callers dedupe by
turn address and revision; the coordination skill acknowledges after it has
recorded the outcome in its table (§10.1).

### 5.4 `unknown` turns and late revisions

An `unknown` child turn is terminal: it produces a notice, counts as settled
for tree `wait`, and its queued successors are cancelled (C1 P6), each with
its own notice. If late evidence revises it, the revision's transaction
appends a notice with `revision` + 1. A caller that has already acknowledged
the `unknown` notice sees the revision as a new pending notice. A revision
cannot happen after the child is closed (the Store refuses revising a closed
session's turn, runtime §6), so a closed tree's mailbox is final.

## 6. Caps, kept distinct

| Cap | Scope | Default | Hard bound | Counts | Refusal |
|---|---|---|---|---|---|
| Concurrency | daemon | `harness_processes.limit` 8 | as today | running harness processes; queued turns 8/session, 128/daemon | unchanged: wait for a slot, `queue_full`, `admission_refused` |
| Fan-out | per parent | root `max_children` 32 | 32 | **open** direct children (not closed) | `tree_limit` `max_children` |
| Depth | per tree | root `max_depth` 1 | 4 | depth of the new child | `tree_limit` `max_depth` |
| Tree size | per tree | — | 256 open sessions | open sessions in the tree | `tree_limit` `tree_sessions` |
| Aggregate deadline | per tree | none | — | absolute `deadline_at` | §6.4 |

### 6.1 Concurrency

Unchanged. Ownership adds no concurrency cap: children compete for
harness-process slots like any session. One tree can occupy every slot;
that is acceptable until observed (decision record §6).

### 6.2 Fan-out, depth and tree size

Fan-out counts open children, so closing a finished child frees its place;
a coordinator that runs many tasks over time closes them as it goes (the
skill already does, §9). Depth and the 256-session tree bound are what keep
every tree query (authority walk, subtree scans, tree operations) bounded:
an authority check reads at most three ancestor sessions and the root. Limits
are set once at `root/open` and are immutable; per-node narrowing (a lead
that may delegate whose workers may not, beyond what `max_depth` expresses)
is deferred to the MCP design.

### 6.3 Why limits sit on the root only

The root is where the caller states policy for the whole delegation. A
per-node limit is needed only once agents delegate on their own (MCP), and
then it is "child ≤ parent" again, applied to limits; the schema leaves room
(§7.1).

### 6.4 Aggregate deadline

`deadline_at` is absolute, stored on the root and immutable, so it survives
retries, resumes, replacement sessions and daemon restarts. Every turn in
the tree runs under `min(its own wall deadline, deadline_at)`:

- **Receipts** (`spawn` under the root, `resume` of a tree session) at or
  after `deadline_at`: `tree_deadline_passed`.
- **A queued turn** reaching dispatch at or after `deadline_at` ends
  `failed(deadline_tree)` without submission: a new C1 transition `queued →
  failed`, with no vendor I/O and `cancel: null`.
- **A running turn** whose effective wall deadline is the tree's ends as a
  Core deadline does (C1 §7.6 "Core deadline" row), class `deadline_tree`
  instead of `deadline_wall`, `cancel` filled. Precedence among deadlines
  and caller cancels is the existing table's.

`deadline_tree` tells the caller that resuming with more time will not help:
the tree is out of time. Extending a deadline is not offered (§14 Q6).

## 7. Store schema v11

### 7.1 Tables and columns

```sql
CREATE TABLE roots (
  id TEXT PRIMARY KEY,
  handle_hash BLOB NOT NULL CHECK(length(handle_hash)=32),
  receipt TEXT NOT NULL,                 -- the root/open result
  state TEXT NOT NULL CHECK(state IN ('open','closing','closed')),
  max_children INTEGER NOT NULL CHECK(max_children BETWEEN 1 AND 32),
  max_depth INTEGER NOT NULL CHECK(max_depth BETWEEN 1 AND 4),
  deadline_ms INTEGER,                   -- absolute Unix ms, NULL = none
  ceiling TEXT,                          -- bound JSON, NULL = none
  mail_head INTEGER NOT NULL DEFAULT 0,
  mail_acked INTEGER NOT NULL DEFAULT 0 CHECK(mail_acked BETWEEN 0 AND mail_head),
  close_result TEXT, label TEXT,
  created_ms INTEGER NOT NULL, updated_ms INTEGER NOT NULL);
CREATE TABLE root_keys (
  key TEXT PRIMARY KEY, root_id TEXT NOT NULL REFERENCES roots(id),
  identity_len INTEGER NOT NULL,
  identity_sha256 BLOB NOT NULL CHECK(length(identity_sha256)=32),
  receipt TEXT NOT NULL);
ALTER TABLE sessions ADD COLUMN tree_root TEXT REFERENCES roots(id);
ALTER TABLE sessions ADD COLUMN parent_session TEXT REFERENCES sessions(id);
ALTER TABLE sessions ADD COLUMN depth INTEGER NOT NULL DEFAULT 0 CHECK(depth BETWEEN 0 AND 4);
ALTER TABLE sessions ADD COLUMN mail_head INTEGER NOT NULL DEFAULT 0;
ALTER TABLE sessions ADD COLUMN mail_acked INTEGER NOT NULL DEFAULT 0;
CREATE INDEX sessions_tree ON sessions(tree_root, state) WHERE tree_root IS NOT NULL;
CREATE INDEX sessions_children ON sessions(tree_root, parent_session, state)
  WHERE tree_root IS NOT NULL;
CREATE TABLE mail (
  owner TEXT NOT NULL,                   -- root id or parent session id
  seq INTEGER NOT NULL CHECK(seq >= 1),
  child TEXT NOT NULL, turn INTEGER NOT NULL,
  revision INTEGER NOT NULL CHECK(revision >= 0),
  notice TEXT NOT NULL, at_ms INTEGER NOT NULL,
  PRIMARY KEY(owner, seq), UNIQUE(child, turn, revision),
  FOREIGN KEY(child, turn) REFERENCES turns(session_id, number)) WITHOUT ROWID;
CREATE TABLE tree_ops (
  id INTEGER PRIMARY KEY,
  root TEXT NOT NULL REFERENCES roots(id),
  node_session TEXT REFERENCES sessions(id),   -- NULL: the root itself
  kind TEXT NOT NULL CHECK(kind IN ('cancel','close')),
  params TEXT NOT NULL,                  -- mode, deadline, force_after_ms
  created_ms INTEGER NOT NULL, done_ms INTEGER, result TEXT);
CREATE INDEX tree_ops_open ON tree_ops(root) WHERE done_ms IS NULL;
PRAGMA user_version=11;
```

Rules the Store enforces in its batches (cross-row or cross-column, so not
expressible as `ALTER TABLE` column constraints):

- `tree_root` is null exactly when `depth` is 0; `parent_session`, when
  set, names a session of the same tree at `depth − 1`; a child of the root
  has `parent_session` null and depth 1.
- `mail.owner` is the child's `parent_session`, or its `tree_root` when that
  is null. The Store derives it from the child row; Core never supplies it.
- A batch that terminalizes or revises a turn of a tree session must carry
  that turn's notice, and a batch for a session outside a tree must not;
  the Store refuses a mismatch as a constraint failure. This makes a missed
  notice a test failure rather than a silent gap.
- A session's `mail_acked` ≤ its `mail_head`, checked by the ack batch.

Room left for later, not built: a root `limits` widening to per-node limit
columns; a `wake` claim table (§12).

### 7.2 Migration

Current policy refuses an older Store and asks the user to recreate it
(runtime §6), because no schema has been released. v11 is purely additive
(four tables, five nullable or defaulted columns, three indexes), and the
owner's daily use keeps a populated v10 Store. The design therefore proposes the first real migration: v10 → v11 in one transaction
with the `user_version` bump, run only after the read-only version
inspection, existing rows untouched (all sessions start outside any tree).
Older than v10 keeps today's refusal. This changes a recorded policy, so it
is owner question Q4 (§14); the fallback is today's recreate-the-Store
refusal, with no other change to this design.

## 8. Recovery

Every new state has one rule: commit the fact or intent before acting, and
make restart recovery either replay it or prove it moot. Restart recovery
(C1 §7.5, runtime §7) runs first as today; the steps below run after it and
before admission.

| State | Commit point | After a crash |
|---|---|---|
| Root | `root/open` transaction (row, hash, key) | exists or not; a keyed retry replays the receipt |
| Child edge, caps, bound | the spawn receipt transaction, with the checks inside it (§8.1) | exists with its receipt or not at all |
| Notice | the turn's terminal or revision transaction (§5.1) | exists exactly when the terminal does, including terminals that restart recovery commits (`unknown`, cancelled successors): those recovery batches carry notices too |
| Ack cursor | one monotonic update | at its last committed value; a retry of the same `through` is idempotent |
| Tree cancel | `tree_ops` row, then per-session batches | §8.2 |
| Tree close | `tree_ops` row with the subtree's admission set `closing`, then per-session closes | §8.3 |
| Aggregate deadline | absolute `deadline_ms` on the root | applied by the dispatch check and each turn's deadline after restart (§6.4) |

### 8.1 Atomic claims at spawn and resume

The receipt transaction re-reads, under the single writer, the parent's open
state, the open tree operations covering it, the parent's open children, the
tree's open sessions and the root's deadline, and commits only if all pass.
Two spawns racing for the last fan-out place therefore cannot both commit;
the loser gets `tree_limit`. The bound check is computed by Core from the
parent's latest accepted turn; the batch carries that turn's number as an
expected version, and the Store refuses the commit if the parent has since
accepted a newer turn. Core then re-reads and re-checks once; a second
conflict is `admission_refused` (`data.reason: "parent_changed"`), safe to
retry.

### 8.2 Tree cancel

1. Commit the `tree_ops` row (`kind: cancel`). From here the subtree is
   fenced (§3.8).
2. Drop queued turns session by session, each batch within the Store
   transaction caps (runtime §8: 128 events, 1 MiB), each with its notices.
3. Send cancel orders to running turns; their terminals commit as usual,
   with notices.
4. When no turn in the subtree is queued or running, commit `done_ms` and
   the result.

On restart with the row still open: turn recovery has already made every
submitted turn `unknown` and cancelled queued successors of `unknown` turns;
the replay drops every remaining queued turn in the subtree (with notices),
so nothing the caller cancelled can dispatch after restart, then marks the
row done with `result.recovered: true`. The caller's repeat of the cancel
gets that result.

### 8.3 Tree close

1. Commit the `tree_ops` row (`kind: close`) and, in the same transaction,
   set admission `closing` on every open session of the subtree and
   `closing` on a root node. If the subtree's sessions do not fit one
   transaction's caps, the first transaction holds the row and the node
   itself, and later batches extend `closing` downwards; the fence (§3.4)
   already refuses new work for every session the open row covers.
2. Close sessions bottom-up through the existing close path. The
   `closing` marks set in step 1 are this operation's own admission step:
   the close path treats them as such, not as another close in progress
   to wait for.
3. Close the node itself; commit `done_ms` and the result, and the root's
   `closed` state and `close_result` for a root node.

On restart with the row open: the replay sets `closing` on every subtree
session not yet closed, then relies on the existing restart rule that
finishes sessions left `closing` (C1 §3.14, daemon stop), deepest first,
then closes the node and marks the row done.

### 8.4 Interaction with `unknown`

Recovered `unknown` turns get notices in the recovery transaction. Tree
`wait` treats them as settled. A tree cancel or close treats them as
already terminal. A late revision appends a notice (§5.4); it never
reopens a settled subtree, since `unknown` → terminal is not a queued or
running state.

### 8.5 Daemon stop

`daemon/stop --drain` is unchanged. `--force` closes, as today, every
session with unfinished work. It ignores `children_open` so the daemon can
stop: a parent closed this way keeps its open children, their notices still
append to its mailbox, they stay controllable through the root's handle, and
no new child can be spawned under it. Roots are not touched. This is the
only way an owner can be closed while it has open children; it is reported
in the parent's close result (`open_children`).

## 9. Context inheritance: none

A child receives exactly what its spawn passes: prompt, instructions, cwd,
harness, model, effort, bound, deadlines, schema and vendor options. Nothing
comes from the parent: not its transcript, final text, instructions, model,
bound (the bound is only *compared*), cwd, environment, labels or handle.
Reasons:

- **Policy.** Choosing what a child knows is the caller's decision (the
  decision record, §3 point 2); the brief is how the caller says it.
- **Privacy and authority.** A parent's transcript can hold secrets and its
  handle is bearer authority; neither should flow to a child by default.
- **Harness neutrality.** A Codex parent's history is not a Claude prompt;
  packaging context across harnesses is the separate handoff feature (plan
  §3.5, P2), which would be explicit when built.
- **Cost and determinism.** A child's prompt is exactly what the caller
  wrote, at a size the caller controls. T3 also passes no history to a
  delegated child.

## 10. Consumers

### 10.1 The coordination skill

On today's CLI plus this design (slice O6 rewrites the skill):

```bash
via root open --label "$RUN_ID" --deadline-ms 14400000 \
  --handle-file "$RUN/root.handle" --idempotency-key "$RUN_ID-root" --json > "$RUN/root.json"
ROOT=$(jq -r .root_id "$RUN/root.json")
via spawn … --parent "$ROOT" --parent-handle-file "$RUN/root.handle" \
  --idempotency-key "$RUN_ID-$TASK" --background --json      # child handle not needed
via mailbox "$ROOT" --wait-ms 30000 --json                     # what finished, not yet handled
via result s_…/N --json                                        # per notice
via mailbox ack "$ROOT" --through N --handle-file "$RUN/root.handle"
via resume s_… --handle-file "$RUN/root.handle" …              # fix rounds, root's handle
via wait --tree "$ROOT"; via close "$ROOT" --handle-file "$RUN/root.handle"
```

What the skill no longer keeps: one handle per worker, the per-turn wait
loop, and the "did I see this completion" column. The task table keeps
policy (task, brief, round, review state). After a restart, `via list --root`
and an unacknowledged `via mailbox` read rebuild the rest.

### 10.2 A future VIA MCP server

Tools map one to one onto C1: `delegate` = `spawn` with `parent` set to the
caller's node; `children` = `list --parent`; `mailbox`, `ack`; `wait_tree`;
`cancel_tree`, `close_tree`; `result`, `status`. The credential question
belongs to the MCP design: VIA does not know any session's handle (it keeps
only the hash), so an agent session's MCP server needs a VIA-minted
credential authorizing that session's subtree and spawns under it, and
nothing above it. The authority rule of §2 extends to it unchanged ("a
node's credential covers its descendants"). An external coordinator using
the MCP server acts as its root.

## 11. Question relay (owner decision, plan §7.3 item 4)

Today L3 declines every vendor request under a deadline and records it
(`auto_declined_requests`, invariant 10). Relaying a child's *question* (not
an approval) to its parent would hold the child's turn open waiting for an
answer, add a notice kind and an answer verb, and change invariant 10's
"never ask" for that case.

**Recommendation: not now.** Each notice already carries
`auto_declined_requests_total`, so a parent sees that a child asked
something and can resume it with the answer; that covers the observed need
at no new state. Revisit with the MCP server if declined questions are
observed to block real work. If built: questions only, never approvals; a
`question` notice in the same mailbox; an `answer` verb; the child's
request held under a bounded deadline, then declined as today.

## 12. Deferred: waking a parent

Not built (decision record §3 point 3). If an agent parent whose turn has
ended must be resumed when its children finish, the smallest addition is an
opt-in per child-owning session: when its mailbox has pending notices and it
is idle, VIA queues one turn whose prompt says only how many notices are
pending, records a claim `(owner, through_seq, turn)` in the same
transaction, and wakes again only for notices after `through_seq`. An
`unknown` wake turn is never resent (C1 §7.5); its notices stay pending
until acknowledged. This needs the owner to allow VIA to write that prompt.

## 13. Limitations

- Delivery is at least once (§5.3).
- Tree cancel and settled wait are snapshots; tree close is the only
  operation that keeps a subtree shut.
- Write-root containment is a receipt-time path check (§4).
- Children compete with everyone for harness-process slots (§6.1).
- No retention: notices and roots stay until the general retention work
  (`via-jm4.18`) covers them.
- A bounded parent cannot have children on routes that admit only `full`,
  and its children cannot use `vendor_args`.

## 14. Open questions for the owner

| # | Question | Recommendation |
|---|---|---|
| Q1 | Root entity (`r_`) for callers that are not VIA sessions | Yes: today's coordinators are not sessions; session-only parents would serve nobody until MCP |
| Q2 | Pull-only, at-least-once delivery with an ack cursor; no auto-wake | Yes; revisit waking with the MCP server (§12) |
| Q3 | Ancestor handles authorize every mutation of descendants | Yes: one handle per run for the coordinator; a narrower handle never reaches up |
| Q4 | First real Store migration (v10 → v11, additive) instead of recreating the Store | Yes: dogfood Stores hold history and the change is additive (§7.2) |
| Q5 | Question relay | Not now; notices carry declined-request counts (§11) |
| Q6 | Aggregate deadline immutable | Yes; a caller that needs more time opens a new root |
| Q7 | Plain `close` of a parent with open children refused, not cascaded | Yes: explicit `--tree`; `daemon/stop --force` is the one exception (§8.5) |
| Q8 | Children of a bounded parent refuse `vendor_args` | Yes: passthrough is best-effort matching and would otherwise widen the bound |
| Q9 | Apply the proposed `AGENTS.md` and invariant 14 wording (decision record §3) | Yes, when this design is accepted |
