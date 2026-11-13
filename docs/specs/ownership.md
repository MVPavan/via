# Ownership layer: roots, children, mailbox and tree operations

Status: accepted design, 2026-11-13 (bead via-dz3, phase 1), approved after
four review rounds, with owner decisions D1–D3 taken as recommended. Boundary decision and the
owner decisions it needs: `docs/brainstorms/ownership-decision.md`. Build
plan: `docs/workstreams/ownership/roadmap.md`. Once a slice lands, its part
of this design moves into C1 (`docs/specs/via-api-v1.md`) and the runtime
contract (`docs/specs/runtime-contracts.md` §6, §8); until then this file is
the source.

**Rule for every choice below: the smallest mechanism that serves a
coordinator now.** Today's coordinator is an interactive agent that calls the
`via` CLI (`skills/via-coordinator/SKILL.md`). Agent parents that delegate
through a future VIA MCP server (next-phase plan §7.2 item 7) are allowed
for, but nothing here is built only for them.

## 1. Model

| Term | Meaning |
|---|---|
| **Root** | The caller-held top of an ownership tree: id `r_` + 12 lowercase Crockford base32, a caller handle (hashed at rest), the tree's limits, an optional permission ceiling and a mailbox. No agent, turns or events. States `open`, `closing`, `closed`. |
| **Child** | A session spawned with a `parent`. Its owner is fixed at spawn. A session spawned without `parent` is outside every tree, exactly as today. |
| **Parent** (owner) | The root or the session named by a child's `parent`. A session can be a parent only if it is itself in a tree. |
| **Tree** | A root and every session below it. Every tree has exactly one root; a session belongs to at most one tree. |
| **Depth** | A child of the root has depth 1; a child of a depth-*d* session has depth *d*+1. |
| **Ancestors** of a session | Its parent, its parent's parent and so on, up to and including the root. |
| **Subtree** of a node | The node's descendants, without the node itself. |
| **Mailbox** | Per parent: an ordered list of completion notices from its direct children, with a dense `seq` from 1 and an acknowledgement cursor `acked_through`. |
| **Notice** | One record that a direct child's turn reached a terminal state, or that an `unknown` turn was revised. Identity: **(turn address, revision)**. |
| **Tree operation** | A subtree cancel or close, recorded as a durable intent before it acts. Its **coverage** (what it fences) and its **targets** (what it acts on) are defined separately (§3.8). |

```text
r_9c… (root: handle, limits, ceiling, mailbox)
├── s_a…  depth 1  (its turns' notices → root's mailbox)
├── s_b…  depth 1  (may own children only if max_depth ≥ 2)
│   └── s_c…  depth 2  (notices → s_b…'s mailbox)
└── s_d…  depth 1
```

What does not change: a session still has one route, one queue and one
handle; turns, envelopes and events are untouched except for the
aggregate-deadline failure (§6.3). Ownership is a relation between sessions
and adds no turn-level state.

**Bounded and unbounded queries.** Live state is bounded: a tree has at most
256 open sessions (§6.2), each with at most one running and eight queued
turns, and only open sessions can have nonterminal turns. History is not
bounded: closed sessions and notices stay (no retention yet). Every tree
operation, settled check and status count reads **open** sessions only.
Everything that reads history (`list --root`, `mailbox`) is a cursor-paged
scan with C1's page bounds (examined rows and 1 MiB), never a whole-tree
aggregate. The one fact that outlives a session's close and still matters
is cleanup not yet proved; it is read from the durable evidence rows
themselves, with a fixed scan bound (§3.11), not from closed history.

## 2. Authority

> **Moved to C1 (O2, via-dz3.2):** the root handle's authority over its
> children, `parent_handle` and the credential-sensitive retry identity
> (C1 §2, §3.2). **Moved to C1 §2 (O3, via-dz3.3):** ancestor sessions'
> handles across levels.

- **Own handle.** As today, a session's handle authorizes `resume`, `steer`,
  `cancel` and `close` of that session.
- **Ancestor handles.** A node's handle also authorizes those mutations, and
  the ownership mutations (`mailbox/ack`, tree cancel and close), on every
  descendant: a root's handle covers its whole tree; a session's handle
  covers its subtree. A descendant's handle never authorizes an ancestor or
  a sibling. The existing `handle` member is checked against the target's
  hash, then each ancestor's (at most three sessions and the root). The
  error stays `invalid_handle`.
- **Spawning a child** needs authority over the parent: `parent_handle` is
  the parent's handle or an ancestor's. The child still gets its own
  `handle` (required on the wire, as today).
- **Retry identity is credential-sensitive.** Every keyed request's identity
  is its params byte slice with each handle replaced by its hash (runtime
  §6). A retry that presents a *different* valid handle (the child's
  instead of the root's, or another ancestor's) is `idempotency_conflict`,
  as any other byte change.
- **Order of checks** for a keyed mutation: parse; target (and parent)
  exist; handles authenticate; **key lookup and replay**; only then the
  current-state checks (parent open, fences, caps, bounds, deadline,
  queue). A keyed retry therefore returns its original receipt even after
  the parent closed, the fan-out filled, an ancestor narrowed, a tree
  operation started or the deadline passed (C1 P4, runtime §6).
- Edges are immutable and authority is checked when each request executes.
- Reads (`list`, `status`, `mailbox`, tree `wait`) need no handle, as all C1
  reads (P3). A notice holds metadata only (§3.5).

*Why existing handles and not a new credential:* the caller already holds
them, they are hashed and never returned, and their trust boundary (C1 §2)
is the right one for a caller-side coordinator. An agent parent behind MCP
needs a VIA-minted credential scoped to its subtree; that belongs to the MCP
design (§10.2).

## 3. C1 surface

### 3.1 Summary

| Method / change | CLI | Handle | Retry-safe by | Result |
|---|---|---|---|---|
| `root/open` (new) | `via root open` | caller-supplied | `idempotency_key` | root receipt |
| `spawn` + `parent`, `parent_handle` | `via spawn … --parent ID --parent-handle-file F` | child's + parent's | `idempotency_key` | spawn receipt + `parent`, `root`, `depth` |
| `resume`, `steer`, `cancel`, `close` | unchanged | own or an ancestor's | unchanged | `resume` rechecks bounds (§4); plain `close` refuses open children |
| `mailbox` (new) | `via mailbox ID` | no | read-only | notices page, long-poll |
| `mailbox/ack` (new) | `via mailbox ack ID --through N` | parent's or an ancestor's | monotonic | cursor |
| `wait` + `tree` | `via wait --tree ID` | no | read-only | settled snapshot |
| `cancel` + `tree` | `via cancel ID --tree [--op-key K]` | node's or an ancestor's | `op_key` (§3.8) | operation result |
| `close` + `tree`; any root close | `via close ID --tree [--op-key K]`; `via close r_…` | node's or an ancestor's | `op_key` (§3.8) | operation result |
| `status` + ownership fields; accepts `root` | `via status ID` | no | read-only | session or root status |
| `list` + `parent`, `root` filters | `via list --parent ID`, `--root R` | no | read-only | page + `parent`, `depth` |

`ID` is a session or root id; the CLI maps `r_` to the `root` member and
`s_` to `session` (or `parent`). Methods that accept either take exactly one
of `session` and `root`; both or neither is `invalid_params`.

### 3.2 `root/open`

> **Moved to C1 §3.15 (O2, via-dz3.2)** with `label`, `limits` and the key;
> `ceiling` and `max_depth` up to 4 with O3 (via-dz3.3); `deadline_ms`
> with O5 (via-dz3.4).

CLI: `via root open [--label L] [--max-children N] [--max-depth N]
[--deadline-ms N] [--ceiling-bound B [--ceiling-allow-dir D]…
[--ceiling-network]] [--idempotency-key K] [--handle-file F|--handle-stdin]`

Params, with C1's existing input rules:

- `handle` (required): C1 §2's form and CLI sources; the CLI generates one
  when absent and prints it once in the receipt line (C1 P2).
- `label?`: ≤ 120, as `spawn`.
- `limits?: {max_children?, max_depth?}`: `max_children` 1–32, default 32;
  `max_depth` 1–4, default 1.
- `deadline_ms?`: positive; converted once to an absolute `deadline_at` at
  receipt.
- `ceiling?`: C1's `bound` shape `{mode, extra_write_dirs, network}`, with
  the same 32 KiB encoded limit at receipt. For a ceiling, the write roots
  of `workspace_write` are `extra_write_dirs` (a root has no `cwd`); each
  must be absolute. Absent: no ceiling.
- `idempotency_key?`: C1's key rule (1–64 printable ASCII). Scope: per
  Store, in a namespace of its own (`root_keys`), kept for the root's
  lifetime. Same key, same handle hash, byte-identical params → the stored
  receipt; otherwise `idempotency_conflict`. A replay returns the original
  `deadline_at`.

```json
{"root_id":"r_9c2kq7m1zt4a","state":"open","label":"auth-fixes",
 "limits":{"max_children":32,"max_depth":1},"deadline_at":"2026-11-13T18:00:00Z",
 "ceiling":{"mode":"workspace_write","extra_write_dirs":["/work/repo"],"network":false},
 "created_at":"…"}
```

The receipt and root `status` are bounded by construction (ceiling 32 KiB,
label 120, fixed fields). Committed in one transaction (root row, handle
hash, key) before the reply. Errors: `invalid_params`, `store_error`,
`admission_refused` (disk floor, WAL limit, as other receipts).

### 3.3 `spawn` with a parent

> **Moved to C1 §3.2 (O2, via-dz3.2)** for a root `parent`: checks 1 and
> 4, the receipt members; a session `parent`, checks 3 and 5 with O3
> (via-dz3.3); check 2 and `effective.tree_deadline_at` with O5
> (via-dz3.4).

New params: `parent?` (`s_…` or `r_…`) and `parent_handle?` (required with
`parent`, else `invalid_params`; CLI `--parent-handle-file F` or
`VIA_PARENT_HANDLE`, never argv by default).

After authentication and key replay (§2), checked inside the receipt
transaction so concurrent spawns cannot both pass (§8.1):

1. the parent is open: a root in state `open`, a session with admission
   `open` (`session_closed`, `data.field: "parent"`); no open tree operation
   covers the parent (`admission_refused`, `data.reason: "tree_operation"`);
2. the tree's deadline has not passed (`tree_deadline_passed`);
3. depth: parent depth + 1 ≤ the root's `max_depth` (`tree_limit`,
   `data.limit: "max_depth"`);
4. fan-out: the parent's open children < `max_children` (`tree_limit`,
   `"max_children"`); tree size: the tree's open sessions < 256
   (`tree_limit`, `"tree_sessions"`);
5. bounds: the child's effective bound ≤ every ancestor's current bound and
   the root's ceiling (§4) (`bound_exceeds_parent`).

The receipt gains `parent`, `root` and `depth`; `effective` gains
`tree_deadline_at` (nullable). Nothing is inherited from the parent (§9).

### 3.4 Changes to `resume`, `steer`, `cancel` and `close`

> **Moved to C1 §2, §3.3 and §3.6 (O3, via-dz3.3):** authority, the
> resume bound re-check, `children_open` and the close result members.
> **Moved to C1 §3.3–§3.6 and §3.18 (O4, via-dz3.5):** the tree-operation
> refusals. **Moved to C1 §3.3 (O5, via-dz3.4):** the tree deadline.

- Authority per §2; key replay before the checks below.
- `resume` of a child rechecks bounds (§4) against every ancestor's current
  bound and the ceiling, whether its bound is given or inherited, and is
  refused after the tree deadline (`tree_deadline_passed`).
- `resume` and `steer` of a session that is a target of an open tree
  operation are refused (`admission_refused`, `tree_operation`).
- Plain `close` of a session that has open children is refused
  `children_open` (`data.open_children`), in both modes; the caller closes
  the tree or the children first. `daemon/stop --force` is the exception
  (§8.6).
- Plain `cancel` is unchanged and allowed during a tree operation: it only
  reduces activity. Cancel needs no bound check (decision record, owner
  decision D2).
- A session close result gains `mailbox: {head, acked_through, pending}`
  and `open_children` (non-zero only after a forced daemon stop, §8.6).

### 3.5 `mailbox`

> **Moved to C1 §3.16 (O2, via-dz3.2).**

CLI: `via mailbox ID [--after N] [--limit N] [--wait-ms N] [--follow]`

Params: `parent` (`s_…` or `r_…`), `after?` (default: the current
`acked_through`, so a bare read returns what is not yet acknowledged),
`limit?` (default 100, max 1000), `wait_ms?` (default 0, max 30,000).

```json
{"parent":"r_9c2kq7m1zt4a","notices":[
  {"seq":7,"child":"s_7f3k9q2mzr4c","turn":"s_7f3k9q2mzr4c/2","label":"fix-login",
   "state":"completed","revision":0,"failure_class":null,"stop_reason":"end_turn",
   "cleanup":null,"ended_at":"…","auto_declined_requests_total":0,"warnings":[]}],
 "next_after":7,"head":9,"acked_through":6,"more":true}
```

- A notice is metadata of the terminal: `state`, `revision`,
  `failure_class`, `stop_reason`, `cancel.cleanup` (or `null`), the
  envelope's warning codes, the count of auto-declined vendor requests
  (§11), the child's `label`. At most 4 KiB encoded; never text, structured
  output or vendor data. The envelope stays with `result <turn>`.
- Paging and long-poll follow `events` (C1 §3.11): a bounded scan in `seq`
  order, cut at `limit` and 1 MiB; `wait_ms` long-polls until a notice
  after `after` commits, with the 5 s safety recheck; `daemon_stopping` at
  final shutdown. `--follow` long-polls from each `next_after` until Ctrl-C.
- Reading changes nothing. A closed parent's mailbox stays readable.

### 3.6 `mailbox/ack`

> **Moved to C1 §3.17 (O2, via-dz3.2);** ancestor handles with O3
> (via-dz3.3).

CLI: `via mailbox ack ID --through N [--handle-file F]`

Params: `parent`, `handle` (the parent's or an ancestor's), `through`
(integer ≥ 0). Effect: `acked_through := max(acked_through, through)`;
`through` above `head` is `invalid_params` (`data.field: "through"`). Result
`{parent, acked_through, head, pending}`. Monotonic, so a lost reply is
retried unchanged; a lower `through` is a no-op returning the cursor.
Allowed on a closing or closed parent. After the Store latch: `store_error`.

### 3.7 Tree-settled `wait`

> **Moved to C1 §3.8 (O4, via-dz3.5).**

CLI: `via wait --tree ID [--timeout-ms N]`

Params: `session` or `root`, `tree: true`, `timeout_ms?` (as `wait`). A
node's subtree is **settled** when no open session in it has a `queued` or
`running` turn (a turn whose cleanup is `pending` is still `running`, C1
P7) and no tree operation covering the node is open.

```json
{"node":"r_9c2kq7m1zt4a","settled":true,"open_sessions":3,
 "latest":{"completed":2,"failed":0,"cancelled":0,"unknown":1},
 "mailbox":{"head":9,"acked_through":6}}
```

`latest` counts the subtree's **open** sessions by the state of their latest
turn; closed sessions are history, read through `list --root` and the
mailbox. Returns as soon as the commit that settles the subtree lands;
otherwise re-reads every 5 s until `timeout_ms`, then `wait_timeout` with
`data: {queued, running}`. Exit 0 when settled, whatever the outcomes.
Settled is a snapshot: a later spawn unsettles it.

A session node's own turns are not in its subtree, so they never block its
settled state. That alone does not make waiting **from inside the parent's
own turn** live: the parent's turn holds a harness-process slot (a private
process holds it for its life), and its children may need that slot. This
release gives no liveness guarantee for such a wait; it ends at its
`timeout_ms` like any wait (§6.1).

### 3.8 Tree operations: common rules

> **Moved to C1 §3.18 (O4, via-dz3.5)**; the submission gate's Store rule
> to runtime §6.3. O4 also refuses a plain `close` of a session that an
> open tree close covers (`tree_operation`), so no early close breaks the
> deepest-first order.

**Coverage and targets.** For an operation on node N:

| | Cancel | Close |
|---|---|---|
| **Coverage** (fenced) | spawning with parent N or any session in N's subtree; `resume` and `steer` of any session in N's subtree | the same, and N itself: a session node's `resume`/`steer`, and spawning under N |
| **Targets** (acted on) | every queued and running turn of the subtree's open sessions at acceptance; N's own turns are not targets | every open session of the subtree, then N itself |

**Acceptance** is one linearization point. Under Core's admission lock (the
one existing receipts and `close` take): authenticate; replay a matching key;
apply the closed-node rule (§3.10); check that no other operation is open on
the tree; commit the intent row, which captures the targets (§7.1), the
absolute operation deadline and, for close, admission `closing` on N (a
root: state `closing`) and on every target session, in one transaction.
Receipts serialize with acceptance through the admission lock, so no spawn
or resume lands between the target capture and the intent.

**Submission gate.** What keeps a queued target from running is a check in
the Store's **submission transaction** (the commit of `submitted_at` and
`turn.submitted` that must precede any vendor I/O, runtime §6 write order
step 2), not the dispatcher's in-memory state. That transaction now refuses,
as known not committed and without a Store failure, a turn whose session
has admission `closing` (a durable plain close or a tree close's bulk
mark) or lies in the subtree of an open tree operation's node (the Store
walks at most three parents to the root). A cancel on session node N
therefore never gates N's own turns. The Store's single writer
serializes it with the intent commit: a submission committed first makes
the turn `running` before acceptance, so it is a running target and gets a
cancel order; one attempted after cannot commit. A refused turn is still
durably `queued`; the dispatcher gives it up to its cancellation owner (C1
§3.5: a queued turn has one), which commits it `cancelled` (`acknowledged`,
`quiescent`, cause `cancel` or `close`) with its notice. This covers a
head the dispatcher had already claimed, and a session whose `closing`
mark exists only in the Store. The gate is the only thing acceptance
relies on to stop new submissions: a tree close publishes **no** in-memory
close order at acceptance, because such an order starts that session's
close pass at once (whatever its depth) and could close a parent before its
children. Each target's close order is published only when the owner task
reaches that session in deepest-first order (§3.10).

**Operation key.** `op_key?` (C1 §3 rule, 1–64 printable ASCII), scoped to
the tree, kept with the operation for the tree's lifetime. Same key,
byte-identical params (handles hashed) → that operation: joined while open,
its stored result once done (also a result written by restart recovery);
same key, other params → `idempotency_conflict`. A request with no key, or
a new key, asks for a **new** operation, subject to the closed-node rule
(§3.10).

**One open operation per tree.** A request while another operation is open
on the same tree:

- same kind on the same node, unkeyed or with that operation's key: joins
  it and returns its result. A joining close may only escalate: `force`
  replaces `graceful`, and an earlier deadline replaces a later one; never
  the reverse. A joining cancel takes the open operation's parameters;
- anything else: `admission_refused`, `data.reason: "tree_operation"`,
  `data.operation: {id, kind, node}`. The caller retries after it ends. No
  request waits while holding the admission lock.

**Operation deadline.** One absolute time, fixed at acceptance and stored:
for cancel, `force_at` = acceptance + `force_after_ms` (default 10,000), the
force deadline of every target's cancel order; for close, acceptance +
`deadline_ms` (C1 close default), the deadline of the whole operation. Each
target gets the remaining time, never a fresh allowance, also after restart.
A target reached after the deadline gets the existing behaviour of an
expired close or cancel deadline.

**Owner and failure.** Each open operation has one supervised Core task
(runtime §2), started at acceptance or at restart replay, independent of the
requesting connection; a disconnect releases only that waiter.

- **Turn writes** made for the operation (queued cancels, terminals,
  session closes) are ordinary turn and session lifecycle writes and keep
  runtime §7's handling unchanged (F12: scoped failure, `failed(store)`,
  latch).
- **Operation metadata writes** (completing the intent: result, `done`, a
  root's `closed` state) known not committed are retried once. If the retry
  also fails, the task stops and the operation is **errored** in memory:
  every current waiter, and every later join of it in this daemon, gets
  `store_error` with `data: {operation, operation_state: "open"}`; root
  `status` shows `operation.error: "store"`. The intent row, its fences and
  its `closing` marks stay, and the next daemon start replays it (§8.2).
  There is no recovery loop in the running daemon.
- An uncertain write latches, as today.
- Shutdown (§8.5): idle exit and `--drain` wait for open operations;
  `--force` ends the task within the final shutdown bound and leaves the row
  for replay.

Both replies include `operation` (its id). **Close blocks**, as C1 `close`
does today: it replies when the operation ends. **Cancel** takes `wait?`
(default false): without it the reply comes once the intent is committed,
queued targets are cancelled and cancel orders are sent (`state:
"running"`, `cleanup: "pending"` while running targets remain); with it,
when the operation ends.

### 3.9 Subtree `cancel`

> **Moved to C1 §3.18 (O4, via-dz3.5).**

CLI: `via cancel ID --tree [--force-after MS] [--wait] [--op-key K]`

Params: `session` or `root`, `handle`, `tree: true`, `force_after_ms?`,
`wait?`, `op_key?`; `turn` with `tree` is `invalid_params`. Sessions stay
open for later rounds. Steps after acceptance: cancel every queued target
through its cancellation owner (`cancelled`, `acknowledged`, `quiescent`),
each with its notice; send each running target the existing cancel order
with the operation's `force_at`; when every target is terminal, commit the
result and `done`, which lifts the coverage.

```json
{"operation":41,"node":"s_b4…","state":"done",
 "targets":{"queued":5,"running":2},
 "outcomes":{"cancelled":6,"completed":1,"failed":0,"unknown":0},
 "turns":[{"turn":"s_c1…/3","state":"cancelled","cancel":{"outcome":"acknowledged","cleanup":"quiescent","…":"…"}}],
 "total":2,"cleanup":"quiescent",
 "prior_uncertain":{"sessions":["s_c9…"],"total":1,"incomplete":false}}
```

- `outcomes` counts the targets by final state; a target that ended on its
  own after acceptance counts under its own state (here one `completed`).
- `turns` lists at most 64 running targets; `total` counts them all.
- `cleanup` covers **this operation's running targets**: `pending` until
  each settled, then `quiescent` only if each settled `quiescent`;
  `quiescent` when there were none, since this operation stopped nothing;
  `uncertain` otherwise.
  A target's settlement is read from its durable evidence: its `cancel`'s
  `cleanup`, and §3.11's predicate for its own turn (an anchor of its work
  whose absence is not proved). A target with no `cancel` (it ended on its
  own, or settled before an order reached it) is never `quiescent` by
  that absence alone.
- `prior_uncertain` reports, separately, the **outstanding cleanup
  evidence** (§3.11) of N's descendants (not N), open and closed sessions
  alike, with `incomplete` and a lower-bound `total` when the read stopped
  early: all of their work not yet proved stopped, this operation's own
  targets included, such as an earlier `unknown` turn with an unproven
  process group, or a closed child that closed `uncertain`.
- `state` is `running` until `done`. Errors as `cancel`, plus
  `root_not_found` and the rules of §3.8.

### 3.10 Subtree `close`

> **Moved to C1 §3.18 (O4, via-dz3.5).**

CLI: `via close ID --tree [--mode graceful|force] [--deadline-ms N] [--op-key K]`;
`via close r_…` (a root close is always a tree close).

Params: `session` or `root`, `handle`, `tree?`, `mode?`, `deadline_ms?`,
`op_key?`. Blocks until the operation ends (§3.8). After acceptance (which
already set the durable `closing` mark on N and every target, and published
no close order): close the target sessions deepest first; for each, the
owner task publishes that session's close order and runs the existing close
path with the operation's mode and remaining deadline, the `closing` mark
being that close's own admission step, not a close in progress to wait for;
a session's close order is published only after every deeper target has
closed. Then close N (a session through its close path, only while it is
still open; a root by setting `closed`, its `close_result` and the
operation's result and `done` in **one transaction**). Deepest first
means an owner closes only after its children did, so its mailbox is final
when it closes.

**Closed-node rule.** A node never goes from `closed` back to `closing`.
After authentication and key lookup:

- a **closed root** returns its stored `close_result`, unchanged; no new
  operation starts;
- a **closed session** node (only possible after a forced daemon stop left
  it closed with open descendants, §8.6) stays `closed`; the operation
  targets its open descendants only and does not close the node again. With
  no open descendants, the reply is the session's stored close result, as a
  repeated C1 `close` returns.

```json
{"operation":42,"node":"r_9c2kq7m1zt4a","state":"closed","closed_sessions":5,
 "cancelled_turns":2,"cleanup":"uncertain","uncertain_sessions":["s_a…"],"uncertain_total":1,
 "uncertain_incomplete":false,"mailbox":{"head":9,"acked_through":6,"pending":3}}
```

`cleanup` is computed once every target and N are closed, from the
outstanding cleanup evidence (§3.11) of **N and its descendants** (for a
root node, its descendants; a root has no process), which includes sessions
closed before this operation: `quiescent` only if the read was complete and
found none; `uncertain` otherwise, including when the read was
`incomplete` and found no matching session. `uncertain_sessions` lists at
most 64 of them; `uncertain_total` counts distinct sessions, exactly when
complete and as a lower bound when `uncertain_incomplete` is true. Each session's own close
result, with its `leftovers`, is returned by a repeated C1 `close` of that
session (its `status` shows only `process.cleanup`). `mailbox` is N's. Errors as `close`, plus `root_not_found` and §3.8.

### 3.11 `status` and `list`

> **Moved to C1 §3.7 and §3.10 (O2, via-dz3.2):** the session ownership
> fields, root `status` and the `list` filters. **Moved to C1 §3.18 (O4,
> via-dz3.5):** outstanding cleanup evidence; root `status`'s `operation`
> to C1 §3.7.

- Session `status` adds `parent` (nullable), `root` (nullable), `depth` (0
  outside a tree), `children: {open, active}` and `mailbox: {head,
  acked_through}`.
- `status` with `root` returns `{root_id, state, label, limits, ceiling,
  deadline_at, created_at, children: {open, active}, tree: {open_sessions,
  queued_turns, running_turns}, operation: null | {id, kind, node, state,
  error}, mailbox: {head, acked_through}}`. Every count reads open sessions
  only (§1).
- **Outstanding cleanup evidence** of a set of sessions (a node's
  descendants for cancel; a session node and its descendants for close):
  those sessions, open or closed, that still have durable evidence of work
  not proved stopped, by the predicate C1 §3.6's close and status cleanup
  already uses (runtime §6 `anchors`, `server_turns`):
  - a turn anchor whose `absence_time IS NULL`; or
  - a turn → server link whose server anchor's `absence_time IS NULL`. A
    link alone is not evidence: links are deleted only by a quiescent
    terminal commit, so a link whose anchor was later proved absent can
    remain and does not count.

  A closed session is not proof of absence, so closed sessions count. The
  read is driven from the unproven anchors (the `anchors_unproven` index)
  and their links, joined to their sessions, never from the tree's session
  history. It examines at most 4,096 evidence rows daemon-wide and returns
  at most 64 session ids, `total` (distinct sessions) and `incomplete`.
  When the scan bound was reached first, `incomplete` is true and `total`
  is a lower bound; unrelated evidence may have used the whole scan, so an
  incomplete read never proves quiescence, even with no matching session
  seen. Evidence shrinks as absence proofs arrive (runtime §5.2), so the
  set is current, not historical. Tree cancel and close report it (§3.9,
  §3.10).
- `list` adds `parent?` (direct children) and `root?` (the whole tree, closed
  sessions included); at most one. Summaries add `parent` and `depth`.
  Paging is unchanged (C1 §3.10: each page examines at most 1000 sessions).

### 3.12 New error kinds

> **Moved to C1 §8.1 (O2, via-dz3.2):** `root_not_found`, `tree_limit`,
> `tree_deadline_passed` (in force since O5) and the reused kinds;
> `bound_exceeds_parent`, `children_open` and `parent_changed` with O3
> (via-dz3.3); `deadline_tree` to C1 §8.2 (O5, via-dz3.4).

| Code | `kind` | When |
|---|---|---|
| -32022 | `root_not_found` | an `r_` id that does not exist |
| -32023 | `bound_exceeds_parent` | §4; `data: {field, dimension, ancestor}`, `dimension` ∈ `mode`, `network`, `write_roots`, `unstated`, `passthrough`; `ancestor` is the session or root that refuses |
| -32024 | `tree_limit` | §6; `data: {limit, max}`, `limit` ∈ `max_children`, `max_depth`, `tree_sessions` |
| -32025 | `tree_deadline_passed` | a receipt in a tree whose `deadline_at` has passed; `data.deadline_at` |
| -32026 | `children_open` | plain `close` of a session with open children; `data.open_children` |

Reused: `invalid_handle` (`data.field: "parent_handle"`), `session_closed`
(`data.field: "parent"`, also for a closing or closed root),
`admission_refused` (`data.reason` `tree_operation`, with `data.operation`
where Core refuses: a tree operation, a `steer`, a plain `close`; a refused
`spawn` or `resume` receipt has no `data.operation`, and root `status` shows
the open operation; or `parent_changed`, §8.1), `wait_timeout` (`data: {queued, running}`). New
failure class `deadline_tree` (§6.3). Enums decode unknown values as today
(C1 §1).

## 4. Bounds: child ≤ every ancestor

> **Moved to C1 §4.3 (O3, via-dz3.3).**

**Governing bounds** of a child: the current bound of every ancestor
session (its latest accepted turn's effective bound, queued turns included:
the turn P5 inheritance uses) and the root's ceiling. The **child's bound**
is the effective bound its spawn or resume receipt freezes (the route plan's
`effective_bound`). Every new receipt (spawn and every resume) checks the
child's bound against **each** governing bound, and refuses (never clamps)
if any one is exceeded. Checking every ancestor, not only the parent, keeps
the rule transitive when a middle ancestor's frozen turns are older than a
narrowing above it.

| Dimension | Order | Child ≤ governing bound when |
|---|---|---|
| absent bound | an absent effective bound (the route states none) is **unrestricted**, the top of the order | an absent child bound passes only if every governing bound is unrestricted; else `unstated` |
| `mode` | `read_only` < `workspace_write` < `full` | child mode ≤ its mode |
| `network` | `false` < `true` | child `network` ≤ its `network` |
| write roots | `read_only`: none; `workspace_write`: the session's `cwd` plus `extra_write_dirs` (a ceiling: its `extra_write_dirs`); `full`: everything | with child mode `workspace_write`, each child write root lies inside one of its write roots (symlinks resolved at check time; equal paths count), unless its mode is `full` |
| passthrough | — | a child with non-empty `vendor_args` (frozen at spawn) needs every governing bound unrestricted: absent, or `full` with `network: true` |

*Unrestricted* means absent, or `full` with `network: true`. An absent
root ceiling is unrestricted.

*Not bound dimensions*: deadlines (`wall_ms`, `idle_ms`): children outliving
their parent's turn is the point of the mailbox, and the tree's limit in
time is the aggregate deadline (§6.3). `max_steps`, `effort`,
`output_schema`, model and harness: they shape the work, are not portable
permission dimensions across harnesses, and stay caller policy.

*Passthrough:* VIA's reserved-flag matching for `vendor_args` is
best-effort, not a security boundary (C1 §4); under any restrictive
governing bound it would be a way to widen the child's bound. Because
`vendor_args` is frozen per session, a child that has them cannot resume at
all once a governing bound becomes restrictive.

*When the check runs, and when not:*

- **Every new receipt**, including a resume whose bound is inherited. The
  caller fixes a refusal with an explicit narrower bound
  (`.repo-context/invariants.md` 10: nothing changes a bound silently).
- **Accepted turns are not re-checked.** A queued or running turn keeps the
  bound frozen at its receipt (C1 §7.3) when an ancestor later narrows. A
  caller who wants it stopped cancels it or the subtree.
- **Cancel is not bound-checked.** It only reduces activity; a narrower
  ancestor must never prevent stopping wider work accepted earlier.
  Authority (§2) is checked when it executes. The approved plan asked for a
  recheck at cancel; this departure is owner decision D2.

*Limitations:* write-root containment is a path check at receipt; the
vendor's sandbox enforces the bound at run time (C1 §4.2), and a directory
replaced by a symlink after the check is not re-examined. On routes that
admit only `full`, a child under a restrictive governing bound cannot run.

## 5. Mailbox semantics

### 5.1 What is delivered

> **Moved to C1 §3.16 (O2, via-dz3.2).**

Each direct child's turn produces exactly one notice when it reaches a
terminal state, whatever the state and whatever ended it (vendor terminal,
cancel, close, deadline, queued drop, restart recovery). A late revision of
an `unknown` turn (C1 §7.6) produces one more notice with the new
`revision`. Grandchildren's notices go to their own parent's mailbox; tree
`wait` covers the whole subtree.

The notice commits **in the same Store transaction** as the turn's terminal
(or revision), with the owner's `head` advanced: a terminal and its notice
exist together or not at all. No outbox, dispatcher or replay pass.

### 5.2 State machine

```text
            child terminal / revision commits (same transaction)
 (none) ───────────────────────────────────────────────────▶ pending   (seq > acked_through)
                                                                 │
                                    mailbox/ack through ≥ seq    ▼
                                                            acknowledged (seq ≤ acked_through)
```

Reading is not a transition. There is no claimed, delivered or disposed
state and no generation:

- **Claims and generations** in T3 fence a *push* into a parent's turn. VIA
  delivers by *pull* (decision record §3), and one monotonic cursor per
  owner says what is handled. A revision is a new notice with its own
  identity (turn address, revision), not a new generation.
- **"Delivered"** would need a write on every read and would mean nothing
  VIA acts on. Reads stay side-effect-free, like every C1 read.
- **Disposal** has nothing to dispose: no notice is ever in flight to a
  parent's turn.
  - *Parent's turn cancelled, interrupted or ended:* nothing happens to the
    mailbox; it belongs to the parent, not to a turn. Notices accumulate
    until the parent or its caller reads them. Nothing is woken (§12).
  - *Parent closed by a tree close:* its children closed first, so its
    mailbox is **final**: readable and acknowledgeable, never appended.
  - *Parent closed by `daemon/stop --force` with open children (§8.6):* its
    mailbox stays readable and acknowledgeable and **keeps receiving** its
    children's notices.

### 5.3 At least once, and why

A notice is returned by every read after `acked_through` until the owner
acknowledges it. Marking it consumed on read would lose a completion on a
lost reply, a crashed coordinator or a compacted context, which is the
failure the mailbox exists to remove. A duplicate costs one idempotent
`result` read. Consumers deduplicate by **(turn address, revision)**: an
address alone would discard the revision that corrects an acknowledged
`unknown`. One logical consumer per mailbox; consumers that split one
mailbox's work are a separate requirement (decision record §6).

### 5.4 `unknown` turns and late revisions

An `unknown` child turn is terminal: it produces a notice, counts as settled
for tree `wait`, and its queued successors are cancelled (C1 P6), each with
its notice. A revision appends a notice with `revision` + 1, pending even if
the `unknown` notice was acknowledged. The `UNIQUE(child, turn, revision)`
row constraint makes a duplicate revision attempt fail with its
transaction. A revision cannot happen after the child is closed (runtime §6
guards revisions on an open session).

## 6. Caps, kept distinct

| Cap | Scope | Default | Hard bound | Counts | Refusal |
|---|---|---|---|---|---|
| Concurrency | daemon | `harness_processes.limit` 8 | as today | running harness processes; queued turns 8/session, 128/daemon | unchanged |
| Fan-out | per parent | root `max_children` 32 | 32 | **open** direct children | `tree_limit` `max_children` |
| Depth | per tree | root `max_depth` 1 | 4 | depth of the new child | `tree_limit` `max_depth` |
| Tree size | per tree | — | 256 open sessions | open sessions in the tree | `tree_limit` `tree_sessions` |
| Aggregate deadline | per tree | none | — | absolute `deadline_at` | §6.3 |

### 6.1 Concurrency and in-turn waiting

Unchanged. Ownership adds no concurrency cap and reserves no capacity:
children compete for harness-process slots like any session, and one tree
can occupy every slot (decision record §6). Consequently a parent session
that waits for its children **inside its own turn** can starve them: at
`harness_processes.limit` 1, a private-process parent holds the only slot
while its child waits for it. This release does not support synchronous
in-turn waiting unless the caller knows spare capacity exists; the wait
simply times out, and the child runs once the parent's turn ends. The MCP
design must settle this before exposing an in-turn wait to agents.

### 6.2 Fan-out, depth and tree size

Fan-out counts open children, so closing a finished child frees its place;
the skill closes finished workers (§10.1). Depth and the 256-open-session
bound keep every live-state query bounded (§1): an authority or bound check
reads at most three ancestor sessions and the root; a tree operation's
targets are at most 256 sessions and 2,304 turns. Limits are set once at
`root/open` and are immutable; per-node limits are deferred to the MCP
design.

### 6.3 Aggregate deadline

> **Moved to C1 §3.15, §7.2, §7.6 and §8.2 and runtime §6, §8 (O5,
> via-dz3.4);** a covering tree cancel or close winning over expiry, live
> and at restart, to C1 §3.15, §3.18 and runtime §6.3 (O4, via-dz3.5). A
> closed root's tree is settled, so its timer disarms as a settled tree's
> does (runtime §8).

`deadline_at` is absolute, stored on the root and immutable, so it survives
retries, resumes, replacement sessions and restarts. It cannot be extended,
and existing children cannot move to a new root: a caller that needs more
time opens a new root and spawns **replacement sessions** there.

- **Receipts** (`spawn` under the tree, `resume` of a tree session) at or
  after `deadline_at`: `tree_deadline_passed`.
- **Queued turns** expire at `deadline_at` independently of dispatch: each
  queued turn of the tree that has no submission ends `failed(deadline_tree)`
  with `cancel: null` and a notice, whether or not it is waiting for a
  harness-process or lane permit. A head already claimed by its dispatcher
  is resolved by its single cancellation owner, as a queued cancel is (C1
  §3.5). The submission transaction also refuses a tree turn at or after
  `deadline_at` (the gate of §3.8). This adds the C1 transition `queued →
  failed (deadline_tree)`, with no vendor I/O.
- **Timers only for unfinished work.** One supervised Core timer per tree
  that has a deadline **and** a queued or running turn: armed by the receipt
  (or, at start, the recovery pass) that gives the tree such a turn,
  disarmed when the tree settles or its root closes. An empty or settled
  tree needs no timer: its next receipt is checked against `deadline_at`
  when it arrives. The number of live timers is therefore bounded by the
  trees with nonterminal turns, which the existing queue and unresolved-turn
  bounds already cap (runtime §8), not by the number of roots.
- **Stop intents win over expiry.** A queued turn that already has a durable
  stop when its deadline comes (a covering open tree cancel or close, or its
  session's admission `closing` from a plain close) is not expired: its
  cancellation owner settles it `cancelled` with that stop's cause. Expiry
  takes only queued turns with no such stop. The Store's single writer
  orders the two: the expiry batch skips turns in sessions that are
  `closing` or in an open operation's subtree, and an operation accepted
  after the expiry commit finds those turns already terminal (not targets).
  At restart, open operations are replayed before expiry (§8.2), so the same
  rule holds.
- **A running turn** runs under `min(its own wall deadline, deadline_at)`.
  When the tree's is the earlier, it ends as a Core deadline does (C1 §7.6
  "Core deadline" row) with class `deadline_tree` instead of
  `deadline_wall`, `cancel` filled; precedence is the existing table's.

`deadline_tree` tells the caller that more time on a resume will not help.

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
  ceiling TEXT,                          -- C1 bound JSON, NULL = none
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
CREATE INDEX turns_live ON turns(session_id, number) WHERE state IN ('queued','running');
CREATE INDEX anchors_unproven_turn ON anchors(owner_session, owner_turn)
  WHERE absence_time IS NULL;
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
  op_key TEXT, identity_len INTEGER, identity_sha256 BLOB,
  mode TEXT CHECK(mode IN ('graceful','force')),  -- close only; may escalate to force
  deadline_ms INTEGER NOT NULL,          -- absolute: cancel force_at, close deadline
  targets TEXT NOT NULL,                 -- captured turn addresses (cancel) or session ids (close)
  created_ms INTEGER NOT NULL, done_ms INTEGER, result TEXT, error TEXT,
  CHECK((op_key IS NULL) = (identity_sha256 IS NULL)));
CREATE UNIQUE INDEX tree_ops_key ON tree_ops(root, op_key) WHERE op_key IS NOT NULL;
CREATE UNIQUE INDEX tree_ops_open ON tree_ops(root) WHERE done_ms IS NULL;
PRAGMA user_version=11;
```

`targets` is at most 2,304 turn addresses or 257 session ids, under 64 KiB,
within one transaction's 1 MiB. `tree_ops_open` makes "one open operation
per tree" a Store constraint.

Reads of the live tree seek an index over live rows only, so closed
history adds no work: fan-out, tree size, subtree targets and the root
closure check name the open states (`state IN ('active','idle')`) in
`sessions_tree` or `sessions_children`; a cancel's target capture reads
`turns_live`; restart recovery pages open operations by root through
`tree_ops_open`; the cleanup evidence read (§3.11) follows
`anchors_unproven` in anchor order, so its 4,096-row limit bounds the rows
examined, inside one server anchor's links too; a cancel target's own
evidence (§3.9) is one seek of `anchors_unproven_turn` by its turn and one
of its `server_turns` link, whatever other evidence exists.

Rules the Store enforces in its batches (cross-row or cross-column, so not
expressible as `ALTER TABLE` column constraints):

- `tree_root` is null exactly when `depth` is 0; `parent_session`, when
  set, names a session of the same tree at `depth − 1`; a child of the root
  has `parent_session` null and depth 1.
- `mail.owner` is the child's `parent_session`, or its `tree_root` when that
  is null. The Store derives it from the child row; Core never supplies it.
- A batch that terminalizes or revises a turn of a tree session must carry
  that turn's notice, and one for a session outside a tree must not; a
  mismatch is a constraint failure, so a missed notice fails tests instead
  of leaving a gap.
- A session's `mail_acked` ≤ its `mail_head`, checked by the ack batch.
- A receipt batch under a tree carries each ancestor session's expected
  latest turn number (§8.1).
- The submission batch (runtime §6 write order step 2), for every session,
  refuses as known not committed a turn whose session has admission
  `closing`; for a tree session, also one in the subtree of an open
  operation's node, or at or after its root's `deadline_at` (§3.8, §6.3).
- The deadline-expiry batch skips turns whose session is `closing` or in the
  subtree of an open operation's node (§6.3).
- A root's `closed` state, its `close_result` and its close operation's
  result and `done` commit in one transaction; `closed` never changes back
  (§3.10).

### 7.2 Migration

Current policy refuses an older Store and asks the user to recreate it
(runtime §6), because no schema has been released. v11 is purely additive
(four tables, five defaulted or nullable columns, five indexes). The
owner accepted decision D1, so v10 → v11 is the first real migration, one
transaction with the `user_version` bump, run only after the read-only
version inspection; existing rows are untouched and every session starts
outside any tree. It is **one-way**: once committed, a v10 binary refuses
the Store (`newer Store schema`), and no downgrade exists. Rollback means
restoring a consistent pre-upgrade copy of the whole state directory taken
with the daemon stopped (the Store with its WAL, and the evidence folders
it names). A crash before the commit leaves v10 intact. Older than v10
keeps today's refusal. If D1 is declined, v11 keeps today's
recreate-the-Store refusal and nothing else in this design changes.

## 8. Recovery

Rule for every new state: commit the fact or intent before acting, and make
restart either replay it or prove it moot.

| State | Commit point | After a crash |
|---|---|---|
| Root | `root/open` transaction (row, hash, key); closure with its result and the operation's `done` in one transaction | exists or not; a keyed retry replays the receipt; a closed root returns its stored result |
| Child edge, caps, bounds | the spawn receipt transaction, checks inside it (§8.1) | exists with its receipt or not at all |
| Notice | the turn's terminal or revision transaction (§5.1) | exists exactly when the terminal does; recovery's own terminals (`unknown`, cancelled successors, expired queued turns) carry notices |
| Ack cursor | one monotonic update | its last committed value; retrying the same `through` is idempotent |
| Tree operation | the intent row with targets, deadline and (close) `closing` marks | replayed before admission (§8.2) |
| Aggregate deadline | absolute `deadline_ms` on the root | the start-time sweep and timers (§6.3) |

### 8.1 Atomic claims at spawn and resume

> **Moved to C1 §3.2 and §4.3 (O3, via-dz3.3)** for the parent, depth,
> fan-out, tree-size and bound checks and the expected-version guard.
> **Moved to C1 §3.2 and §3.3 (O4, via-dz3.5):** the tree-operation check.
> **Moved to C1 §3.2 and §3.3 (O5, via-dz3.4):** the deadline check.

The receipt transaction re-reads, under the single writer, the parent's open
state, the open tree operation of the tree, the parent's open children, the
tree's open sessions and the root's deadline, and commits only if all pass:
two spawns racing for the last fan-out place cannot both commit. Bounds are
computed by Core from each ancestor session's latest accepted turn; the
batch carries those turn numbers as expected versions, and the Store refuses
the commit if any ancestor has since accepted a newer turn. Core then
re-reads and re-checks once; a second conflict is `admission_refused`
(`data.reason: "parent_changed"`), safe to retry.

### 8.2 Restart order

> **Moved to runtime §6.3 (O4, via-dz3.5, with O5, via-dz3.4):** steps
> 1–5, step 3's expiry and step 5's deadline timers included.

1. Existing turn recovery (C1 §7.5): submitted turns become `unknown`,
   queued successors of `unknown` turns are cancelled, each terminal with
   its notice.
2. **Open tree operations, before deadline expiry and before the generic
   completion of `closing` sessions**, so accepted stops win over expiry
   (§6.3) and a tree's sessions are never closed in the wrong order:
   - *cancel:* every captured queued target still queued is cancelled
     (cause `cancel`, with its notice); captured running targets are already
     terminal after step 1; the result is computed from the targets' rows
     and committed with `done` and `recovered: true`;
   - *close:* first, every queued turn still surviving in each captured
     target session **and in the selected session N** is cancelled with
     cause `close` and its notice. This is required:
     `crates/via-core/src/engine/close.rs`'s restart close completion
     (`finish_restart_close`) assumes the queued pass has already
     cancelled the session's queued turns with cause `close`, and fails
     startup on a session that still has unfinished turns. Then the
     targets not yet closed are completed **deepest first**, each through
     that helper with the operation's remaining deadline (bounded by the
     restart allowance). The helper runs for a session node N **only while
     N is still open**: if N is already closed (a forced daemon stop closed
     it, §8.6, or its close committed before the crash and before the
     operation's completion), N keeps its closed state and is not closed
     again, since the Store refuses closing a closed session and the helper
     turns that refusal into a startup failure. Once all target sessions are
     closed and, for a session node, N is closed, the operation is
     finalized; for a root, its `closed` state and `close_result`, the
     result and `done` commit together in one transaction. Otherwise the
     row stays open and its owner task resumes once admission opens, the
     `closing` marks still in place.
3. **Aggregate deadlines:** for every tree whose `deadline_at` has passed,
   queued turns without submission and without a durable stop (§6.3) fail
   `deadline_tree`, with notices. *Moved to runtime §8 (O5, via-dz3.4),
   with step 5's timers; it follows step 2 once O4 lands.*
4. The existing queued pass and completion of sessions left `closing`,
   **excluding** every session that is a target **or the selected node** of
   a tree close (open, or completed in step 2). Queued turns cancelled or
   expired in steps 2–3 are not handed to dispatch.
5. Admission opens; deadline timers are armed for trees that still have
   unfinished work (§6.3).

### 8.3 Interaction with `unknown`

> **Moved to C1 §3.8 and §3.18 (O4, via-dz3.5).**

Recovered `unknown` turns get notices in the recovery transaction. Tree
`wait` treats them as settled; a tree cancel or close treats them as
already terminal (not targets), and their sessions' unproven cleanup is
reported as outstanding cleanup evidence (§3.11), whether those sessions
are open or closed. A late revision appends a notice
(§5.4) and never unsettles a subtree.

### 8.4 Failure during an operation

> **Moved to C1 §3.18 (O4, via-dz3.5).**

As §3.8 "Owner and failure": turn and session lifecycle writes keep runtime
§7's handling. Only the operation's own metadata writes get one retry; a
second known failure errors the operation in this daemon (waiters and later
joins get `store_error`), keeps its intent, fences and `closing` marks, and
leaves it to the next start's replay. An uncertain write latches and the
latch's force stop applies.

### 8.5 Shutdown and idle

> **Moved to runtime §6.2 and §8 (O4, via-dz3.5)** for tree operations.
> Still here: the aggregate-deadline timers (O5).

The idle predicate and `daemon/stop --drain` count an open tree operation as
unfinished work, like a running turn or a session close: idle exit waits for
it, drain runs it to the end. `--force` ends the owner task within the
final 10 s shutdown bound (runtime §6.2) without completing the row; the
next start replays it (§8.2). Aggregate-deadline timers exist only while
their tree has unfinished work, which already keeps the daemon from idling;
a deadline that passes while the daemon is down is applied at the next
start.

### 8.6 Forced daemon stop

> **Moved to C1 §3.14 (O3, via-dz3.3).**

`--force` closes, as today, every session with unfinished work, ignoring
`children_open` so the daemon can stop. A parent closed this way keeps its
open children; their notices still append to its mailbox; they stay
controllable through an ancestor's handle; no new child can be spawned
under it; its close result reports `open_children`. Roots are not touched.
This is the only way an owner can be closed while it has open children.

## 9. Context inheritance: none

A child receives exactly what its spawn passes: prompt, instructions, cwd,
harness, model, effort, bound, deadlines, schema and vendor options. Nothing
comes from the parent: not its transcript, final text, instructions, model,
bound (bounds are only *compared*), cwd, environment, labels or handle.

- **Policy.** What a child knows is the caller's decision (decision record
  §3); the brief is how the caller says it.
- **Privacy and authority.** A parent's transcript can hold secrets and its
  handle is bearer authority.
- **Harness neutrality.** A Codex parent's history is not a Claude prompt;
  packaging context across harnesses is the separate handoff feature (plan
  §3.5, P2).
- **Cost and determinism.** A child's prompt is exactly what the caller
  wrote. T3 also passes no history to a delegated child.

## 10. Consumers

### 10.1 The coordination skill

```bash
via root open --label "$RUN_ID" --deadline-ms 14400000 \
  --handle-file "$RUN/root.handle" --idempotency-key "$RUN_ID-root" --json > "$RUN/root.json"
ROOT=$(jq -r .root_id "$RUN/root.json")
# Per task: create the child's handle file once and keep it until the receipt is
# stored, so a retried spawn sends the same identity.
[ -e "$RUN/$TASK.handle" ] || new_handle > "$RUN/$TASK.handle"
via spawn … --parent "$ROOT" --parent-handle-file "$RUN/root.handle" \
  --handle-file "$RUN/$TASK.handle" --idempotency-key "$RUN_ID-$TASK" --background --json
via mailbox "$ROOT" --wait-ms 30000 --json        # not yet acknowledged
via result s_…/N --json                           # per notice; record (turn, revision)
via mailbox ack "$ROOT" --through N --handle-file "$RUN/root.handle"
via resume s_… --handle-file "$RUN/root.handle" --op-key "round-$ROUND" …
via wait --tree "$ROOT"
via close "$ROOT" --op-key "$RUN_ID-close" --handle-file "$RUN/root.handle"
```

- A child's handle may be discarded once its spawn receipt is stored: the
  root's handle authorizes everything after. Retries of a spawn must reuse
  the same handle file, and retries of a resume the same op key and handle.
- The skill acknowledges a notice only after recording its outcome, keyed by
  (turn address, revision).
- A notice's `auto_declined_requests_total` is only a count; the skill reads
  the envelope's `auto_declined_requests` for the details before resuming a
  child with an answer. Approvals are never relayed.
- After a restart, `via list --root`, the unacknowledged mailbox and the
  root's `status` rebuild what the skill lost; the task table keeps policy
  (task, brief, round, review state).

### 10.2 A future VIA MCP server

Tools map onto C1: `delegate` = `spawn` with `parent` set to the caller's
node; `children` = `list --parent`; `mailbox`, `ack`; `wait_tree`;
`cancel_tree`, `close_tree`; `result`, `status`. VIA keeps only handle
hashes, so an agent session's MCP server needs a VIA-minted credential
covering that session's subtree and spawns under it, nothing above; §2's
rule extends to it. A scoped credential constrains only callers limited to
it: a process that can also reach the C1 socket directly is bounded by C1's
same-user trust model, not by the credential. In-turn waiting (§6.1) must be
settled in that design.

## 11. Question relay (plan §7.3 item 4)

Today L3 declines every vendor request under a deadline and records it
(`auto_declined_requests`, invariant 10). Relaying a child's *question* to
its parent would hold the child's turn open, add a notice kind, an answer
verb and answer deadlines, and change invariant 10's "never ask".

**Not now** (review agreed). Notices carry the declined-request count; the
envelope carries the details; the caller resumes the child with an answer.
Approvals are never relayed. Revisit with the MCP server if declined
questions are observed to block real work.

## 12. Waking a parent: deferred

VIA does not start a turn in a parent session when notices arrive (decision
record §3). Revisit when an agent parent whose turn ends before its
children finish is observed to need it; that needs an owner decision on
whether VIA may write a prompt in a session. No mechanism is designed here.

## 13. Limitations

- Delivery is at least once, for one logical consumer (§5.3).
- Tree cancel and settled wait are snapshots; only tree close keeps a
  subtree shut.
- No liveness guarantee for waiting inside a parent's own turn (§6.1).
- Write-root containment is a receipt-time path check (§4).
- Children compete with everyone for harness-process slots (§6.1).
- An operation whose metadata writes keep failing stays open and fenced
  until the next daemon start; its waiters get `store_error` (§3.8).
- The outstanding-cleanup read examines at most 4,096 evidence rows
  daemon-wide; when it stops early it says `incomplete`, its `total` is a
  lower bound, and a close reports `uncertain` (§3.11).
- No retention: notices, roots and closed sessions stay until the general
  retention work (`via-jm4.18`) covers them; history reads are paged (§1).

## 14. Decisions

Owner decisions, with recommendations, are in the decision record §7:
**D1** the one-way v10 → v11 migration (§7.2), **D2** no bound recheck at
cancel (§4), **D3** the `AGENTS.md` and invariant wording.

Agreed in review and kept: a root entity for callers that are not sessions;
pull-only, at-least-once delivery with an ack cursor and no wake; ancestor
handles authorize descendants; no question relay now; an immutable
aggregate deadline; plain `close` refuses open children, `daemon/stop
--force` excepted; children under a restrictive governing bound refuse
`vendor_args`.
