# Writers' git worktrees for one VIA coordinator run (SKILL.md section 5 and 9).
# Copy into the run directory once, then load it in every shell:
#   RUN=<run directory>; . "$RUN/worktree.sh" || exit 1
# Every function prints "STOP: ..." and returns non-zero on any doubt. Never
# work around a STOP: show it to the user. Nothing here uses --force or -D.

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

# Internal: the evidence removal depends on, as a header. HEAD is merged
# into the target, and the writer's session is closed quiescent in this
# worktree ($RUN/$TASK.spawn.json and $RUN/$TASK.close.json).
wt_evidence() {
  local head target session st
  wt_check "$@" || return 1
  head=$(git -C "$WORKTREE" rev-parse --verify "HEAD^{commit}") \
    && target=$(git -C "$REPO" rev-parse --verify "refs/heads/$TARGET_BRANCH^{commit}") \
    && git -C "$REPO" merge-base --is-ancestor "$head" "$target" \
    || { stop "HEAD of $WORKTREE is not merged into refs/heads/$TARGET_BRANCH"; return 1; }
  session=$(jq -er .session_id "$RUN/$TASK.spawn.json") || { stop "no spawn receipt for $TASK"; return 1; }
  jq -e --arg s "$session" '.session_id == $s and .state == "closed" and .cleanup == "quiescent"
      and (.leftovers == null or (.leftovers.total == 0 and .leftovers.incomplete == false))' \
      "$RUN/$TASK.close.json" >/dev/null \
    || { stop "$RUN/$TASK.close.json does not show $session closed, quiescent, no leftovers"; return 1; }
  st=$(via status "$session" --json) \
    && jq -e --arg w "$WORKTREE" '.state == "closed" and .cwd == $w' >/dev/null <<<"$st" \
    || { stop "via status does not show $session closed in $WORKTREE"; return 1; }
  printf 'head %s\ntarget_branch %s\nsession %s\nclose %s\n' "$head" "$TARGET_BRANCH" "$session" \
    "$(sha256sum < "$RUN/$TASK.close.json" | cut -d' ' -f1)"
}

# Internal: evidence, then every modified, untracked and ignored path,
# including files inside ignored directories (NUL-separated).
wt_snapshot() {
  wt_evidence "$@" || return 1
  git -C "$WORKTREE" -c status.showUntrackedFiles=all status --porcelain=v1 -z \
    --untracked-files=all --ignored=traditional || { stop "git status failed in $WORKTREE"; return 1; }
}

# Saves $RUN/$TASK.inventory and prints a summary to show the user. A new
# inventory cancels any earlier approval.
wt_inventory() {
  local tmp
  wt_task "$@" || return 1
  tmp=$(mktemp "$RUN/$TASK.inventory.XXXXXX") || { stop "cannot write in $RUN"; return 1; }
  if ! wt_snapshot "$@" > "$tmp"; then rm -f -- "$tmp"; return 1; fi
  rm -f -- "$RUN/$TASK.approved"
  mv -f -- "$tmp" "$RUN/$TASK.inventory" || { rm -f -- "$tmp"; stop "cannot save the inventory"; return 1; }
  echo "Inventory of $WORKTREE, saved as $RUN/$TASK.inventory (count per top-level path):"
  ( set -o pipefail
    tail -n +5 -- "$RUN/$TASK.inventory" | tr '\0' '\n' | cut -c4- | cut -d/ -f1 | sort | uniq -c
  ) || { stop "cannot summarise the inventory"; return 1; }
}

# Run only after the user approved the saved inventory: records its digest.
wt_approve() {
  local digest
  wt_task "$@" || return 1
  [ -s "$RUN/$TASK.inventory" ] || { stop "no inventory for $TASK"; return 1; }
  digest=$(sha256sum < "$RUN/$TASK.inventory") || { stop "cannot hash the inventory"; return 1; }
  printf '%s\n' "${digest%% *}" > "$RUN/$TASK.approved" || { stop "cannot record the approval"; return 1; }
}

# Removes the worktree only if a fresh snapshot equals the approved
# inventory, then deletes the branch with -d. Returns 2 when the worktree
# is gone but git kept the branch.
wt_remove() {
  local approved digest tmp
  wt_task "$@" || return 1
  approved=$(cat -- "$RUN/$TASK.approved" 2>/dev/null) && [ -n "$approved" ] \
    && digest=$(sha256sum < "$RUN/$TASK.inventory") && [ "${digest%% *}" = "$approved" ] \
    || { stop "no approval for the saved inventory: run wt_inventory and ask the user"; return 1; }
  tmp=$(mktemp "$RUN/$TASK.recheck.XXXXXX") || { stop "cannot write in $RUN"; return 1; }
  if ! wt_snapshot "$@" > "$tmp" || ! cmp -s -- "$tmp" "$RUN/$TASK.inventory"; then
    rm -f -- "$tmp"
    stop "$WORKTREE or its evidence changed since the approved inventory: run wt_inventory and ask again"
    return 1
  fi
  rm -f -- "$tmp" "$RUN/$TASK.approved"
  git -C "$REPO" -c status.showUntrackedFiles=all worktree remove "$WORKTREE" \
    || { stop "git refused to remove $WORKTREE: show the user"; return 1; }
  git -C "$REPO" branch -d "$BRANCH" || {
    echo "PARTIAL: $WORKTREE removed; branch $BRANCH kept. git branch -d judges merges against" \
      "the upstream or $REPO's HEAD, not $TARGET_BRANCH. Tell the user; never use -D." >&2
    return 2
  }
}
