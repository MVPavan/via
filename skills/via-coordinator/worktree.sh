# Writers' git worktrees for one VIA coordinator run (SKILL.md section 5 and 9).
# Copy into the run directory once, then load it in every shell:
#   RUN=<run directory>; . "$RUN/worktree.sh" || exit 1
# Every function prints "STOP: ..." and returns non-zero on any doubt. Never
# work around a STOP: show it to the user. Nothing here deletes a file except
# its own temporary one, and nothing uses --force or -D: a retired worktree is
# moved, never removed.

[ -n "${RUN:-}" ] && [ -d "$RUN" ] || { echo "STOP: RUN is not the run directory" >&2; return 1; }
RUN_ID=$(basename -- "$RUN")

stop() { echo "STOP: $*" >&2; return 1; }
# The device a path lives on (GNU stat, else BSD stat).
devof() { stat -c %d -- "$1" 2>/dev/null || stat -f %d -- "$1"; }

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
  mkdir -p -- "$RUN/retired" || { stop "cannot create $RUN/retired"; return 1; }
  [ "$(devof "$wts")" = "$(devof "$RUN/retired")" ] \
    || { stop "$wts and $RUN are on different filesystems; wt_retire moves worktrees into $RUN/retired"; return 1; }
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

# Retires a merged writer's worktree by moving it, whole, into
# $RUN/retired/<task>-<time>-XXXX/worktree; nothing is deleted. It needs:
# - wt_check to pass, and the worktree's actual HEAD merged into the target;
# - $RUN/$TASK.close.json showing the task's session closed, quiescent,
#   with a leftovers field that is present and empty;
# - `via status` showing that session closed in this worktree.
# Then it copies the worktree's git metadata beside the move, prunes only
# that worktree's registration, and deletes the branch with -d.
# Returns 2 when git keeps the branch.
wt_retire() {
  local target head session ev st gitdir id box dry
  wt_check "$@" || return 1
  target=$(git -C "$REPO" rev-parse --verify "refs/heads/$TARGET_BRANCH^{commit}") \
    || { stop "no target branch refs/heads/$TARGET_BRANCH"; return 1; }
  head=$(git -C "$WORKTREE" rev-parse --verify "HEAD^{commit}") \
    && git -C "$REPO" merge-base --is-ancestor "$head" "$target" \
    || { stop "HEAD of $WORKTREE is not merged into refs/heads/$TARGET_BRANCH"; return 1; }
  session=$(jq -er .session_id "$RUN/$TASK.spawn.json") || { stop "no spawn receipt for $TASK"; return 1; }
  ev=$(cat -- "$RUN/$TASK.close.json") || { stop "no close evidence $RUN/$TASK.close.json"; return 1; }
  jq -e --arg s "$session" 'type == "object" and has("leftovers")
      and .session_id == $s and .state == "closed" and .cleanup == "quiescent"
      and (.leftovers == null or (.leftovers | type == "object" and .total == 0
           and .incomplete == false and (.processes | length) == 0))' <<<"$ev" >/dev/null \
    || { stop "close evidence does not show $session closed, quiescent, leftovers present and empty"; return 1; }
  st=$(via status "$session" --json) \
    && jq -e --arg w "$WORKTREE" '.state == "closed" and .cwd == $w' <<<"$st" >/dev/null \
    || { stop "via status does not show $session closed in $WORKTREE"; return 1; }
  gitdir=$(git -C "$WORKTREE" rev-parse --absolute-git-dir) || { stop "no git directory for $WORKTREE"; return 1; }
  id=$(basename -- "$gitdir")
  box=$(mktemp -d "$RUN/retired/$TASK-$(date -u +%Y%m%dT%H%M%SZ)-XXXX") \
    || { stop "cannot create a directory in $RUN/retired"; return 1; }
  [ "$(devof "$WORKTREE")" = "$(devof "$box")" ] \
    || { stop "$WORKTREE is on another filesystem than $box: not moved"; return 1; }
  mv -- "$WORKTREE" "$box/worktree" && [ ! -e "$WORKTREE" ] && [ -d "$box/worktree" ] \
    || { stop "move of $WORKTREE to $box/worktree failed: nothing pruned; show the user"; return 1; }
  # Pruning drops this worktree's HEAD and its reflog. A HEAD that moved
  # during the move is checked here, in the moved copy, before anything is dropped.
  head=$(git -C "$box/worktree" rev-parse --verify "HEAD^{commit}") \
    && [ "$(git -C "$box/worktree" symbolic-ref -q HEAD)" = "refs/heads/$BRANCH" ] \
    && git -C "$REPO" merge-base --is-ancestor "$head" "$target" || {
    git -C "$REPO" worktree repair "$box/worktree" >/dev/null 2>&1
    stop "HEAD in $box/worktree changed and is not merged: moved, not pruned (re-linked there); show the user"
    return 1
  }
  cp -pR -- "$gitdir" "$box/git-metadata" \
    && { [ ! -e "$COMMON/logs/refs/heads/$BRANCH" ] || cp -p -- "$COMMON/logs/refs/heads/$BRANCH" "$box/branch.reflog"; } \
    || { git -C "$REPO" worktree repair "$box/worktree" >/dev/null 2>&1
         stop "cannot copy the git metadata into $box: not pruned (re-linked there)"; return 1; }
  # `git worktree prune` acts on every missing worktree: prune only if this one is the only candidate.
  dry=$(git -C "$REPO" worktree prune --dry-run -v 2>&1) \
    && [ "$(printf '%s\n' "$dry" | grep -c .)" = 1 ] && printf '%s\n' "$dry" | grep -q "worktrees/$id:" \
    || { git -C "$REPO" worktree repair "$box/worktree" >/dev/null 2>&1
         stop "git worktree prune would also touch other worktrees: not pruned (re-linked there): $dry"; return 1; }
  git -C "$REPO" worktree prune && [ ! -e "$gitdir" ] \
    && ! git -C "$REPO" worktree list --porcelain | grep -Fqx "worktree $WORKTREE" \
    || { stop "$WORKTREE is still registered after git worktree prune; show the user"; return 1; }
  echo "Retired $WORKTREE to $box (worktree, git-metadata). Nothing was deleted."
  git -C "$REPO" branch -d "$BRANCH" || {
    echo "PARTIAL: $WORKTREE retired; branch $BRANCH kept. git branch -d judges merges against" \
      "the upstream or $REPO's HEAD, not $TARGET_BRANCH. Tell the user; never use -D." >&2
    return 2
  }
}
