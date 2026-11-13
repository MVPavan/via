# Ownership layer: implementation roadmap

Bead via-dz3. Design: `docs/specs/ownership.md` (section numbers below refer
to it). Decision: `docs/brainstorms/ownership-decision.md`. Phase 1 (this
design) is reviewed before any slice starts; the owner's answers to §14
may change a slice's scope.

Each slice is one implementer's work on its own branch, reviewed, then
merged. Each slice moves its part of the design into C1
(`docs/specs/via-api-v1.md`) and the runtime contract
(`docs/specs/runtime-contracts.md` §6 schema table, §8 limits) in the same
change, so the contracts never lag the code. Tests use the existing fake
vendor and Store failpoints (`crates/via-store/src/failpoint.rs`); the gate is
`.repo-context/verification.md`.

## Order

```text
O1 Store v11 ──▶ O2 roots, parent, authority, caps, bounds ──┬─▶ O3 mailbox ──▶ O4 tree ops ──▶ O6 skill + live E2E
                                                             └─▶ O5 aggregate deadline ───────────────┘
```

O3 and O5 can run in parallel after O2 (different files: terminal paths
versus dispatch and deadline). O4 needs O3 because tree close's bottom-up
order and tree wait's snapshot read the mailbox.

## O1. Store schema v11 and migration

Scope (§7): the v11 tables, columns and indexes; Store batches and reads for
roots, root keys, child edges, notices (append with the owner derived from
the child, §7.1), the ack cursor and tree operations; the cross-row rules
of §7.1; the v10 → v11 migration if the owner accepts Q4 (else the
schema bump with today's refusal). No C1 surface.

Tests:
- the frozen-schema test moves to v11 (as `s1_store_v10_schema_is_frozen`
  does for v10);
- migration from a populated v10 Store keeps every row and reads them back;
  sessions start outside any tree; a v9 Store is still refused untouched;
- a newer-version Store is refused with its bytes untouched (existing test
  extended to 12);
- constraints: duplicate (child, turn, revision) refused; ack above head
  refused; a terminal batch for a tree session without a notice, or for a
  non-tree session with one, refused as a constraint failure;
- failpoint inside the migration transaction: the Store stays v10 and opens
  again.

## O2. Roots, parent on spawn, authority, caps and bounds

Scope: `root/open` (§3.2); `spawn` with `parent`/`parent_handle` (§3.3);
ancestor authority on `resume`, `steer`, `cancel`, `close` (§2, §3.4);
plain `close` refusing open children; fan-out, depth and tree-size caps
(§6.2); the bound order and every re-check (§4), including the
parent-version check in the receipt batch (§8.1); `status` and `list`
fields (§3.10); new error kinds (§3.11); CLI forms.

Tests:
- one refusal per bound dimension: mode, network, write roots (including a
  symlink that escapes the parent's root), passthrough;
- a resume with an inherited bound after the parent narrowed is refused; the
  same resume with an explicit narrower bound is accepted;
- the root's handle authorizes resume/cancel/close of a depth-2 session; a
  child's handle cannot cancel its parent or a sibling;
- N + 1 concurrent spawns for N free fan-out places: exactly N receipts;
- depth and tree-size refusals at the exact boundary;
- idempotent `root/open` and `spawn` replay with parent; a changed parent or
  parent handle is `idempotency_conflict`;
- spawn under a closed or closing parent refused; plain `close` with open
  children refused, with `children_open`;
- the parent-version conflict path: a parent resume committed between the
  child's check and its receipt makes the child re-check once.

## O3. Mailbox

Scope (§3.5, §3.6, §5): a notice in every batch that terminalizes or revises
a tree session's turn (natural terminal, resolution, Store-failure
resolution, queued cancel, close, restart recovery, revision); `mailbox`
read with long-poll and `--follow`; `mailbox/ack`.

Tests:
- one notice per terminal state, including `submit_failed`, a dropped
  queued turn and a turn cancelled by `close`;
- restart recovery that makes a turn `unknown` and cancels its successors
  writes their notices; a late revision appends `revision: 1`;
- failpoints around the terminal commit: a crash before it leaves neither
  terminal nor notice, a crash after it leaves both; a scoped Store
  failure (terminal not committed) leaves no notice;
- `ack` is monotonic and idempotent, refuses `through` above head, and the
  cursor survives restart;
- a long-poll wakes when a notice commits, and returns the empty page at
  its bound;
- notices of a grandchild go to its parent's mailbox, not the root's.

## O4. Tree wait, subtree cancel and subtree close

Scope (§3.7–§3.9, §8.2–§8.5): settled predicate and tree `wait`; tree
cancel and tree close with `tree_ops` intents, the fence on spawn, resume
and steer, bottom-up close, aggregate results; root close; restart replay of
open operations; `daemon/stop --force` with open children.

Tests:
- tree `wait` returns exactly when the last descendant turn is terminal, and
  ignores a session node's own running turn;
- failpoint after the intent commit and before any cancel, then restart: no
  queued turn in the subtree dispatches, the operation is marked done with
  `recovered: true`;
- failpoint half-way through a tree close, then restart: every subtree
  session ends closed, deepest first, and the root ends `closed`;
- spawn, resume and steer refused while an operation covers them, allowed
  after it ends; overlapping operations on one tree run one after another;
- aggregate cleanup is `quiescent` only when every turn's is; the listed
  turns stop at 64 with an exact `total`;
- `daemon/stop --force` closes a parent with work while its idle children
  stay open and their notices still append.

## O5. Aggregate deadline

Scope (§6.4): `deadline_at` on the root; each turn's effective wall deadline
`min(own, deadline_at)`; receipt refusal after it; the queued → `failed`
transition at dispatch; failure class `deadline_tree`; `effective` field
`tree_deadline_at`.

Tests (fake vendor, short deadlines):
- a running child turn ends `failed(deadline_tree)` with `cancel` filled
  when the tree deadline is the earlier one, and `deadline_wall` when its
  own is;
- a queued turn reaching dispatch after the deadline fails with no
  submission and no vendor I/O;
- spawn and resume after the deadline are refused;
- after a daemon restart past the deadline, a queued turn fails at dispatch
  and nothing is sent.

## O6. Coordinator skill and live end-to-end

Scope (§10.1): rewrite `skills/via-coordinator/SKILL.md` on roots,
mailbox and tree verbs; check C1, runtime and `.repo-context/CONTEXT.md`
for consistency across slices; apply the `AGENTS.md` and invariant wording
if the owner accepts Q9. The coordinator runs the live steps (they need the
owner's vendor logins).

Live checks, on the owner's live-test models: one root with three Codex
read-only workers and one Claude worker; a mailbox loop acknowledges four
completions; one worker is resumed with the root's handle; a tree cancel
stops a long turn; tree `wait` settles; root close reports cleanup.

## Not in this roadmap

Waking parents (§12), question relay (§11), per-node limits (§6.3), the MCP
server and its credentials (§10.2), retention of notices and roots.
