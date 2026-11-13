# Ownership layer: implementation roadmap

Bead via-dz3. Design: `docs/specs/ownership.md` (section numbers below refer
to it). Decision and owner decisions D1–D3:
`docs/brainstorms/ownership-decision.md`. No slice starts before the owner
has answered D1–D3; D1 changes O1's scope.

Each slice is one implementer's work on its own branch, reviewed, then
merged. Each merged slice is complete on its own: everything it exposes in
C1 works end to end, including a child's whole lifecycle (spawn, terminal,
notice, acknowledgement, close) once children exist. A parameter whose
enforcement lands in a later slice is refused as `invalid_params` until
then. Each slice moves its part of the design into C1
(`docs/specs/via-api-v1.md`) and the runtime contract
(`docs/specs/runtime-contracts.md` §6 schema table, §8 limits) in the same
change. Tests use the fake vendor and Store failpoints
(`crates/via-store/src/failpoint.rs`); the gate is
`.repo-context/verification.md`.

## Order

```text
O1 Store v11 ──▶ O2 roots, children, notices, mailbox ──┬─▶ O3 session parents and bounds ──▶ O4 tree operations ──┐
                                                        └─▶ O5 aggregate deadline ────────────────────────────────┴─▶ O6 skill + live E2E
```

- O2 lands notice production together with parented spawn, so no tree
  session can reach a terminal without its notice (the Store refuses that,
  §7.1).
- O3 and O5 can run in parallel after O2, but both change Store terminal or
  receipt batches; the second to merge rebases on the first.
- O4 needs O3, since operations on session nodes need session parents.

## O1. Store schema v11

Scope (§7): the v11 tables, columns and indexes; Store batches and reads for
roots, root keys, child edges, notices (owner derived from the child),
the ack cursor and tree operations; the cross-row rules of §7.1. With D1
accepted, the v10 → v11 migration (§7.2); declined, the version bump with
today's refusal. No C1 surface.

Tests:
- frozen-schema test at v11; a migrated Store's schema equals a fresh v11
  Store's (D1);
- migration of a populated v10 Store with a live WAL keeps every row;
  sessions start outside any tree; an abrupt crash (failpoint) inside the
  migration leaves a v10 Store that opens again; a v9 Store is refused
  untouched (D1);
- a newer-version Store is refused with its bytes untouched;
- constraints: duplicate (child, turn, revision) refused; ack above head
  refused; a terminal batch for a tree session without a notice, or for a
  non-tree session with one, refused; a second open operation on one tree
  refused (`tree_ops_open`).

## O2. Roots, children, notices and mailbox

The smallest complete feature: a root with direct children, which serves
today's CLI coordinator.

Scope: `root/open` (§3.2) with `limits.max_children`; `deadline_ms`,
`ceiling` and `max_depth` above 1 refused until O5 and O3; `spawn` with a
root `parent` (a session `parent` refused until O3); root-handle authority
over its children (§2); fan-out and tree-size caps (§6.2) in the receipt
transaction (§8.1); key replay before current-state checks (§2); notice
production in every batch that terminalizes or revises a tree session's turn
(natural terminal, resolution, Store-failure resolution, queued cancel,
close, restart recovery, revision); `mailbox` and `mailbox/ack` (§3.5–§3.6);
`status` and `list` fields (§3.11); error kinds used here (§3.12); CLI forms.

Tests:
- full child lifecycle through C1: open, spawn, completion, notice, ack,
  resume with the root's handle, second notice, close;
- one notice per terminal state, including `submit_failed`, a dropped
  queued turn and a turn cancelled by `close`; recovery's `unknown` and
  cancelled successors carry notices; a late revision appends `revision: 1`
  even after the `unknown` notice was acknowledged;
- failpoints around the terminal commit: neither terminal nor notice, or
  both; a scoped Store failure leaves no notice;
- mailbox: a crash after a read and before its ack returns the notices
  again; a duplicate revision attempt fails with its transaction; an ack
  racing a revision never skips the revision's notice; ack is monotonic,
  refuses `through` above head, survives restart, works on a closed parent;
  long-poll wakes on commit and returns the empty page at its bound;
- N + 1 concurrent spawns for N free fan-out places: exactly N receipts;
  tree-size refusal at the boundary;
- replay precedence: a keyed `spawn` replays its original receipt after the
  fan-out filled; `root/open` replays its
  original `deadline_at`; a retry presenting another valid handle (the
  child's handle where the root's was sent) is `idempotency_conflict`;
- authority: the root's handle resumes, steers, cancels and closes a child;
  a child's handle cannot ack the root's mailbox or touch a sibling;
- closed-session churn: 1,000 children spawned and closed one after another
  under one root; `list --root` pages them; `status` counts stay bounded.

## O3. Session parents and bounds

Scope: session parents and `max_depth` up to 4; ancestor authority across
levels; `ceiling` on `root/open`; the bound rules of §4 at every spawn and
resume, against every ancestor and the ceiling, with expected-version guards
(§8.1), including the absent-bound rule and passthrough; plain `close`
refusing open children (§3.4); close results with `mailbox` and
`open_children`.

Tests:
- one refusal per dimension (mode, network, write roots including a symlink
  escape, unstated, passthrough), naming the refusing `ancestor`;
- transitivity: P and C accept `full`; P narrows to `read_only`; C's new
  spawn of G with `full` is refused, and so is C's own inherited resume;
  C's turns accepted before the narrowing keep running;
- an omitted bound on each route (`codex-app-server`, `claude-cli`,
  `opencode-serve`, `pi-rpc`, `fake`) under a restrictive and under an
  unrestricted ancestor;
- a frozen-`vendor_args` child refuses every resume once an ancestor
  narrows;
- the version guard: an ancestor resume committed between a child's check
  and its receipt makes the child re-check once; a second conflict is
  `parent_changed`;
- authority: own, ancestor, sibling, stolen-descendant (covers only its own
  subtree) and closed-ancestor handles, for `resume`, `steer`, `cancel`,
  `close` and `mailbox/ack`;
- replay precedence: a keyed spawn or resume replays after an ancestor
  narrowed;
- plain `close` racing a concurrent spawn under the same parent: either the
  spawn commits first and the close is `children_open`, or the close wins
  and the spawn is `session_closed`;
- one harness-process slot: a parent turn on a private process with a
  queued child; tree `wait` from the parent times out, and the child runs
  after the parent's turn ends (§6.1).

## O4. Tree operations

Scope (§3.7–§3.10, §8.2–§8.6): settled predicate and tree `wait`; tree
cancel and tree close with coverage, targets, acceptance under the admission
lock, the dispatch fence, operation keys and replay, one open operation per
tree with join and monotonic escalation, the absolute operation deadline,
the supervised owner task, results and `prior_uncertain`; root close;
restart replay before generic `closing` completion; idle, drain and force
integration.

Tests:
- tree `wait` returns exactly when the last descendant turn is terminal and
  ignores a session node's own running turn;
- fences: a spawn directly under the selected node and one two levels down
  both refused while a cancel or close is open; resume and steer of a
  target refused; spawn under a node closed by a tree close refused from
  acceptance on;
- dispatch race: a dispatcher paused just before submission (the existing
  pre-grant seam) when a tree cancel is accepted never submits that turn;
- snapshot: a target completing naturally after acceptance counts under
  `completed`; restart after partial cancellation rebuilds the same result
  from the captured targets, `recovered: true`;
- replay precedence: a keyed spawn replays its original receipt after its
  root closed and while a tree operation covers its parent;
- keys: a lost reply retried with the same key returns the same operation,
  also after restart; the same key with other params is
  `idempotency_conflict`; an unkeyed request after the end starts a new
  operation;
- overlap: cancel then close on one tree refused `tree_operation`; a joining
  `force` close escalates a `graceful` one; a joining earlier deadline
  shortens it, a later one does not extend it;
- deadline: slow siblings share one budget; an expired budget gives the
  expired-close behaviour; a restart keeps the stored absolute deadline;
- restart: a failpoint half-way through a tree close leaves, after restart,
  every target closed deepest first before the generic `closing` pass, and
  the root `closed`; queued turns dropped there are not dispatched;
- failure and shutdown: requester disconnect, the operation still
  completes; a write known not committed twice leaves the operation open
  with `error: "store"`; `--drain` waits for it; `--force` leaves it for
  replay; idle exit waits for it;
- cleanup: a tree cancel over an `unknown` descendant with an unproven
  process group reports `cleanup: quiescent` (nothing it stopped) and that
  session under `prior_uncertain`;
- `daemon/stop --force` closes a parent with work while its idle children
  stay open, their notices still append to its mailbox, and its close
  result reports `open_children`.

## O5. Aggregate deadline

Scope (§6.3, §8.2 step 2): `deadline_ms` accepted on `root/open`;
`effective.tree_deadline_at`; receipt refusal; the per-tree timer that
expires queued turns independently of permits; the grant-time check; the
Store's terminal path for the new `queued → failed(deadline_tree)`
transition (today only `queued → cancelled` is allowed), with its notice;
the running-turn clamp and failure class; the start-time sweep.

Tests (fake vendor, short deadlines):
- a running child ends `failed(deadline_tree)` with `cancel` filled when the
  tree deadline is earlier, `deadline_wall` when its own is;
- with `harness_processes.limit` 1 held by unrelated work, a queued tree
  turn waiting for the permit fails at `deadline_at`, with no submission
  and with a notice in its parent's mailbox;
- a head claimed by its dispatcher at the deadline is resolved once, never
  submitted;
- spawn and resume after the deadline are refused; a keyed retry of an
  earlier spawn still replays its receipt;
- a restart after the deadline fails queued turns before admission.

## O6. Coordinator skill and live end-to-end

Scope (§10.1): rewrite `skills/via-coordinator/SKILL.md` on roots, mailbox
and tree verbs (child handle kept until the receipt is stored; dedupe by
(turn address, revision); declined-request details read from the
envelope); check C1, runtime and `.repo-context/CONTEXT.md` for consistency;
apply the D3 wording if accepted. The coordinator runs the live steps
(they need the owner's vendor logins).

Live checks, on the owner's live-test models: one root with three Codex
read-only workers and one Claude worker; a mailbox loop acknowledges four
completions; one worker is resumed with the root's handle; a tree cancel
stops a long turn; tree `wait` settles; root close reports cleanup.

## Not in this roadmap

Waking parents (§12), question relay (§11), per-node limits (§6.2), in-turn
waiting guarantees and the MCP server with its credentials (§6.1, §10.2),
retention of notices, roots and closed sessions.
