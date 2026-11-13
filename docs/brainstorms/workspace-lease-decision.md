# Worktrees stay with the caller: VIA-owned worktrees deferred

Status: proposed 2026-11-13 (bead via-4yf, design pass). Recommends
deferring plan §7.2 item 8 (the "workspace lease"), which departs from the
approved next-phase plan, so it needs the owner (§8 Q1). No spec or roadmap
is written, because nothing is recommended for building. §9 sketches the
smallest buildable shape, so that a revisit, or an owner who chooses to
build anyway, starts from the evidence collected here.

## 1. Question

Plan item 8 proposes `--worktree base=<ref> branch=<name>` on spawn. VIA
would create a git worktree, bind it as the session's `cwd` before launch
and record that it owns the worktree, with provisioning failure, cancel
before launch, cancel while running and retention each defined. The model is
T3 Code's launch-time workspace strategy (`root` / `existing_worktree` / new
`worktree{baseRef, branch}`). In T3 a worktree is bound behind an admission
barrier and cleaned up only when provisioning is abandoned.

Today a coordinator creates each writer's worktree itself and passes it as
`--cwd` (`skills/via-coordinator/SKILL.md` §1, §5). The question is what a
caller gains when VIA owns the worktree instead, and what that costs.

## 2. Requirements

- **Never destroy work without confirmation** (`AGENTS.md`, Safety).
  Unmerged commits, uncommitted edits and untracked or ignored files the
  caller still wants (reports, evidence) must survive every VIA path. VIA has
  no channel through which to ask anyone for that confirmation.
- **No new policy in VIA** (invariant 14). VIA does not choose a
  worktree's path, branch name, base, merge target, or when work counts as
  merged.
- **Bounds unchanged and never widened silently** (invariant 10, C1 §4.3).
  A worktree places work but does not contain it. Containment stays with
  each route's bound.
- **Simple first, measure later.** Add a mechanism only for a problem that
  has been observed. Otherwise use the simplest behaviour and add an
  end-to-end check.

## 3. What VIA owning the worktree buys

Each candidate gain, checked against the code, the skill and this
repository's own use. The repository is the evidence base: its coordinator
has created 22 linked worktrees for VIA work, by hand.

| Candidate | Today, with the caller | What VIA ownership adds | Verdict |
|---|---|---|---|
| Atomic create-and-bind | `git worktree add -b B P BASE`, then `via spawn --cwd P`. `cwd` is already bound for the session's life: it is session-scope, checked to exist at receipt (`crates/via-core/src/engine/receipt.rs`, `session_cwd`) and refused on `resume` (C1 §4). A crash between the two steps leaves a worktree with no session. Rerunning the guarded recipe (§6) converges, and the spawn key makes the spawn safe to retry. | Nothing atomic. `git worktree add` changes the filesystem and the repository's `.git` outside any Store transaction, so VIA would still have two steps and a gap between them, now inside the daemon. Closing that gap needs a durable intent written before git runs, plus restart recovery: the full lease machinery. | No gain |
| Cleanup when a session or root closes | In the skill, merge (§8) and close (§9) are separate steps, and merging into a shared branch or deleting work waits for the user. At close time the work may or may not be merged. | Removing a worktree keeps its branch, so committed work survives. What is at risk is the working directory. `git worktree remove` without `--force` refuses modified and untracked files. It **silently deletes ignored files**: verified with git 2.43, where an ignored `scratch/report.md` was removed with exit 0. The skill tells writers to save their report inside their worktree, and this repository ignores `scratchpad/`, so their reports would be lost. Build output (`target/`) is also ignored, and removing it is the one part worth doing (`.repo-context/learnings.md`: 45–75 GB per worktree). VIA cannot tell those two apart. A close whose `cleanup` is `uncertain` may also leave processes running in the directory. | Harmful as a default; no safe default exists |
| Tree close removing children's worktrees | The same caller step, once per worktree. | The same hazards as above, multiplied across the tree. | Harmful |
| Crash recovery of half-made worktrees | Git rolls back a failed `worktree add` itself. A killed one leaves an entry that `git worktree prune` removes and a directory the caller can see. None of this repository's 22 worktrees is locked or prunable. | Recovery only for crashes in a git child that VIA would itself be running. | Solves no observed problem |
| Fewer coordinator steps | One guarded `git worktree add` per writer, plus cleanup after merge. | It saves one shell line per writer. Cleanup stays with the caller, because it depends on the merge. | Marginal |
| Bound alignment (`--allow-dir`, ceiling) | The caller places worktrees under the ceiling's directory. VIA checks every write root with symlinks resolved and refuses, never clamps (C1 §4.3). | VIA would still need the caller to choose the ceiling directory. The real alignment gap is that a linked worktree's git metadata lives outside it: its `.git` is a file pointing to `<repo>/.git/worktrees/<name>`, and objects go in `<repo>/.git` (verified). A `workspace_write` writer whose only write root is the worktree therefore probably cannot commit. Closing that gap means adding the common git directory to the bound, which only the caller may do (invariant 10). Whether Codex's sandbox allows writes under `.git` even then is **unverified**. | No gain; a documentation and live-check item (§8 Q4) |

**The problems actually observed** are all on the caller's side, and none
of them goes away if VIA creates the worktree:

- Claude Code's `isolation: worktree` started a worktree from the wrong base
  (`.repo-context/learnings.md`). The fix was an explicit
  `git worktree add … <commit>` run by the caller.
- Merged worktrees pile up with large build output. 19 of this repository's
  22 linked worktrees are on branches already merged into the integration
  branch, and none has been removed. Removing them requires knowing what
  was merged, and that is caller policy.
- A writer's turn ended while its work was still uncommitted in its
  worktree (a Pi steer fix round, November 2026). This shows that VIA must never
  remove a worktree on a turn or session event.

**The one future gain** is an *agent* parent, delegating through the VIA
MCP server (plan item 7, not built), whose own bound may not let it create
a worktree, because that writes to `<repo>/.git` outside its write roots.
Then someone with more authority than the agent has to provision the
worktree. That case does not exist yet, so it is the revisit condition
(§7).

**Costs of VIA ownership**, beyond the destruction hazard above:

- **The daemon would run git.** VIA runs no git today. Host supervises
  only vendor processes, through anchors and absence proofs (runtime §5).
  A git child is a new process class: either it is unsupervised, which
  breaks "VIA proves cleanup", or it needs Host work.
- **Repository code would run in the daemon, outside any bound.**
  `git worktree add` runs the repository's `post-checkout` hook (verified),
  and checkout runs smudge filters such as LFS, which may use the network.
  Disabling them breaks repositories that depend on them.
- **The daemon's environment is not the caller's.** The daemon has only
  `BOOTSTRAP_ENV` (`crates/via-adapters/src/config.rs`). The caller's
  `GIT_*` overrides and any per-shell git setup would not apply.
- **The domain grows.** VIA wraps the agent. Repositories, branches and
  merge state are a new domain of errors, Store facts and failpoints, and
  they protect no agent behaviour.
- **Ownership invites deletion.** A recorded "VIA owns this worktree" fact
  only pays off through cleanup, and cleanup is the part that cannot be
  made safe.

## 4. Decision (proposed)

1. **VIA does not create, own or delete worktrees for now.** C1, the Store
   and the daemon do not change. `cwd` stays a caller-supplied, existing,
   session-scope directory.
2. **The coordinator skill gets the worktree recipe** (§6). The recipe
   creates the worktree idempotently from a pinned base commit. It cleans up
   only after merge, after the session's close shows `cleanup: quiescent`,
   and after the user confirms, as the skill already requires. It removes
   with `git worktree remove` and never `--force`, after copying any
   evidence kept in ignored paths, and deletes branches with `git branch -d`
   and never `-D`.
3. **A live check, when the first Codex `workspace_write` writer runs:**
   can it commit from a linked worktree, with and without the common git
   directory in `--allow-dir`? Until it has been checked, the skill tells
   such writers to leave committing to the coordinator.

## 5. Alternatives considered

**A. The full lease (plan item 8 as written).** VIA creates the worktree,
records ownership, and removes it on provisioning failure and possibly on
close. Rejected: §3 finds no observed problem it solves. Its distinctive
part, removal, cannot be made safe without confirmation. It also needs a
Store table, intent rows, restart recovery and supervision of git children.
Rough size: five or six slices, each with failpoint tests.

**B. A thin helper: VIA creates the worktree and never deletes it.** It
saves one shell line per writer and records the resolved base commit in the
receipt. Rejected for now. The receipt can still be refused after git has
created the worktree (a bound race, the deadline, admission), which leaves a
worktree that VIA made and the caller has to clean up anyway. It keeps every
cost of running git in the daemon (hooks, filters, environment,
supervision). §9 sketches it, in case the owner prefers it.

**C. The caller recipe (chosen).** The coordinator keeps a guarded
`git worktree add` and a cleanup checklist that cannot destroy work. This
costs nothing in Core and addresses all three observed problems.

## 6. The recipe for the skill (text to apply on acceptance)

Applied to `skills/via-coordinator/SKILL.md` §1 or §5 when the owner
accepts Q2. `$REPO`, `$WORKTREES` and `$TARGET` (the branch the work merges
into) are the coordinator's.

```bash
# Pin the base once per run and record it in the task table.
BASE_SHA=$(git -C "$REPO" rev-parse --verify "$BASE^{commit}")
WORKTREE="$WORKTREES/$TASK"; BRANCH="wt/$RUN_ID-$TASK"
# Idempotent: create once; on a rerun, check the existing one is this task's.
if [ ! -e "$WORKTREE" ]; then
  git -C "$REPO" worktree add -b "$BRANCH" "$WORKTREE" "$BASE_SHA"
fi
[ "$(git -C "$WORKTREE" symbolic-ref --short HEAD)" = "$BRANCH" ] || echo "STOP: $WORKTREE is not $BRANCH"
```

- The worktree starts at a commit, so the child does not see uncommitted
  edits in `$REPO`. Commit what the child needs first.
- With a `workspace_write` ceiling, `$WORKTREES` must lie inside a
  `--ceiling-allow-dir` directory (C1 §4.3).
- Cleanup, only after asking the user. First check that the work is merged
  (`git -C "$REPO" merge-base --is-ancestor "$BRANCH" "$TARGET"`) and that
  the session's close shows `cleanup: quiescent` with no `leftovers`. Then
  copy out any report or evidence kept in an ignored path, because
  `git worktree remove` deletes ignored files without asking. Run
  `git -C "$REPO" worktree remove "$WORKTREE"` (never `--force`; a refusal
  means unsaved changes) and `git -C "$REPO" branch -d "$BRANCH"` (never
  `-D`; a refusal means unmerged commits).

## 7. Revisit when

- **An agent parent must provision a writer's workspace.** The MCP server
  (plan item 7) lets VIA-spawned agents delegate, and their bound stops them
  creating a worktree themselves. Then design creation (§9) as a checked
  operation within the parent's bound, never one that widens it.
- **The caller recipe fails in practice.** Examples: orphaned or
  half-created worktrees after crashes, or a wrong base despite the pinned
  commit, seen in dogfooding more than once.
- **A caller without git or a shell** (a hosted façade, not a thin SDK,
  which spawns the binary and can run git) needs isolated writers.
- **Removal is ever proposed.** It needs a confirmation channel or an
  explicit caller verb (`via worktree remove`, refusing dirty or unmerged
  work and naming ignored paths it would delete). Never an automatic side
  effect of a turn, session or tree event.

## 8. Open questions for the owner

**Q1. Defer plan item 8?** This departs from the approved plan.
**Recommendation: defer.** §3 finds no observed problem that VIA ownership
solves, and the costs are real: git and repository hooks running in the
daemon, and removal that cannot be made safe.

**Q2. Apply the §6 recipe to the coordinator skill?** It is a small
documentation slice that addresses the three observed problems.
**Recommendation: yes,** as its own bead, reviewed like the other skill
changes.

**Q3. If you want something built anyway: the thin helper (§9), not the
lease.** **Recommendation: the thin helper,** create-only, with no
ownership row and no deletion path.

**Q4. Live check: committing from a linked worktree under Codex
`workspace_write`.** **Recommendation:** run it, using the live-check model,
when the first Codex `workspace_write` writer is used, not before (simple
first). Meanwhile the skill says the coordinator commits for such writers.

**Q5. Naming.** "Lease" implies that VIA reclaims the worktree when the
lease expires, and every option here rules that out. **Recommendation:**
if anything is built, call it a **provisioned worktree**. Add it to
`.repo-context/CONTEXT.md` then, with _Avoid_: lease, workspace (which
collides with the `workspace_write` bound mode).

## 9. Sketch: the thin helper, if revisited

This is not a spec. It records the decisions a spec would need, from the
evidence above.

**C1 surface.**

| Item | Form |
|---|---|
| `spawn` param | `worktree?: {base, branch, path}`. With it, `cwd` names any directory in the repository (required). `path` is absolute, must not exist, and its parent must exist. VIA chooses no default for any of these. |
| CLI | `via spawn --cwd REPO --worktree base=REF,branch=NAME,path=P …` |
| Receipt | `worktree: {path, branch, base_commit, created}`, where `created: false` is a keyed replay that adopted the worktree. The effective `cwd` is `path`. |
| Errors | `worktree_refused`, with `data.reason` ∈ `not_a_repository`, `base_not_found`, `branch_exists`, `branch_in_use`, `path_exists`, `git_unavailable`, `git_failed` (bounded stderr excerpt). Any refusal after creation adds `data.worktree_left: path`. |
| `root/open`, `resume`, `close`, tree verbs | unchanged |

**Git operations.** `rev-parse --verify BASE^{commit}`, then
`worktree add -b BRANCH PATH BASE_COMMIT`, run with hooks disabled
(`-c core.hooksPath=/dev/null`), a timeout and a process-group kill.
Repositories that need hooks or LFS filters use the caller recipe.

**Failure modes:**
- A dirty base is not an error: the base is a commit, and edits not yet
  committed are not carried over.
- An existing branch, a branch in use by another worktree, an existing
  path, a missing ref and a cwd outside git are each refused by name, with
  nothing created (git's own messages, verified).
- A locked worktree affects only removal, which this helper never does.

**Store.** No DDL: the worktree facts are session-scope and travel in the
receipt and the frozen session parameters, as `cwd` does. If a table were
ever needed, it would be v12, not v11. That v11 is unshipped is an
inference; the owner's daily Store has probably already migrated to v11 on
the merged build.

**Bounds.** The new path does not exist yet, and C1 §4.3 treats a path
that does not resolve as outside. So before git runs, VIA resolves `path`'s
parent with symlinks and checks it against every governing write root. The
normal check runs again in the receipt transaction. If that check refuses
(a race), the worktree is left and named in the error.

**Lifecycle:**
- A provisioning failure leaves git's own rollback.
- A receipt refused after creation leaves the worktree and names it.
- Cancel before launch, cancel while running, session close, tree close
  and daemon stop do nothing to the worktree.
- Retention is forever: it is the caller's worktree.
- VIA deletes nothing.

**Crash recovery.** If the daemon crashes after git creates the worktree
and before the receipt commits, a keyed retry adopts the worktree. It
checks three things: the worktree is registered at `path`, its HEAD is on
`branch`, and the branch tip equals `base_commit`. Nothing can have run in
it without a receipt. An unkeyed retry gets `path_exists`, and the caller
owns the orphan, a recorded limitation.

**Phases.** All four slices use the fake harness and temporary repositories:
- **W1:** the create path and named refusals.
- **W2:** the bound pre-check and tree tests.
- **W3:** failpoints after git creation and before the receipt, a restart,
  and keyed adoption.
- **W4:** the CLI, the skill text and one live check.
