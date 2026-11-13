# Ownership in Core, policy with the caller

Status: proposed 2026-11-13 (bead via-dz3, phase 1); awaiting review and the
owner's acceptance. The owner approved the next-phase plan that asked for
this record (plan §7.2 item 5, §7.3 decision 1). Design:
`docs/specs/ownership.md`; build plan: `docs/workstreams/ownership/roadmap.md`.

## 1. Question

VIA runs one prompt on one harness and returns an envelope. Its one-line
description says roles are caller policy (`AGENTS.md`,
`.repo-context/CONTEXT.md` "Role"). A coordinator that delegates work to
several agents today keeps every fact about its children itself: which
sessions it started, which turns ended since it last looked, whether all of
them have stopped, and how to stop them all. The coordination skill
(`skills/via-coordinator/SKILL.md` §3, §6, §9) writes those facts to a task
table in a private run directory and waits on one turn at a time.

The next-phase comparison of T3 Code, Paradev and Agent Orchestrator found
that this is VIA's central gap: durable parent→child ownership, a completion
mailbox that survives the parent's turn, a tree-settled wait and subtree
cancel. Should VIA own those facts, and if so, where is the line between
them and the caller's policy?

## 2. Requirements

- **Facts survive the caller.** A coordinator loses context (compaction, a
  restart, a crashed shell). Which children it owns and which of their
  completions it has already handled must outlive it, with the same crash
  rules as the rest of the Store: commit before acting, never resend.
- **One answer to "is everything stopped?"** Cancel and close of a whole
  delegation must be one durable operation, not a loop the caller can abandon
  half-way.
- **Bounds cannot widen through delegation.** A child must never run with a
  wider permission bound than its parent (`.repo-context/invariants.md` 10:
  nothing changes a bound silently). With an agent-facing tool surface later
  (plan §7.2 item 7), the parent is an agent, not a trusted human.
- **Caller-chosen limits.** Fan-out, depth and an aggregate deadline that
  survives retries, distinct from the existing concurrency caps.
- **No new policy in VIA.** VIA must not decide who does what: which harness
  or model, which prompt, which role, when to review, what to merge.

## 3. Decision

1. **Ownership facts live in Core.** Core records, enforces and recovers:
   - the owner of each child session: a **root** (a caller-held tree top with
     a handle and no agent) or a session in the same tree; fixed at spawn;
   - each owner's **mailbox**: one completion notice per terminal (or
     revised) turn of each direct child, committed in the same transaction as
     that terminal, and a monotonic acknowledgement cursor;
   - the tree's caller-chosen limits (fan-out, depth, aggregate deadline) and
     the permission ceiling: child ≤ parent, refused by name and never
     clamped;
   - tree operations: settled wait, subtree cancel and subtree close, each
     with a durable intent before it acts.
2. **Policy stays with the caller.** VIA never chooses a harness, model,
   prompt, instruction text, role, effort or deadline for a child; never
   decides to delegate, retry, review or merge; and never writes a prompt of
   its own into any session. Ownership adds facts and refusals, not
   decisions.
3. **Pull delivery only.** VIA delivers notices when the owner reads its
   mailbox, at least once until acknowledged. It does not inject results into
   a parent's turn or start a turn to wake a parent: either would make VIA
   author a prompt (point 2). Waking is an owner decision for later
   (`docs/specs/ownership.md` §12).
4. **No context inheritance.** A child receives only what its caller passes:
   no parent transcript, instructions, model, bound or handle.

### Proposed wording changes (not applied)

`AGENTS.md`, "Repository", replace "(roles are caller policy)" with:

> (roles and delegation policy are the caller's; ownership facts, meaning
> which root or session owns each child, what was delivered to it and the
> tree's limits, are Core's: `docs/brainstorms/ownership-decision.md`)

`.repo-context/invariants.md`, add under "Decided":

> 14. **Ownership in Core, policy with the caller.** Core records and enforces
>     ownership facts: the owner of each child session, fixed at spawn; each
>     owner's mailbox of child completions and its acknowledgement cursor; a
>     tree's limits; and a child bound never wider than its parent's, refused
>     and never clamped. Who does what (harness, model, prompt, role, review,
>     merge, when to delegate) stays caller policy. VIA never authors a prompt
>     in a session or chooses parameters for a caller. Source:
>     `docs/brainstorms/ownership-decision.md`.

`.repo-context/CONTEXT.md` gains the ownership terms (applied with this
record, since the glossary has to name the design under review).

## 4. Alternatives considered

**A. Status quo plus the coordination skill.** Keep VIA turn-level; the skill
tracks children in a task table and uses `wait` per turn. Costs nothing in
Core and keeps the product smallest. Rejected as the end state because:
- every fact the coordinator needs lives in its own context and files, and
  is lost or stale after compaction or a crash; a completion that arrives
  while the coordinator is not waiting on that exact turn has no durable
  "not yet handled" mark;
- no bound ceiling exists between parent and child, so an agent-facing
  delegation surface would let an agent widen its own bound by delegating;
- subtree cancel is a caller loop with no durable intent: a crash half-way
  leaves queued turns that dispatch after restart;
- concurrent spawns cannot be capped atomically outside the Store.

The skill remains the right tool for everything that is policy, and it stays
in use (`docs/workstreams/ownership/roadmap.md` slice O6 rewrites it on the
new verbs).

**B. Full T3-style delegation.** T3 Code's delegation creates the child
thread from a target spec, batches sibling completions into cohorts with
generations and claimed → delivered → acknowledged states, injects them into
the parent's turn, wakes a parent whose turn has ended, and re-offers
deliveries after restart. Rejected for now because:
- its claims, generations and disposal exist to fence push delivery into a
  parent's turn; with pull delivery a monotonic cursor gives the same
  at-least-once guarantee with one integer per owner;
- injection and waking make the orchestrator author prompts, which crosses
  the policy line (§3 point 2) and adds a resend risk VIA otherwise never
  takes (`.repo-context/invariants.md`; C1 §7.5: never resend);
- a target spec (`instance/driver/model/options`) is a role mechanism; in
  VIA the caller passes explicit parameters.

The design keeps room for it: `docs/specs/ownership.md` §12 shows how an
opt-in wake would add a claim record without changing the mailbox.

**C. Session-only parents.** Allow only a VIA session to own children. This
needs no new entity, but today's coordinators are not VIA sessions (they are
interactive agents that call the CLI), so they would gain nothing until the
MCP server exists. Rejected in favour of the root.

## 5. Consequences

- C1 grows by three methods (`root/open`, `mailbox`, `mailbox/ack`) and
  optional members on `spawn`, `cancel`, `close`, `wait`, `status` and `list`.
  Existing callers that pass none of them see no change.
- A root's handle authorizes every mutation in its tree, and a session's
  handle every mutation of its descendants. That widens what one handle can
  do; it narrows nothing.
- The Store gains a root table, ownership columns on `sessions`, a mailbox
  table and a tree-operation intent table (schema v11).
- A plain `close` of a session that still owns open children is refused;
  callers close trees explicitly.
- A child of a bounded parent cannot pass vendor arguments, because VIA's
  matching of reserved flags is best-effort (C1 §4 `vendor_args`) and would
  otherwise be a way around the ceiling.
- Delivery is at least once. A caller that acknowledges late sees a notice
  again; it must treat the notice's turn address as its identity.

## 6. Revisit when

- **An agent parent needs to be woken.** Once the MCP server lets VIA-spawned
  agents delegate and their turns observably end before their children do,
  decide on opt-in waking and whether VIA may write that wake prompt.
- **Questions from children matter.** If auto-declined child questions
  (`auto_declined_requests`) block real work, decide on question relay
  (`docs/specs/ownership.md` §11).
- **Multiple consumers per mailbox appear.** If two readers must split one
  owner's notices, add claims; a cursor serves one consumer.
- **Limits are too coarse.** If one tree starves others of harness-process
  slots, or per-node depth/fan-out (narrower than the root's) is needed for
  nested delegation, add per-tree concurrency or per-node limits.
- **Trees grow past the fixed bound** of 256 open sessions per tree.
