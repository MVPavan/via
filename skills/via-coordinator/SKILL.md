---
name: via-coordinator
description: Use when you coordinate other coding agents through the `via` CLI — delegating bounded tasks to workers or reviewers on Claude Code, Codex, OpenCode or Pi, running them in parallel, and verifying their results. Skip it for work small enough to do yourself, and when the user wants a different delegation tool.
---

# Coordinating agents with VIA

You are the coordinator. Workers run as VIA sessions; you own the plan, the
task table, integration and final verification. A worker's report is a claim
until you check it.

## 1. Decide what to delegate

Delegate bounded, independent tasks: a bug with a clear acceptance check, a
read-only review, a research slice. Keep small or tightly coupled work
yourself. Every worker that writes files gets its own git worktree and
branch, even when two tasks touch the same files; you merge their diffs
afterwards. Read-only workers can share one checkout.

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

## 3. Private run directory and task table

Receipts and handles are secrets. Keep them in a private directory outside
any checkout, never in a path Git can commit:

```bash
BASE="${XDG_STATE_HOME:-$HOME/.local/state}/via-runs"
mkdir -p "$BASE"
RUN=$(mktemp -d "$BASE/run-XXXXXXXX")   # created new and private (0700)
RUN_ID=$(basename "$RUN")               # unique; part of every spawn key
```

After a restart, set `RUN` and `RUN_ID` back to the existing directory
instead of creating a new one.

Keep a task table in `$RUN` with **one row per session**: task, harness,
model, effort, cwd, session, current turn address, spawn key, last resume op
key and round, state, outcome. A task that gets a replacement session gets a
new row; mark the old row superseded and close that session (section 9).
**Write the row as soon as a spawn or resume is accepted**, and again when
the turn ends. After a restart or context loss you can then recover every
running turn and retry any call with its original key.

## 4. The worker brief

A worker does not get your conversation, only its brief and its working
directory. Its harness may still load its own configuration (instruction
files, hooks, skills, MCP servers). If a receipt or envelope warns
`config_switch_unverified`, that configuration may apply and may conflict
with your brief.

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
  follow-up Claude would run for a background command never happens. Processes
  that command started may survive as leftovers.

## 5. Launch

Inputs: `TASK` (a short name), `MODEL` (from `via models`), `WORKTREE` (the
worker's checkout) and `BRIEF` (the brief file). Create the handle once, and
never overwrite it, so a retried spawn can reuse it:

```bash
TASK=fix-login WORKTREE=/path/to/worktree BRIEF=/path/to/brief.md
KEY="$RUN_ID-$TASK"            # spawn key: at most 64 characters, so TASK at most 50
umask 077
[ -e "$RUN/$TASK.handle" ] || \
  printf 'h_%s\n' "$(head -c 32 /dev/urandom | base64 -w0 | tr '+/' '-_' | tr -d '=')" \
  > "$RUN/$TASK.handle"

via spawn --harness codex --model "$MODEL" --bound workspace_write \
  --cwd "$WORKTREE" --label "$TASK" --prompt-file "$BRIEF" \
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
- **Retry a spawn only with the same key, the same handle file and identical
  parameters.** It then returns the original receipt instead of starting a
  second agent. Any change is refused as `idempotency_conflict`. A new
  logical spawn, such as a replacement session, needs a new task name and so
  a new key and handle.
- `resume`, `cancel` and `close` need the handle: pass
  `--handle-file "$RUN/$TASK.handle"`. Never put a handle on a command line.
- Size `--wall-ms` and `--idle-ms` to the task. The defaults are 1 h wall
  and 10 min idle; implementation tasks often need more.
- By default the daemon runs at most 8 vendor processes at once. A Codex or
  OpenCode server counts once, however many sessions it serves; each Claude or
  Pi turn counts once. Spawns past the limit wait for a slot.

## 6. Wait without polling

```bash
rc=0
via wait "$TURN" --timeout-ms 3600000 --json > "$RUN/$TASK.result.json" || rc=$?
```

Then act on `rc`:
- **0:** the turn completed. **3:** it ended `failed`,
  `cancelled` or `unknown`. In both cases the envelope is on stdout; read it.
- **2:** a request error, as JSON on stderr; stdout is empty. On
  `wait_timeout` the turn is still running: run the same `wait` again. Never
  resubmit the work.
- **4:** the daemon is unreachable; its startup error is in the
  message.

Run each `wait` in a background shell if your host notifies you when it ends;
otherwise wait on one turn at a time. `via status "$SESSION"` shows progress.

## 7. Read the envelope

| `state` | What to do |
|---|---|
| `completed` | Read `final_text`. Over 256 KiB it is in the file named by `final_text_file`; if that says `truncated: true`, the answer is incomplete, so ask the worker for the missing part. Then verify (section 8). |
| `failed` | See the failure table below. |
| `cancelled` | Check `cancel.cleanup` and `leftovers` (section 9). |
| `unknown` | VIA could not tell how the turn ended, e.g. after a daemon restart. **Do not resend blindly:** the work may have happened. Inspect the workspace and the evidence first (below). Re-read the result later; `revision` > 0 means VIA revised it. |

| `failure.class` | Action |
|---|---|
| `deadline_wall`, `deadline_idle` | Check `cancel.cleanup` and the workspace, then resume with more time. |
| `auth`, `rate_limit` | Fix the login, or wait for the limit to reset, before another turn. |
| `budget_exceeded` | Read `failure.vendor_code` and `failure.message`: an account quota needs the account fixed, while a turn or session budget (such as a step limit) needs a smaller task or a larger budget. |
| `submit_failed` | The vendor never accepted this prompt. Read `failure.message`, `failure.vendor_code` and `failure.data` (it can be absent). `data.reason` names the cause: a request problem such as `invalid_param` (with `field`), an infrastructure one such as `handshake_refused` or `launch_failed`, a settings mismatch, or an earlier turn whose cleanup was not proven. In the last case check for leftover processes before retrying. |
| `context_exceeded` | The conversation is full. Start a replacement session with a condensed brief. |
| `resume_mismatch` | The vendor returned a different or fresh session. Start a replacement session. |
| `structured_output_invalid` | Read `failure.data.reason`: `invalid` means the answer did not match `--output-schema` (resume and ask again, or relax the schema); `validation_limit` means VIA could not finish checking it. |
| `daemon_restart`, `store` | Check `via daemon status` (`health`, `store_failure`) before anything else. Treat the work like `unknown`. |
| anything else (`overflow`, `protocol`, `process_exited`, `server_lost`, `vendor_error`, …) | Read the evidence (below), check how much of the work exists in the workspace, then decide whether to resume. |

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
2. For a review, spawn a fresh read-only reviewer. Give it the diff and the
   brief, not your conclusion, and ask for every instance of each issue.
3. **Fix rounds resume the same session.** The worker keeps its context:

   ```bash
   ROUND=2                       # increment for each new round; keep it for retries
   FINDINGS=/path/to/findings-round-$ROUND.md
   via resume "$SESSION" --handle-file "$RUN/$TASK.handle" --prompt-file "$FINDINGS" \
     --op-key "round-$ROUND" --json > "$RUN/$TASK.resume-$ROUND.json"
   TURN=$(jq -r .turn "$RUN/$TASK.resume-$ROUND.json")
   ```

   Record `ROUND`, the op key and the new turn address in the task table at
   once. A retry of the same round reuses its key and findings file unchanged;
   a new round gets a new number. Ask the reviewer's session only "fixed?"
   and "any new defects?".
4. Stop when no blocker or important finding remains. Minor findings never
   add a round.
5. Rerun the acceptance checks after the last fix, and the full checks on
   the integrated tree after merging.

`resume` returns once the turn is accepted. A resume sent while a turn runs
is queued behind it (at most 8 per session). It is not mid-turn input; for
that, `via steer` adds text to the running turn on Claude (only while a tool
runs), Codex and Pi, and is `unsupported_verb` on OpenCode.

## 9. Close and clean up

1. Before you reuse or remove a workspace, check the last envelope's
   `cancel.cleanup` and `leftovers`. A finished turn does not prove that
   every process the agent started has stopped.
2. `via close "$SESSION" --handle-file "$RUN/$TASK.handle" --json` each
   session once no further rounds are planned, superseded sessions
   included. Check the reply's `cleanup` and `leftovers` and record them.
   Closing twice is safe.
3. Check every session row in your task table with `via status "$SESSION"`.
   `via list` is paginated, so one page does not prove that all of them are
   closed.
4. Remove merged worktrees and their build output. Delete `$RUN` when the
   run is over.

## Stop and ask the user

Ask before you merge into a shared branch, push, publish or delete work, or
when a worker reports `NEEDS_CONTEXT` on a decision that changes scope or
correctness.
