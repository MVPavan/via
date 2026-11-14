---
name: via-coordinator
description: Use when you coordinate other coding agents through the `via` CLI — delegating bounded tasks to workers or reviewers on Claude Code, Codex, OpenCode or Pi, running them in parallel under one root, collecting their completions from its mailbox, and verifying their results. Skip it for work small enough to do yourself, and when the user wants a different delegation tool.
---

# Coordinating agents with VIA

You are the coordinator. Workers run as VIA sessions, spawned as children of
one **root** that you open per run. The split of duties is fixed:

- **You own policy:** what to delegate, to which harness and model, the
  briefs, bounds, deadlines per turn, review rounds, merging and final
  verification. VIA never writes a prompt or picks a parameter for you.
- **VIA owns the ownership facts:** which root owns each child, one
  completion notice per ended turn in the root's mailbox, your
  acknowledgement cursor, the tree's limits and deadline, and stopping or
  closing the whole tree.
- **VIA enforces bounds in the tree:** every new spawn or resume is
  admitted only if its bound is within the current bound of every ancestor
  and the root's ceiling. Otherwise it is refused (`bound_exceeds_parent`),
  never narrowed for you. Turns already accepted keep the bound frozen at
  their receipt.

A worker's report is a claim until you check it.

## 1. Decide what to delegate

Delegate bounded, independent tasks: a bug with a clear acceptance check, a
read-only review, a research slice. Keep small or tightly coupled work
yourself. Every worker that writes files gets its own git worktree and
branch, even when two tasks touch the same files; you merge their diffs
afterwards. Make it with the recipe in section 5. Never remove or move a
worktree or delete a branch: section 9 reports them to the user. Read-only workers can share one checkout.

## 2. Preflight

```bash
via models
MODEL=gpt-6-luna    # a model name from `via models`
via describe --harness codex --model "$MODEL" --bound read_only --require cancel --json
```

`describe` starts no agent; it shows whether the route accepts the bound and
the verbs you need. Bounds per route:
- Codex: `read_only`, `workspace_write`, or `full --network`. Only Codex
  enforces a limited bound, so use Codex `read_only` for reviewers and
  researchers.
- Claude Code, OpenCode and Pi: only `full --network`.

`--effort` is optional. On OpenCode it must be a variant the chosen model
offers, or the turn fails `submit_failed`; leave it out when unsure.

## 3. Run directory, root and task table

Receipts and handles are secrets: every spawn and root receipt that the
CLI prints contains its handle. Keep them in a private directory outside
any checkout, never in a path Git can commit:

```bash
RUNS="${XDG_STATE_HOME:-$HOME/.local/state}/via-runs"
mkdir -p "$RUNS"
RUN=$(mktemp -d "$RUNS/run-XXXXXXXX")   # created new and private (0700)
RUN_ID=$(basename "$RUN")               # unique; part of every key
umask 077
new_handle() { printf 'h_%s\n' "$(head -c 32 /dev/urandom | base64 -w0 | tr '+/' '-_' | tr -d '=')"; }
```

Open **one root per run**. Create its handle file once and never overwrite
it; a retried open with the same key and handle returns the same root:

```bash
[ -e "$RUN/root.handle" ] || new_handle > "$RUN/root.handle"
via root open --label "$RUN_ID" --deadline-ms 14400000 \
  --handle-file "$RUN/root.handle" --idempotency-key "$RUN_ID-root" \
  --json > "$RUN/root.tmp" && mv "$RUN/root.tmp" "$RUN/root.json"
ROOT=$(jq -r .root_id "$RUN/root.json")          # r_…
```

- `--deadline-ms` is the whole tree's deadline, fixed at open
  (`deadline_at` in the receipt). It cannot be extended: size it to the
  run. Leave it out for no tree deadline.
- `--max-children N` (1–32, default 32) caps the root's open children at
  once. Keep the default `--max-depth` (1): your workers do not spawn
  children of their own.
- `--ceiling-bound B` caps every worker's bound; it is fixed for the
  root's life. A root has no `cwd`, so its only write roots are its
  `--ceiling-allow-dir` directories (absolute, existing, repeatable), and
  network is off unless you add `--ceiling-network`. Pick one:
  - any Claude Code, OpenCode or Pi worker, or any Codex `full` worker: no
    ceiling (`--ceiling-bound full --ceiling-network` is the same);
  - Codex reviewers only: `--ceiling-bound read_only`;
  - Codex writers whose worktrees all lie under one directory:
    `--ceiling-bound workspace_write --ceiling-allow-dir "$WORKTREES"`,
    plus `--ceiling-network` if any worker passes `--network`. Each
    worker's `--cwd` and `--allow-dir` must resolve (symlinks followed)
    inside a ceiling directory. Without `--ceiling-allow-dir`, a
    `workspace_write` ceiling admits no writer.

The **root's handle** authorizes `resume`, `steer`, `cancel` and `close`
of every child, the mailbox `ack`, and the tree `cancel` and `close`. Pass
it only by file (`--handle-file`, `--parent-handle-file`), never on a
command line.

Keep a task table in `$RUN` with **one row per session**: task, harness,
model, effort, cwd, session, current turn address, spawn key, last resume op
key and round, state, outcome. A task that gets a replacement session gets a
new row; mark the old row superseded and close that session (section 9).
**Write the row as soon as a spawn or resume is accepted**, and again when
its notice is recorded. VIA keeps the facts (children, notices, cursor);
the table keeps your policy (task, brief, round, review state).

After a restart or context loss, set `RUN`, `RUN_ID` and `ROOT` back from
the existing directory (worktree inputs come back from `$RUN/worktree.env`
when you load `$RUN/worktree.sh`, section 5) and rebuild from VIA: `via list --root "$ROOT"`
(every child, closed ones included, paged by `--cursor`), a mailbox pass
(section 6; unacknowledged notices come back) and `via status "$ROOT"`
(open children, live turns, any open tree operation).

## 4. The worker brief

A worker does not get your conversation, only its brief and its working
directory. Nothing is inherited from the root or from you. Its harness may
still load its own configuration (instruction files, hooks, skills, MCP
servers). If a receipt or envelope warns `config_switch_unverified`, that
configuration may apply and may conflict with your brief.

Write each brief as a file with:
- **Outcome:** what done means, and the acceptance checks to run.
- **Scope:** owned paths, paths not to touch, and what is out of scope.
- **Context:** pointers to the files, evidence and decisions it needs. Copy
  evidence into its working directory if it lives elsewhere.
- **Constraints:** repository rules, credentials it must not read,
  processes it must not touch.
- **Report:**
  - writers save a report file inside their worktree and end with a short
    message: status (`DONE`, `DONE_WITH_CONCERNS`, `NEEDS_CONTEXT`,
    `BLOCKED`), a one-line summary, the commit and the report path;
  - read-only workers cannot write files, so they return the whole report
    as their final answer, and you save it.
- **Claude Code workers:** "Run long commands in the foreground." A Claude
  turn ends at its final message. VIA then stops Claude Code, and any
  follow-up Claude would run for a background command never happens.
  Processes that command started may survive as leftovers.

## 5. Spawn children under the root

### A writer's worktree

Git can fail part-way and leave a branch with no worktree, or a half-made
worktree. Use the helpers in `worktree.sh`, in this skill's directory, and
nothing else (bash, git and jq). Before you prepare any writer, copy them
into the run, then run `wt_setup` once:

```bash
cp -- "$SKILL_DIR/worktree.sh" "$RUN/worktree.sh" || exit 1   # SKILL_DIR: this skill's directory
. "$RUN/worktree.sh" || exit 1
# The repository checkout, an existing worktrees directory (inside a --ceiling-allow-dir
# with a workspace_write ceiling), the base revision, and the branch the work merges into.
wt_setup /path/to/repo /path/to/worktrees main main || exit 1
```

`wt_setup` pins the base to one commit, records the four inputs in
`$RUN/worktree.env` and refuses to run twice. Prepare writers one at a
time, in any shell:

```bash
. "$RUN/worktree.sh" || exit 1
wt_make fix-login || exit 1      # sets WORKTREE and BRANCH; spawn in this shell, nothing on STOP
```

- `wt_make` records the task in `$RUN/<task>.worktree` before it runs
  `git worktree add`, and marks it made once the worktree checks out.
  These records are the run's inventory.
- `wt_make` is safe to rerun. It accepts only a task it marked made whose
  worktree is still exactly the top of this repository's linked worktree,
  with git's records pointing back at it, is unlocked, is on
  `refs/heads/$BRANCH` and is built from the pinned commit. A task recorded
  but never marked made, or a path or branch this run did not record, is a
  `STOP`.
- On `STOP`, do not delete or force anything: show the message to the user.
- The writer does not see uncommitted edits in the repository. Commit what
  it needs before `wt_setup`.
- A Codex `workspace_write` writer may be unable to commit, because a
  worktree's git data lives in the repository's `.git`, outside its write
  roots. Have it leave its changes uncommitted, and commit them yourself.

### Spawn

Inputs: `TASK` (a short name: letters, digits, `.`, `_`, `-`), `MODEL`,
`WORKTREE` (from `wt_make "$TASK"` for a writer, any checkout for a
read-only worker) and `BRIEF`. Each child
has its own handle file, created once:

```bash
TASK=fix-login BRIEF=/path/to/brief.md
KEY="$RUN_ID-$TASK"            # spawn key: at most 64 characters, so TASK at most 50
[ -e "$RUN/$TASK.handle" ] || new_handle > "$RUN/$TASK.handle"

via spawn --harness codex --model "$MODEL" --bound workspace_write \
  --cwd "$WORKTREE" --label "$TASK" --prompt-file "$BRIEF" \
  --parent "$ROOT" --parent-handle-file "$RUN/root.handle" \
  --handle-file "$RUN/$TASK.handle" --idempotency-key "$KEY" \
  --wall-ms 7200000 --idle-ms 1200000 --background --json > "$RUN/$TASK.spawn.tmp" \
  && mv "$RUN/$TASK.spawn.tmp" "$RUN/$TASK.spawn.json"

SESSION=$(jq -r .session_id "$RUN/$TASK.spawn.json")
TURN=$(jq -r .turn "$RUN/$TASK.spawn.json")      # s_…/1
```

For a Claude Code, OpenCode or Pi worker, use `--bound full --network`
instead. For a reviewer, use Codex with `--bound read_only` and no
`--network`.

- Record `SESSION`, `TURN` and `KEY` in the task table at once.
- **Keep the child's handle file until its receipt is stored**
  (`$TASK.spawn.json` exists). Until then a retry must send the same child
  handle. After that the root's handle authorizes everything for the child.
- **Retry a spawn only with the same key, the same two handle files and
  identical parameters.** It then returns the original receipt instead of
  starting a second agent, even after the tree filled or its deadline
  passed. Any change, including another valid handle, is refused as
  `idempotency_conflict`. A replacement session needs a new task name and
  so a new key and handle.
- Size `--wall-ms` and `--idle-ms` to the task. The defaults are 1 h wall
  and 10 min idle; implementation tasks often need more. A turn also stops
  at the tree's deadline, whichever comes first.
- By default the daemon runs at most 8 vendor processes at once. A Codex or
  OpenCode server counts once, however many sessions it serves; each Claude or
  Pi turn counts once. Spawns past the limit wait for a slot.

Spawn refusals specific to the tree:

| Error | Action |
|---|---|
| `tree_limit` (`data.limit: max_children`) | Plan batches that leave places for reviewers and fix rounds. Close only children whose verification and every planned round are finished (section 9), then spawn again; never close a writer that may still need a fix round. |
| `tree_deadline_passed` | The run's deadline passed. Open a new root and spawn replacement sessions there. |
| `bound_exceeds_parent` (spawn or resume) | `data.ancestor` names the refusing root or session, `data.dimension` the cause: `mode`, pass a narrower `--bound`; `network`, drop `--network`; `write_roots`, move `--allow-dir` (and, on spawn, `--cwd`) inside the ceiling's directories; `unstated`, pass an explicit `--bound`; `passthrough` (`data.field: vendor_args`), on spawn drop the `-- VENDOR_ARG…`. A resume cannot change a session's `cwd` or vendor arguments: if those are the cause, spawn a replacement session. A ceiling that is itself wrong needs a new root. |
| `admission_refused`, `data.reason: tree_operation` | A tree cancel or close is running. A refused spawn or resume has no `data.operation`; `via status "$ROOT"` shows it (`operation`). `via wait "$ROOT" --tree`, then retry; an `operation.error` stops that (section 9). |
| `session_closed`, `data.field: parent` | The root is closing or closed; open a new root. |

## 6. Collect completions: the mailbox

Every turn of a child that ends, however it ends (completed, failed,
cancelled, a deadline, `unknown` after a restart), puts exactly one notice
in the root's mailbox. A later revision of an `unknown` turn adds one more
notice with a higher `revision`. Notices come back on every read until you
acknowledge them, so delivery is **at least once**: dedupe by
**(turn address, revision)**. A notice is metadata only (`seq`, `child`,
`turn`, `label`, `state`, `revision`, `failure_class`, `stop_reason`,
`cleanup`, `ended_at`, `auto_declined_requests_total`, `warnings`); the envelope stays
with `via result`.

One pass of the loop: pull, record each new notice from its envelope, then
acknowledge. Never acknowledge a notice before its outcome is recorded.

```bash
mkdir -p "$RUN/results"; touch "$RUN/seen"
via mailbox "$ROOT" --wait-ms 30000 --json > "$RUN/mail.json"   # unacknowledged notices
recorded=yes
while read -r notice; do
  T=$(jq -r .turn <<<"$notice"); R=$(jq -r .revision <<<"$notice")
  grep -qxF "$T $R" "$RUN/seen" && continue        # notice already handled
  rc=0; via result "$T" --json > "$RUN/envelope.json" || rc=$?
  # 0: completed; 3: failed, cancelled or unknown, envelope written; else stop
  if [ "$rc" != 0 ] && [ "$rc" != 3 ]; then recorded=no; break; fi
  E=$(jq -r .revision "$RUN/envelope.json")        # the current envelope's revision
  F="$RUN/results/${T/\//-}.r$E.json"              # one record per (turn, revision E)
  if [ ! -e "$F" ] && ! mv "$RUN/envelope.json" "$F"; then
    recorded=no; break                             # not recorded: no ack
  fi
  echo "$T $R" >> "$RUN/seen" || { recorded=no; break; }   # received; ack may cover it
done < <(jq -c '.notices[]' "$RUN/mail.json")
if [ "$recorded" = yes ] && [ "$(jq '.notices | length' "$RUN/mail.json")" -gt 0 ]; then
  via mailbox ack "$ROOT" --through "$(jq .next_after "$RUN/mail.json")" \
    --handle-file "$RUN/root.handle" --json
fi
```

`via result` returns the turn's current envelope, so key the outcome by the
envelope's own `revision` (E), not the notice's (R): when E is above R the
notice is superseded and its outcome is the newer revision, recorded once.
Then update the task table from each new file in `$RUN/results`
(section 7).

- Repeat passes until every turn you are waiting for has a recorded
  outcome. With nothing pending, `--wait-ms 30000` (the maximum) returns as
  soon as a notice commits, or an empty page at the bound; run it again.
- `more: true` means more notices are pending: run the next pass at once.
- An empty page with `next_after: null` means the daemon could not read the
  mailbox in time: read again; there is nothing to acknowledge.
- `ack` is monotonic: a retry, or a lower `--through`, changes nothing. A
  `--through` above `head` is `invalid_params`.
- A page read without `--after`, as above, always starts at the
  acknowledged cursor (`acked_through`), so an unacknowledged notice comes
  back on the next pass and after a restart. `via mailbox "$ROOT" --follow`
  instead keeps its own cursor in memory, moving past each page it prints
  (from the acknowledged cursor again when a page's `next_after` is null);
  it never acknowledges, and its position is lost when it exits. Use the
  page pass for the coordinator loop; `--follow` is only for watching.
- Exit codes: `mailbox` and `ack` exit 0 with their result, 2 on a request
  error (JSON on stderr) and 4 when the daemon is unreachable.

To block on one specific turn instead, `via wait "$TURN" --timeout-ms
3600000 --json` prints its envelope (exit 0 completed, 3 failed, cancelled
or unknown, 2 with `wait_timeout` while it still runs: wait again, never
resubmit). Its notice still arrives in the mailbox; record and acknowledge
it as above.

## 7. Read the envelope

| `state` | What to do |
|---|---|
| `completed` | Read `final_text`. Over 256 KiB it is in the file named by `final_text_file`; if that says `truncated: true`, the answer is incomplete, so ask the worker for the missing part. Then verify (section 8). |
| `failed` | See the failure table below. |
| `cancelled` | Check `cancel.cleanup` and `leftovers` (section 9). |
| `unknown` | VIA could not tell how the turn ended, e.g. after a daemon restart. **Do not resend blindly:** the work may have happened. Inspect the workspace and the evidence first (below). If VIA revises it later, a notice with a higher `revision` arrives. |

| `failure.class` | Action |
|---|---|
| `deadline_wall`, `deadline_idle` | Check `cancel.cleanup` and the workspace, then resume with more time. |
| `deadline_tree` | The run's tree deadline passed; more time on a resume will not help (`tree_deadline_passed`). Open a new root and spawn replacement sessions there. |
| `auth`, `rate_limit` | Fix the login, or wait for the limit to reset, before another turn. |
| `budget_exceeded` | Read `failure.vendor_code` and `failure.message`: an account quota needs the account fixed, while a turn or session budget (such as a step limit) needs a smaller task or a larger budget. |
| `submit_failed` | The vendor never accepted this prompt. Read `failure.message`, `failure.vendor_code` and `failure.data` (it can be absent). `data.reason` names the cause: a request problem such as `invalid_param` (with `field`), an infrastructure one such as `handshake_refused` or `launch_failed`, a settings mismatch, or an earlier turn whose cleanup was not proven. In the last case check for leftover processes before retrying. |
| `context_exceeded` | The conversation is full. Start a replacement session with a condensed brief. |
| `resume_mismatch` | The vendor returned a different or fresh session. Start a replacement session. |
| `structured_output_invalid` | Read `failure.data.reason`: `invalid` means the answer did not match `--output-schema` (resume and ask again, or relax the schema); `validation_limit` means VIA could not finish checking it. |
| `daemon_restart`, `store` | Check `via daemon status` (`health`, `store_failure`) before anything else. Treat the work like `unknown`. |
| anything else (`overflow`, `protocol`, `process_exited`, `server_lost`, `vendor_error`, …) | Read the evidence (below), check how much of the work exists in the workspace, then decide whether to resume. |

**Declined requests.** Workers run never-ask: VIA declines every approval
or question the vendor raises. A notice's `auto_declined_requests_total` is
only a count. When it is above 0, read the envelope's
`auto_declined_requests` (`vendor_method`, `summary`, `blocking`, `at`,
`event_seq`) before you decide; to answer a blocking question, resume the
worker with the answer in the prompt. Never try to grant an approval.

**Reading evidence:** `via logs "$TURN"` prints file locations, not
contents. Open the files: `stderr.log` (absent on shared-server routes), the
spill files, and the vendor `transcript`. The transcript is only a hint and
can be `null`. If you cannot recover the full record, treat what happened as
uncertain.

Warnings never stop a turn, but some change how you read it:
- `observations_lost`: the envelope may be incomplete; read the transcript.
- `cancel_cleanup_uncertain`, `predecessor_cleanup_uncertain`: check for
  leftover processes.
- `config_switch_unverified`: the worker's own configuration may have applied.
- `vendor_version_untested`: it runs; suspect the version first if behaviour
  is odd.

## 8. Verify, then review

1. Run the acceptance checks yourself on the worker's branch and read the
   diff.
2. For a review, spawn a fresh read-only reviewer under the same root. Give
   it the diff and the brief, not your conclusion, and ask for every
   instance of each issue.
3. **Fix rounds resume the same session, with the root's handle.** The
   worker keeps its context:

   ```bash
   ROUND=2                       # increment for each new round; keep it for retries
   FINDINGS=/path/to/findings-round-$ROUND.md
   via resume "$SESSION" --handle-file "$RUN/root.handle" --prompt-file "$FINDINGS" \
     --op-key "round-$ROUND" --json > "$RUN/$TASK.resume-$ROUND.json"
   TURN=$(jq -r .turn "$RUN/$TASK.resume-$ROUND.json")
   ```

   Record `ROUND`, the op key and the new turn address in the task table at
   once. A retry of the same round reuses its key, findings file and the
   root's handle unchanged (another valid handle is `idempotency_conflict`);
   a new round gets a new number. Its notice arrives in the mailbox like the
   first turn's. Ask the reviewer's session only "fixed?" and "any new
   defects?".
4. Stop when no blocker or important finding remains. Minor findings never
   add a round.
5. Rerun the acceptance checks after the last fix, and the full checks on
   the integrated tree after merging.

`resume` returns once the turn is accepted. A resume sent while a turn runs
is queued behind it (at most 8 per session). It is not mid-turn input; for
that, `via steer` adds text to the running turn on Claude (only while a tool
runs), Codex and Pi, and is `unsupported_verb` on OpenCode. A resume after
the tree's deadline is `tree_deadline_passed`.

## 9. Stop, settle and close the tree

**Stop all running work** (sessions stay open for later rounds):

```bash
N=1                            # increment per new cancel; keep it for retries
via cancel "$ROOT" --tree --handle-file "$RUN/root.handle" \
  --op-key "$RUN_ID-cancel-$N" --wait --json > "$RUN/cancel-$N.json"
```

The targets are every queued and running child turn at acceptance. The
reply (`state: done`) has `outcomes` (targets by final state; one that
finished on its own counts under its own state) and `cleanup`
(`quiescent` only if every running target was proved stopped).
`prior_uncertain` covers every child, open or closed, with work not yet
proved stopped, this cancel's own targets included: `sessions` lists at
most 64 of them, `total` counts them (a lower bound when `incomplete`). Each cancelled turn still gets its notice: run a mailbox
pass. To stop one worker's turn only, use
`via cancel "$SESSION" --handle-file "$RUN/root.handle" --wait --json`.

**Wait until nothing in the tree runs:**

```bash
via wait "$ROOT" --tree --timeout-ms 600000 --json
```

Settled means no open session below the node has a queued or running
turn (a turn whose cancel cleanup is still `pending` counts as running)
and no tree cancel or close covering the node is open. Exit 0 once
settled, whatever the outcomes (`latest` counts the open children by their
latest turn's state). Exit 2 with `wait_timeout` means no settled snapshot
was read before the bound: `data.queued` and `data.running` are the last
completed read's counts, `null` when no read finished. Zero counts mean
that, at that read, an open tree operation was the reason
(`via status "$ROOT"` shows `operation`). Run it again, unless
`via status "$ROOT" --json | jq .operation.error` is not `null`: that
operation errored in this daemon and will not finish (a `--wait` or
`--op-key` retry of it is `store_error`, `data.operation_state: open`).
Stop retrying, keep `$RUN` and its op keys, and ask the user: only a daemon
restart replays it (`via daemon stop --force`, which stops every session of
that daemon; a drain waits for the operation forever). Settled is
a snapshot: a later spawn or resume unsettles it. It does not read notices
for you; run a mailbox pass after it.

**Close a worker** during the run only after its verification and every
planned round are finished (a closed session refuses resume), to free a
place under `max_children`: `via close "$SESSION" --handle-file
"$RUN/root.handle" --json`. Check its `cleanup` and `leftovers`. Closing
twice is safe.

**Close the root** when the run is over. It closes every open child, then
the root, and replies when all are closed:

```bash
via close "$ROOT" --handle-file "$RUN/root.handle" --op-key "$RUN_ID-close" \
  --json > "$RUN/close.json"
```

- `--mode force` stops running work at once; the default `graceful` lets
  agents stop within `--deadline-ms` (default 10000), one deadline for the
  whole tree.
- `closed_sessions` and `cancelled_turns` count what it closed and
  stopped. `cleanup: quiescent` means no work anywhere in the tree is
  unproven. `uncertain` names those children in `uncertain_sessions` (at
  most 64; `uncertain_total`, a lower bound if `uncertain_incomplete`). For
  each, `via status "$S"` shows `process.cleanup`, and `via close "$S"
  --handle-file "$RUN/root.handle" --json` (safe on a closed session)
  returns its own stored close result with `leftovers`; check for leftover
  processes before you reuse its workspace. If `uncertain_incomplete` is
  true or `uncertain_total` exceeds the list's length, the list is partial:
  check every child of `via list --root "$ROOT"` (closed and superseded
  ones included) the same way. Keep the workspace and `$RUN` of any child
  not proved stopped.
- `mailbox.pending` above 0 means unrecorded notices: the closed root's
  mailbox stays readable; run a final mailbox pass and acknowledge.
- A retry with the same `--op-key` returns the same result; closing a
  closed root returns its stored result. If the daemon stopped mid-close,
  its next start finishes it (`recovered: true`).

Before you reuse or remove a workspace, a finished turn does not prove that
every process the agent started has stopped: check the envelope's
`cancel.cleanup` and `leftovers`, and the close's `cleanup`. Do not
delete `$RUN`. It holds the run's handles; tell the user, who deletes it
when satisfied.

### Report the worktrees, then stop

Never remove, move or prune a worktree, and never delete a branch. Each
automated way of doing it could lose commits or files, so removal is the
user's own act. After the tree close above, if the run made worktrees,
record each writer's close result and run the read-only report. A run
without writers has no `$RUN/worktree.env` and skips this:

```bash
if [ -e "$RUN/worktree.env" ]; then
  . "$RUN/worktree.sh" || exit 1
  tasks=$(wt_tasks) || exit 1    # the run's writer tasks, from its inventory
  for TASK in $tasks; do
    S=$(jq -er .session_id "$RUN/$TASK.spawn.json") || continue
    via close "$S" --handle-file "$RUN/root.handle" --json > "$RUN/$TASK.close.tmp" \
      && mv "$RUN/$TASK.close.tmp" "$RUN/$TASK.close.json"   # a closed session returns its stored result
  done
  wt_report
fi
```

For each recorded task, `wt_report` shows:
- its path and branch, or a `MISMATCH` if the task was never marked made
  or its branch or worktree is gone;
- whether its actual HEAD is merged into the target;
- whether the session closed `quiescent`;
- whether any of this user's processes has its working directory or an
  open file inside (read from `/proc`; `unknown` where it cannot be read);
- counts of tracked changes, untracked files and ignored files;
- index entries whose changes status hides (assume-unchanged,
  skip-worktree) and populated submodules;
- whether it is locked.

For a worktree that is merged, quiescent, with no process inside, no
tracked changes or untracked files, no hidden entries or populated
submodules, and unlocked, it prints the commands as one `&&` chain
between `copy from here` and `to here` marker lines. Only commands, with
every value quoted, are inside the markers; notes and reasons are outside. It
first rechecks the reported commit, the checked-out branch, the git
directory and its `gitdir` backlink, and the merge. Then it runs
`git -C <repo> -c status.showUntrackedFiles=all worktree remove <path>`;
the setting keeps git's refusal on untracked files, and there is never a
`--force`. It ends with `git branch -d` only when the branch is merged into
what that command checks against (its upstream, else the repository's
HEAD), and otherwise prints a note; never `-D`. For any other worktree it says
why no commands are offered.

The report makes no direct writes: its `git status` and `git ls-files`
run with `--no-optional-locks` and `core.fsmonitor=false`. What it invokes
may still have side effects: git may run configured clean or process
filters (git-lfs, for example) to compare file content, and `via status`
may start the VIA daemon. If the `/proc` scan fails, it reports processes
as unknown and offers no commands; an entry that vanishes during the scan
is not a failure.

Show the whole output to the user and stop. The commands are for the user
to run, if they choose, after saving what they want to keep:
- Removal deletes ignored files such as reports and build output.
- The commands reflect the moment of the report. A change between the
  chain's own recheck and the removal is not caught; if a worktree
  changes, rerun `wt_report` first.

Never run them yourself.

## Stop and ask the user

Ask before you merge into a shared branch, push, publish or delete work, or
when a worker reports `NEEDS_CONTEXT` on a decision that changes scope or
correctness.
