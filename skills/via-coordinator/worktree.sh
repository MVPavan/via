# Writers' git worktrees for one VIA coordinator run (SKILL.md section 5 and 9).
# Copy into the run directory once, then load it in every shell:
#   RUN=<run directory>; . "$RUN/worktree.sh" || exit 1
# Every function prints "STOP: ..." and returns non-zero on any doubt. Never
# work around a STOP: show it to the user. Nothing here removes, moves or
# prunes a worktree or deletes a branch: that is the user's own act.

[ -n "${RUN:-}" ] && [ -d "$RUN" ] || { echo "STOP: RUN is not the run directory" >&2; return 1; }
RUN_ID=$(basename -- "$RUN")

stop() { echo "STOP: $*" >&2; return 1; }

# Once per run, serially, before any writer is prepared:
#   wt_setup REPO WORKTREES BASE_REV TARGET_BRANCH
# Pins BASE_REV to one commit and records the inputs in $RUN/worktree.env,
# which every later shell reads. It refuses to run twice.
wt_setup() {
  local repo common wts base_sha tmp rc
  [ "$#" -eq 4 ] || { stop "usage: wt_setup REPO WORKTREES BASE_REV TARGET_BRANCH"; return 1; }
  [ ! -e "$RUN/worktree.env" ] || { stop "already set up: $RUN/worktree.env"; return 1; }
  repo=$(git -C "$1" rev-parse --show-toplevel) || { stop "not a git checkout: $1"; return 1; }
  common=$(git -C "$repo" rev-parse --path-format=absolute --git-common-dir) \
    || { stop "no git directory for $repo"; return 1; }
  wts=$(cd -P -- "$2" && pwd -P) || { stop "no worktrees directory: $2"; return 1; }
  base_sha=$(git -C "$repo" rev-parse --verify "$3^{commit}") || { stop "no base commit: $3"; return 1; }
  git -C "$repo" rev-parse -q --verify "refs/heads/$4^{commit}" >/dev/null \
    || { stop "no target branch: refs/heads/$4"; return 1; }
  tmp=$(mktemp "$RUN/worktree.env.XXXXXX") || { stop "cannot write in $RUN"; return 1; }
  printf 'REPO=%q\nCOMMON=%q\nWORKTREES=%q\nBASE_SHA=%q\nTARGET_BRANCH=%q\n' \
    "$repo" "$common" "$wts" "$base_sha" "$4" > "$tmp" && ln -- "$tmp" "$RUN/worktree.env"
  rc=$?; rm -f -- "$tmp"
  [ "$rc" -eq 0 ] || { stop "could not record $RUN/worktree.env"; return 1; }
}

# Internal: loads the run's inputs and sets TASK, WORKTREE and BRANCH.
wt_task() {
  [ -r "$RUN/worktree.env" ] || { stop "run wt_setup first"; return 1; }
  . "$RUN/worktree.env" || { stop "cannot read $RUN/worktree.env"; return 1; }
  [ -n "${REPO:-}" ] && [ -n "${COMMON:-}" ] && [ -n "${WORKTREES:-}" ] \
    && [ -n "${BASE_SHA:-}" ] && [ -n "${TARGET_BRANCH:-}" ] \
    || { stop "$RUN/worktree.env is incomplete"; return 1; }
  [ "$#" -eq 1 ] || { stop "expected one task name, got $# arguments"; return 1; }
  case "${1:-}" in
    '' | [.-]* | *[!A-Za-z0-9._-]*) stop "bad task name: '${1:-}'"; return 1 ;;
  esac
  TASK=$1; WORKTREE="$WORKTREES/$TASK"; BRANCH="wt/$RUN_ID-$TASK"
  git check-ref-format "refs/heads/$BRANCH" || { stop "bad branch name: $BRANCH"; return 1; }
}

# Non-creating check: $WORKTREE is exactly the top of a linked worktree of
# REPO, is not locked, and has refs/heads/$BRANCH checked out.
wt_check() {
  local top gitdir
  wt_task "$@" || return 1
  [ -d "$WORKTREE" ] || { stop "no worktree at $WORKTREE"; return 1; }
  top=$(git -C "$WORKTREE" rev-parse --show-toplevel) \
    && top=$(cd -P -- "$top" && pwd -P) && [ "$top" = "$WORKTREE" ] \
    && gitdir=$(git -C "$WORKTREE" rev-parse --absolute-git-dir) && [ "$gitdir" != "$COMMON" ] \
    && [ "$(git -C "$WORKTREE" rev-parse --path-format=absolute --git-common-dir)" = "$COMMON" ] \
    && [ ! -e "$gitdir/locked" ] \
    && [ "$(git -C "$WORKTREE" symbolic-ref -q HEAD)" = "refs/heads/$BRANCH" ] \
    || { stop "$WORKTREE is not this task's worktree (top, repository, lock or branch)"; return 1; }
}

# Per writer, one at a time: creates the worktree from BASE_SHA, or accepts
# the existing one if wt_check passes and it is built from BASE_SHA.
wt_make() {
  wt_task "$@" || return 1
  if [ ! -e "$WORKTREE" ]; then
    if git -C "$REPO" rev-parse -q --verify "refs/heads/$BRANCH" >/dev/null; then
      stop "branch $BRANCH exists without its worktree: ask the user"; return 1
    fi
    git -C "$REPO" worktree add -b "$BRANCH" "$WORKTREE" "$BASE_SHA" \
      || { stop "worktree add failed: show $WORKTREE and $BRANCH to the user"; return 1; }
  fi
  wt_check "$@" || return 1
  git -C "$REPO" merge-base --is-ancestor "$BASE_SHA" "refs/heads/$BRANCH" \
    || { stop "$BRANCH is not built from $BASE_SHA"; return 1; }
}

# The run's writer tasks: one per branch wt/$RUN_ID-<task> that wt_make created.
wt_tasks() {
  [ -r "$RUN/worktree.env" ] || { stop "run wt_setup first"; return 1; }
  # A subshell, so pipefail exposes a for-each-ref failure without
  # changing the caller's shell options.
  ( set -o pipefail; . "$RUN/worktree.env" || exit 1
    git -C "$REPO" for-each-ref --format='%(refname)' "refs/heads/wt/$RUN_ID-*" \
      | sed "s#^refs/heads/wt/$RUN_ID-##" ) || { stop "cannot list the run's branches"; return 1; }
}

# Internal, read-only: whether the task's close evidence shows its session
# closed and quiescent, with leftovers present and empty, in this worktree.
# Sets WHY when it does not.
wt_closed_ok() {
  local session ev st
  session=$(jq -er .session_id "$RUN/$TASK.spawn.json" 2>/dev/null) || { WHY="no spawn receipt"; return 1; }
  ev=$(cat -- "$RUN/$TASK.close.json" 2>/dev/null) || { WHY="no close evidence ($TASK.close.json)"; return 1; }
  jq -e --arg s "$session" 'type == "object" and has("leftovers")
      and .session_id == $s and .state == "closed" and .cleanup == "quiescent"
      and (.leftovers == null or (.leftovers | type == "object" and .total == 0
           and .incomplete == false and (.processes | length) == 0))' <<<"$ev" >/dev/null 2>&1 \
    || { WHY="close evidence does not show $session closed, quiescent, leftovers present and empty"; return 1; }
  st=$(via status "$session" --json 2>/dev/null) \
    && jq -e --arg w "$WORKTREE" '.state == "closed" and .cwd == $w' <<<"$st" >/dev/null 2>&1 \
    || { WHY="via status does not show $session closed in this worktree"; return 1; }
}

# Read-only report on every worktree the run created. It changes nothing:
# git status runs with --no-optional-locks (the index is not refreshed)
# and core.fsmonitor=false (no FSMonitor hook or daemon). The other git
# calls here (rev-parse, symbolic-ref, merge-base, for-each-ref,
# check-ref-format) run no hooks and no FSMonitor. For a worktree that is
# merged, quiescent, clean apart from ignored files, and unlocked, it
# prints the commands the USER may run.
wt_report() {
  local tasks task target head ref gitdir top tracked untracked ignored failed rec xy skip why ok
  [ "$#" -eq 0 ] || { stop "usage: wt_report"; return 1; }
  wt_task x >/dev/null || return 1
  target=$(git -C "$REPO" rev-parse --verify "refs/heads/$TARGET_BRANCH^{commit}") \
    || { stop "no target branch refs/heads/$TARGET_BRANCH"; return 1; }
  tasks=$(wt_tasks) || return 1
  echo "Worktrees of run $RUN_ID (target refs/heads/$TARGET_BRANCH at $target):"
  [ -n "$tasks" ] || echo "  none"
  for task in $tasks; do
    wt_task "$task" || continue
    why=""; ok=1
    echo; echo "$TASK"; echo "  path:   $WORKTREE"; echo "  branch: $BRANCH"
    top=$(git -C "$WORKTREE" rev-parse --show-toplevel 2>/dev/null) && top=$(cd -P -- "$top" && pwd -P) \
      && [ "$top" = "$WORKTREE" ] \
      && [ "$(git -C "$WORKTREE" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" = "$COMMON" ] \
      && gitdir=$(git -C "$WORKTREE" rev-parse --absolute-git-dir 2>/dev/null) && [ "$gitdir" != "$COMMON" ] || {
      echo "  worktree: not found at this path (branch only)"
      echo "  commands: none offered: no worktree of this repository at $WORKTREE"
      continue
    }
    ref=$(git -C "$WORKTREE" symbolic-ref -q HEAD) || ref="(detached)"
    head=$(git -C "$WORKTREE" rev-parse --verify -q "HEAD^{commit}") || head=""
    if [ -n "$head" ] && git -C "$REPO" merge-base --is-ancestor "$head" "$target"; then
      echo "  head:   $ref at $head, merged into $TARGET_BRANCH"
    else
      echo "  head:   $ref at ${head:-?}, NOT merged into $TARGET_BRANCH"; ok=0; why="$why; HEAD not merged"
    fi
    [ "$ref" = "refs/heads/$BRANCH" ] || { ok=0; why="$why; not on $BRANCH"; }
    if wt_closed_ok; then echo "  close:  quiescent, no leftovers"
    else echo "  close:  $WHY"; ok=0; why="$why; $WHY"; fi
    tracked=0; untracked=0; ignored=0; failed=0; skip=0
    while IFS= read -r -d '' rec; do
      if [ "$skip" = 1 ]; then skip=0; continue; fi
      xy=${rec:0:2}
      case "$xy" in
        '??') untracked=$((untracked + 1)) ;;
        '!!') ignored=$((ignored + 1)) ;;
        '%%') failed=1 ;;
        R? | C? | ?R | ?C) tracked=$((tracked + 1)); skip=1 ;;
        *) tracked=$((tracked + 1)) ;;
      esac
    done < <(git --no-optional-locks -C "$WORKTREE" -c core.fsmonitor=false -c status.showUntrackedFiles=all status \
               --porcelain -z --untracked-files=all --ignored=traditional 2>/dev/null || printf '%%%%\0')
    if [ "$failed" = 1 ]; then
      echo "  files:  unknown (git status failed)"; ok=0; why="$why; git status failed"
    else
      echo "  files:  $tracked tracked changes, $untracked untracked, $ignored ignored"
      [ "$tracked" -eq 0 ] && [ "$untracked" -eq 0 ] \
        || { ok=0; why="$why; uncommitted or untracked files (remove would refuse)"; }
    fi
    if [ -e "$gitdir/locked" ]; then
      echo "  locked: yes ($(head -c 200 -- "$gitdir/locked" 2>/dev/null))"; ok=0; why="$why; locked"
    else echo "  locked: no"; fi
    if [ "$ok" = 1 ]; then
      echo "  commands for the user to run, if they choose (never the coordinator):"
      printf '    git -C %q -c status.showUntrackedFiles=all worktree remove %q\n' "$REPO" "$WORKTREE"
      printf '    git -C %q branch -d %q\n' "$REPO" "$BRANCH"
    else
      echo "  commands: none offered:${why#;}"
    fi
  done
  echo
  echo "Warning: removing a worktree deletes its ignored files too (reports, build output); save what you want to keep first."
  echo "The commands reflect this report only: git worktree remove does not recheck that HEAD is merged. If a worktree's HEAD changes, rerun wt_report first."
}
