# Worktrees: caller recipe now, VIA provisioning decided at MCP B-AUTH

Status: **accepted 2026-11-14** (bead via-4yf, design pass; revisions r1
and r2 after critical reviews; owner decisions in §8). Plan §7.2 item 8
(the "workspace lease") is deferred to the MCP checkpoint: B-AUTH
(via-o7k.4, `docs/workstreams/mcp/roadmap.md`), with the Q4 live check run
first (§7). No spec or
roadmap is written, because nothing is being built. §9 scopes the smaller
build that the checkpoint would decide on.

## 1. Question

Plan item 8 proposes `--worktree base=<ref> branch=<name>` on spawn. VIA
would create a git worktree, bind it as the session's `cwd` before launch
and record that it owns the worktree. Provisioning failure, cancel before
launch, cancel while running and retention would each be defined. The plan
does **not** require automatic deletion.

Today a coordinator creates each writer's worktree itself and passes it as
`--cwd` (`skills/via-coordinator/SKILL.md` §1, §5). The question is what a
caller gains when VIA provisions the worktree, and what that costs.

## 2. Requirements

- **Never destroy work without confirmation** (`AGENTS.md`, Safety). Unmerged
  commits, uncommitted edits, and untracked or ignored files the caller
  still wants (reports, evidence) survive every VIA path. VIA has no channel
  through which to ask for that confirmation. **Retention is therefore the
  only safe default.** Any removal is an explicit caller act.
- **No new policy in VIA** (invariant 14). VIA does not choose a
  worktree's path, branch, base, merge target, or when work counts as
  merged. Caller-chosen parameters are compatible with this.
- **Bounds are never widened silently** (invariant 10, C1 §4.3). A worktree
  places work but does not contain it. Every effect of provisioning needs
  authority of its own, not only the child's eventual execution bound.
- **Simple first, measure later.** Act on observed needs. A constructed
  need waits for a named checkpoint or a measured trigger.

## 3. Evidence

### 3.1 Facts and how each was checked

Probes: git 2.43.0, in temporary repositories, 2026-11-13. "Unverified"
means the claim was not checked.

| # | Fact | Source |
|---|---|---|
| F1 | A session's `cwd` is session-scope, must exist at receipt, and is refused on `resume`. | `crates/via-core/src/engine/receipt.rs` `session_cwd`; C1 §4 |
| F2 | Tree bounds compare resolved write roots, treat a path that does not resolve as outside, and refuse rather than clamp. They check the child's execution bound, not any provisioning effect. | C1 §4.3; `crates/via-core/src/engine/bounds.rs` |
| F3 | A linked worktree's `.git` is a file pointing to `<repo>/.git/worktrees/<name>`. The branch ref and admin directory are written under the common `<repo>/.git`, outside the destination. | probe; this checkout's `.git` |
| F4 | `git worktree add` runs the `post-checkout` hook. If the hook fails, `add` exits 1 but **keeps** the finished worktree and branch. | probe |
| F5 | Killing `add` during checkout leaves an entry `locked initializing` plus the branch. `git worktree prune` does **not** remove the entry, and rerunning `add -b` fails with "branch already exists". | probe (a slow smudge filter, then SIGKILL) |
| F6 | `add -b B P` with an existing non-empty `P` fails but **leaves branch `B` created**. An existing *empty* `P` is accepted. A missing ref leaves nothing. | probe |
| F7 | Checkout runs the smudge and process filters (for example LFS). A filter child **outlives** a SIGKILL of git. `-c core.hooksPath=/dev/null` does not disable filters. With **no `process` filter configured**, overriding the filter with an empty `smudge` and `required=false` checks out the raw blob; with `required` left `true`, the add fails. A configured `process` filter takes precedence over `smudge`, so it must be cleared too. That last point comes from git's documentation and was not probed. | probe; gitattributes(5) |
| F8 | `git worktree remove` without `--force` deletes ignored files with exit 0. With `status.showUntrackedFiles=no` (repository config or `-c`), it also **deletes untracked files**. `-c status.showUntrackedFiles=all` on the command restores the refusal. | probe |
| F9 | VIA runs no git today. Host supervises process groups whose owners are turns or shared servers (runtime §5; Store anchors). | code search; `crates/via-store/src/lib.rs` |
| F10 | An auto-started daemon's environment is cleared to `VIA_STATE_DIR`, `VIA_RUNTIME_DIR` and the `BOOTSTRAP_ENV` names. The caller's `GIT_*` settings do not reach it. A daemon started by hand keeps its own environment. | `crates/via-cli/src/client.rs` `spawn_daemon`; `crates/via-adapters/src/config.rs` |
| F11 | Only Codex offers limited bounds. Claude Code, OpenCode and Pi run writers only as `full --network` (C1 §4.2). A full-bound agent can run git itself. | C1 §4.2 |
| F12 | **Unverified:** whether a Codex `workspace_write` agent can write the common `.git`, with or without it in `--allow-dir`. VIA passes extra writable roots (`crates/via-adapters/src/codex/plan.rs`). Qualification covers plain file writes only (`docs/specs/vendors/codex.md`). | open (Q4) |

Corrections to revision r0, which claimed:
- that failed adds roll back completely, killed adds are prunable, and locks
  matter only for removal (F4, F5);
- that named refusals create nothing (F6);
- that omitting `--force` always preserves untracked files (F8);
- that the daemon has only `BOOTSTRAP_ENV` (F10).

### 3.2 Observed needs and constructed needs

**Observed.** Each item names its provenance:
- **Wrong base.** Claude Code's `isolation: worktree` started from
  `origin/HEAD`, not the working branch. Source: a note in
  `.repo-context/learnings.md`, not reproduced here. Explicit-base
  provisioning fixes it, whoever runs it.
- **Merged worktrees pile up.** Snapshot at commit `0f8eac62`
  (2026-11-13): 22 linked worktrees, 19 on branches already merged into the
  integration branch, none removed, none locked or prunable. Which tool
  created each one is **unverified**; the `.claude/worktrees/<name>` paths
  follow the learnings recipe. Build output per worktree is 45–75 GB
  according to the learnings note (not re-measured).
- **Work left uncommitted** in a worktree when a writer's turn ended (Pi
  steer fix round, November 2026). Source: the session's handoff notes.
- **Recipe gaps:** the r0 recipe did not fail closed (review), and F5, F6
  and F8 apply to any caller.

**Constructed** (no incident yet):
- **An MCP agent parent provisions its writers' worktrees.** This is
  scheduled, not hypothetical: plan item 7 lets VIA-spawned agents delegate
  through VIA, the skill gives every writer its own worktree, and the MCP
  design (via-o7k) is accepted with agent parents (its part B) behind the
  B-AUTH review (via-o7k.4).
- **A caller without a shell or git,** for example a hosted façade. A thin
  SDK spawns the `via` binary. That says nothing about whether its process
  can run git or write the repository, so such callers have to be
  classified by what they can provision (§7).
- **A daemon crash during provisioning** (F5 reproduces it; not seen in
  use).

### 3.3 What VIA provisioning buys, separated

| Part | For a shell caller with git (today's coordinator) | For an agent parent over MCP |
|---|---|---|
| Create from an explicit base | The fixed recipe (§6) does the same. Gain: about one guarded block per writer. | **Real** when the parent's bound cannot write the common `.git` (F3, F12). Otherwise the parent runs git itself (F11). |
| Bind as `cwd` before launch | Already true: `cwd` is frozen at spawn (F1). | The same, plus the binding is recorded with the request. |
| Recoverable provisioning (durable intent, then effects) | Git and the Store never share a transaction, so either way it is intent, then effect, then reconcile. VIA's version adds Store-backed recovery and named refusals for partial states (F4–F6). The caller's version is a guarded rerun. Gain: small, unless the caller cannot inspect git. | It matters, because the agent may not be able to inspect or repair git state. |
| Association and provenance (who provisioned what, from which base) | The caller's task table records the same. | Useful for a tree's caller auditing what its agents provisioned. |
| Retention, forever by default | Safe; it is the status quo. | Safe. |
| Deletion | No safe automatic default: F8 deletes ignored and sometimes untracked files, the merge state is caller policy, and processes may outlive the turn (`cleanup: uncertain`). | Same, so it stays out of every option. |

**Costs of VIA provisioning:**
- a new supervised process class (F7 leaves a surviving filter child; F9);
- repository code running without the caller's bound (F4 hooks, F7
  filters), unless it is disabled, and disabling filters changes the
  checkout (F7);
- an explicit git environment instead of the caller's (F10);
- partial states to define and recover (F4–F6);
- a provisioning-authority rule that bounds do not provide today (F2, F3).

Size estimate (unverified): three or four slices for §9.

## 4. Decision (proposed)

1. **Now: no VIA change.** C1, the Store and the daemon stay as they are.
   `cwd` remains a caller-supplied, existing directory.
2. **Now: fix the caller recipe** in the coordinator skill (§6). This
   covers every observed need: it pins and reuses the base, fails closed,
   checks the worktree's identity, handles leftover branches and
   `initializing` locks, and leaves removal to the user, reporting each
   worktree's state and the commands the user may run (§6).
3. **Checkpoint: decide VIA provisioning at B-AUTH** (via-o7k.4, the design
   review of MCP part B's delegation gate in `docs/workstreams/mcp/roadmap.md`),
   using the scenario and decision rule in §7. If the rule says
   build, the build is §9 (creation, association and retention; never
   deletion), with its own spec and roadmap.
4. **Live check Q4 (F12) before the checkpoint**, because the decision
   rule depends on it.

## 5. Alternatives considered

**A. The lease with VIA-driven removal** (at close, tree close or
abandonment). Rejected in every case: removal cannot be made safe
automatically (F8, plus caller-owned merge state). The plan does not require
it.

**B. Creation, association and retention by VIA, never deletion** (§9).
This is the candidate at the checkpoint. For a shell caller it buys almost
nothing. For a limited-bound agent parent it may be the only way to give a
writer its own worktree. It is not built now, because that parent does not
exist yet and its delegation gate is reviewed at B-AUTH (via-o7k.4).

**C. The caller recipe** (§6). Chosen now. It costs nothing in Core and
covers the observed needs.

## 6. The caller recipe

Applied 2026-11-14 to `skills/via-coordinator/SKILL.md` (§5 "A writer's
worktree", §9 "Report the worktrees, then stop"), with its helpers in
`skills/via-coordinator/worktree.sh`. Those are the maintained copy, revised
after five critical reviews. The creation recipe below is the design-time
evidence they were built from. Its removal step no longer applies. The
skill adds:

- one serial setup that pins the base;
- a non-creating identity check;
- **no automated removal.**

**Removal stays with the user.** The coordinator never removes, moves or
prunes a worktree and never deletes a branch. `wt_make` records each task
in the run directory before `git worktree add` and marks it made after;
that record, not branch names, is the inventory. A read-only `wt_report`
shows, per recorded task:
- its path and branch, or a mismatch (never marked made, or its branch or
  worktree gone);
- whether its actual HEAD is merged into the target commit;
- whether the session closed quiescent (C1 leaves `leftovers` null unless
  the close stopped the server, so null proves nothing);
- whether any of this user's processes has its working directory or an
  open file inside, from `/proc`; "unknown", and no commands, where `/proc`
  cannot be read;
- its tracked, untracked and ignored file counts;
- assume-unchanged and skip-worktree entries, whose changes status hides,
  and populated submodules;
- whether it is locked.

The identity check also requires the worktree's git directory to lie under
the repository's `worktrees/` and its `gitdir` file to point back at this
path's `.git`.

For a worktree that passes all of these, it prints commands for the user
to run themselves, as one `&&` chain between marker lines that hold only
commands, every value quoted (`wt_setup` refuses paths with control
characters, such as newlines). The chain is guarded by the report's
snapshot: it rechecks the reported commit, the checked-out branch, the git
directory and its `gitdir` backlink, and that the commit is merged into
the target, then runs `git -C <repo> -c status.showUntrackedFiles=all
worktree remove <path>` (no `--force`; the setting keeps git's
untracked-file refusal, F8). The chain ends with `git branch -d` only when
the branch is merged into what that command checks against (its upstream,
else the repository's HEAD); otherwise a note says why, and `-D` is never
suggested. It warns that removal deletes ignored files such as reports and
build output, and that a change between the removal's recheck and the
removal is not caught.

The report makes no direct writes. Its `git status` and `git ls-files` run
with `--no-optional-locks`, which keeps the index from being refreshed,
and `core.fsmonitor=false`, which keeps any FSMonitor hook or daemon from
starting (probe: a configured hook runs on plain `status`); none runs a
hook. What it invokes may still have side effects: git may run configured
clean or process filters (git-lfs, for example) to compare file content,
and `via status` may start the VIA daemon. A failed `/proc` scan reports
processes as unknown and withholds the commands; an entry that vanishes
during the scan (a process exits, an fd closes) is not a failure.
Processes that `/proc` does not show (another user's, non-dumpable ones,
or ones outside this system, such as a Windows editor under WSL) are not
seen. This user's processes whose entries cannot be read (such as `systemd
--user`) are named in the report but do not withhold the commands;
withholding on them would withhold on most systemd hosts.

**Why.** Every automated design reviewed could lose refs or objects:
- **Delete after checks** (inventory, approval digest, content
  fingerprint): a window between the last check and the delete remains, in
  which a report is appended to or HEAD moves to an unmerged commit.
- **Retire by move, then prune and `branch -d`:**
  - Prune deletes the worktree's HEAD, its reflog and its index, and acts
    on every missing worktree in the repository, whatever a dry run
    showed.
  - `branch -d` deletes the branch's reflog.
  - Copies outside git keep commit ids, not objects. Reflog-only commits
    and staged-only blobs can then go at the next automatic `gc`, because
    gc's expiry counts the object's age, not the time since retirement.
  - Plain `mv` may copy and delete instead of renaming; equal device ids
    don't rule that out.

Guarding each window added machinery without closing it. The owner's rule
is that nothing is destroyed without the user's own go-ahead, so the
coordinator reports and the user decides.

`$REPO`, `$WORKTREES` (an absolute, canonical directory, inside a
`--ceiling-allow-dir` when the ceiling is `workspace_write`), `$BASE` and
`$TARGET` are the coordinator's. Each function returns non-zero at the
first failed step, and nothing after it runs. Do not spawn the writer
unless `make_worktree` returned 0. The lock check reads the worktree's own
git directory (`locked`), so it needs no parsing of `git worktree list`.
Tested with spaces in every path, against:

- a rerun;
- a worktree locked by hand;
- the `initializing` lock left by a killed `add`;
- a leftover branch;
- an unrelated directory;
- the main checkout reached through a symlink;
- a wrong branch.

```bash
stop() { echo "STOP: $*" >&2; return 1; }
# Once per run: pin the base; record BASE_SHA in the task table and reuse it on reruns.
pin_base() {
  BASE_SHA=$(git -C "$REPO" rev-parse --verify "$BASE^{commit}") || { stop "no base $BASE"; return 1; }
  COMMON=$(git -C "$REPO" rev-parse --path-format=absolute --git-common-dir) || { stop "not git: $REPO"; return 1; }
}
# Per writer: sets WORKTREE and BRANCH; returns non-zero unless the worktree is ready.
make_worktree() {
  local gitdir
  WORKTREE="$WORKTREES/$TASK"; BRANCH="wt/$RUN_ID-$TASK"
  if [ ! -e "$WORKTREE" ]; then
    if git -C "$REPO" rev-parse -q --verify "refs/heads/$BRANCH" >/dev/null; then
      stop "branch $BRANCH exists without its worktree (an earlier add failed): ask before reusing it"; return 1
    fi
    git -C "$REPO" worktree add -b "$BRANCH" "$WORKTREE" "$BASE_SHA" \
      || { stop "worktree add failed: inspect $WORKTREE and $BRANCH before retrying"; return 1; }
  fi
  # This repository's linked worktree, on this branch, from this base, and not locked
  # (a killed add leaves `locked` in the worktree's own git directory).
  gitdir=$(git -C "$WORKTREE" rev-parse --absolute-git-dir) \
    && [ "$gitdir" != "$COMMON" ] \
    && [ "$(git -C "$WORKTREE" rev-parse --path-format=absolute --git-common-dir)" = "$COMMON" ] \
    && [ ! -e "$gitdir/locked" ] \
    && [ "$(git -C "$WORKTREE" symbolic-ref -q --short HEAD)" = "$BRANCH" ] \
    && git -C "$REPO" merge-base --is-ancestor "$BASE_SHA" "$BRANCH" \
    || { stop "$WORKTREE is not this task's finished worktree"; return 1; }
}
```

- The worktree starts at a commit, so the child does not see uncommitted
  edits in `$REPO`.
- The `post-checkout` hook and filters run as the coordinator (F4, F7). A
  hook failure leaves a finished worktree, which the checks above accept
  only if it is intact.
- **Removal** (no longer applies, above): the r0 design had the coordinator
  run an inventory, `git worktree remove` and `git branch -d`. Now the user
  runs them, from `wt_report`'s output.
- **For a Codex `workspace_write` writer, the coordinator commits** until
  Q4 shows the writer can (F12).

## 7. Checkpoint and revisit conditions

**Checkpoint: B-AUTH (via-o7k.4),** the design review of MCP part B's
delegation gate. `docs/workstreams/mcp/roadmap.md` lists this scenario and
rule among the deferred decisions B-AUTH answers, with the Q4 live check
run first. Representative scenario:

> **Layout.** Two sibling directories under `/work/proj`:
> - `/work/proj/repo` is the main checkout; its common git directory is
>   `/work/proj/repo/.git`.
> - `/work/proj/worktrees` holds the writers' worktrees.
>
> **Root.** `--ceiling-bound workspace_write --ceiling-allow-dir /work/proj/repo
> --ceiling-allow-dir /work/proj/worktrees`, no network, `max_depth 2`.
>
> **Parent** (depth 1). Codex `workspace_write`, `cwd /work/proj/repo`,
> `extra_write_dirs ["/work/proj/worktrees"]`, no network.
>
> **Writers** (depth 2, two of them). Codex `workspace_write`,
> `cwd /work/proj/worktrees/<task>`, no extra write dirs, no network. Each
> needs its own worktree from one base commit.
>
> **Admission (C1 §4.3).**
> - The parent's write roots, its cwd and `/work/proj/worktrees`, each lie
>   inside a ceiling directory.
> - Each writer's cwd lies inside the parent's `/work/proj/worktrees` and
>   inside the ceiling's.
> - Modes and network are equal or narrower.
>
> Every spawn is therefore admitted. The checkpoint test confirms this
> first, with pre-created destinations, before it tests provisioning. The
> common `.git` lies inside the parent's cwd, so this bound already grants
> the parent every path that `git worktree add` writes (F3).

**Decision rule.** It judges provisioning only inside the authority the
scenario grants. A probe that adds authority (a wider bound, another write
root, `full`) is recorded, but it does not decide.
- **Build §9** only if all of these hold:
  - the design B-AUTH approves admits the scenario;
  - Q4 shows that the parent, inside exactly this bound, cannot run
    `git worktree add` for a writer, for example because Codex's sandbox
    protects `.git` beneath a writable root;
  - the design offers no pre-provisioning instead (the root's caller
    creating the destinations before delegation and naming them in the
    brief).
- **Stay deferred** if B-AUTH gives such parents only `full`
  bounds (F11), if pre-provisioning is accepted, or if the parent succeeds
  inside exactly this bound.

B-AUTH also answers the subscription design's scenarios (via-3ew).

**Recipe incidents (observed trigger):**
- **Workload:** writer worktrees created with the §6 recipe, in VIA's own
  coordinator runs.
- **What counts:** wrong base; a half-made or `initializing`-locked
  worktree; a leftover branch that blocked a rerun; evidence lost at
  removal; a recipe step that let the run continue after a failure.
- **Where recorded:** a Beads issue labelled `worktree-incident`, with the
  run and the step.
- **Budget:** two incidents of a kind VIA provisioning would prevent,
  within 30 days or 40 writer worktrees, whichever ends first, reopens Q3
  outside the checkpoint.

**A caller that cannot provision** (any caller other than a shell with git
and write access to the repository, for example a hosted façade): the
first such caller filed as a Beads feature, with its provisioning
capability stated, reopens Q3.

## 8. Owner decisions and the questions as asked

Decided by the owner on 2026-11-14:
- **Q1:** defer item 8 to the MCP checkpoint, which is B-AUTH
  (via-o7k.4).
- **Q2:** apply the recipe to the coordinator skill now (done).
- **Q5:** the name is **provisioned worktree**.
- **Q3, Q4 and Q6:** stay as recommended. The build waits for the
  checkpoint. The Q4 live check runs before B-AUTH, inside the §7
  scenario bound. If the build goes ahead, authority is a root-level grant.

The questions as asked:


**Q1. Defer item 8 to the MCP checkpoint (§7)?** This departs from the
approved plan. **Recommendation: yes.** The observed needs are met by the
caller recipe. The one strong need, an agent parent, depends on bound and
authority choices that via-o7k is making now.

**Q2. Apply the §6 recipe to the coordinator skill now?**
**Recommendation: yes,** as its own bead, reviewed like other skill
changes. It closes the gaps in the r0 recipe that the review found.

**Q3. If you prefer to build now: §9 (creation, association and retention;
never deletion), not the lease.** **Recommendation: wait for the
checkpoint.** If built, it needs its own spec and roadmap first.

**Q4. Run the live check now, inside the bounds of §7's scenario layout:**
- (a) can the parent run `git worktree add` for a writer;
- (b) can a writer commit, first with its scenario bound, then with
  `--allow-dir /work/proj/repo/.git`, which is still inside the ceiling and
  the parent's write roots, so it is authority the caller may grant?

Only (a), inside exactly the scenario bound, feeds §7's decision rule; (b)
sets the skill's commit rule. **Recommendation: yes, before the
checkpoint,** with the live-check model.

**Q5. Naming.** "Lease" implies that VIA reclaims the worktree, and every
option here rules that out. **Recommendation:** call it a **provisioned
worktree** if it is built, and add it to `.repo-context/CONTEXT.md` then,
with _Avoid_: lease, workspace (which collides with `workspace_write`).

**Q6. Provisioning authority, if built:** a grant fixed at root open versus
the parent's bound covering the common `.git`. **Recommendation: the
root-level grant** (§9). A human sets it once per tree, as with the
ceiling, and it does not ask agents to hold write access to `.git`.

## 9. The smaller build, scoped for the checkpoint (not a spec)

Creation, association and retention only. VIA never removes a worktree, a
branch or a file.

**Shape.**
- `spawn` gains `worktree?: {base, branch, path}`, and `cwd` names the
  repository.
- At receipt the session's effective `cwd` is `path`.
- Provisioning runs after the receipt, before the first launch, as part of
  turn 1's dispatch. The receipt is therefore the durable intent.
- What later turns find depends on open requirement R2 below.

**Authority.** Provisioning writes three places:
- the destination;
- the common `.git` (the branch ref and the `worktrees/<id>` admin
  directory, F3);
- whatever hooks and filters touch.

Bounds authorize none of these today (F2). Rules:
- **Inside a tree:** the root carries an explicit grant, fixed at
  `root/open`, that names the repositories (by common git directory) and the
  destination directories where VIA may provision for that tree. A
  provisioning request outside the grant is refused by name. No grant means
  no provisioning in that tree.
- The child's execution bound is still checked as today. Because the
  destination does not exist yet, the check uses `path`'s resolved parent
  plus the leaf name, inside the receipt transaction.
- **Outside a tree:** the caller is the CLI user, who could run git
  themselves, so only the path rules apply.
- **Hooks are disabled.** Every configured smudge or process filter is
  overridden to none with `required=false` (F7). The receipt warns
  `worktree_filters_skipped`, naming them. A caller that needs hooks or
  filters uses the caller recipe.
- Git runs with an explicit environment (`HOME`, `PATH`, `LANG`). No
  `GIT_*` variable is inherited (F10). The spec fixes the exact list.

**Recovery.**
- **Prechecks before any effect:**
  - the base resolves to a commit, frozen in the receipt;
  - the path is absent (refused even if it exists empty, F6, so VIA never
    adopts someone else's directory);
  - the branch is absent.
- The receipt commits the session, turn 1, the key identity and
  `{path, branch, base_commit, repo_common_dir}` in one transaction. This is
  the durable association that ties any later git state to this request
  (F1; the key and identity rules of C1 §3.2).
- **Dispatch** runs `git worktree add -b BRANCH PATH BASE_COMMIT`, then
  verifies the result:
  - the worktree is registered at the path;
  - HEAD is on the branch, at the base commit;
  - the worktree is not locked.

  Only then does the agent launch.
- **Failures** fail turn 1 with a new failure class `provision_failed`,
  with `data`:
  - `reason`: `branch_exists`, `path_exists`, `base_not_found`, `git_failed`
    or `partial`;
  - `left`: `{branch?, worktree?, locked?}`, naming the residue (F4–F6),
    which VIA never removes.
- **Restart** with turn 1 in provisioning: inspect the git state against the
  receipt's facts.
  - `initializing`-locked or otherwise partial (F5): fail the turn
    `provision_failed` with `reason: partial`.
  - Proving that provisioning completed is open requirement R3. Until it is
    solved, a restart fails the turn and keeps the worktree, and never
    launches.
- A keyed retry replays the stored receipt. Keeping two requests from
  claiming one destination or branch is open requirement R1.

**Supervision.**
- Git runs under Host as a new anchor owner kind (provisioning, owned by
  turn 1). It gets the same process-group absence proof and leftover scan
  as vendor processes, so a surviving filter child (F7) is reported.
- A fixed provisioning deadline counts toward the turn's wall deadline.
- `cancel` before or during provisioning stops the group and fails nothing
  else. The worktree, whole or partial, is left and named.
- Daemon death follows runtime §5 (the anchor kills the group). Restart
  reconciles as above.
- The turn's cleanup facts cover the provisioning group.
- Whether the anchors table needs a new owner kind, and so schema v12
  rather than v11, is a spec question. Assuming the owner's daily Store
  already migrated to v11 is an inference, not verified.

**Open requirements a future spec must solve** (from the r2 review; not
designed here; they apply only if this is ever built):

- **R1. Exclusive reservation.** Two requests with different keys can both
  pass the absent-path and absent-branch prechecks and both commit
  receipts before either dispatches. The spec must reserve the canonical
  destination and the repository and branch pair atomically across
  provisioning intents, or refuse competing claims, including during
  recovery.
- **R2. Provisioning gates every launch.**
  - No agent launch of any turn of the session until provisioning has
    succeeded.
  - The spec must also say what happens to queued successors and to later
    `resume` calls after provisioning fails or is cancelled: C1 §7.3 allows
    successors after a terminal failure, and a resume reuses the frozen
    `cwd`.
- **R3. Proof of completion.** An expected HEAD with no lock does not prove
  checkout finished: git sets HEAD before checkout and removes the
  `initializing` lock on a checkout failure, before its own cleanup, so a
  crash between the two leaves an unlocked, incomplete worktree. The spec
  needs durable evidence of success, or an independent completeness check.
  Otherwise it keeps the worktree, fails, and never launches.

**Not in scope:** removal, handoff of a session into another worktree, and
setup scripts.
