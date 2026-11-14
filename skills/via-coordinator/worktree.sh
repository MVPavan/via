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
  # $(...) strips trailing newlines, so a path ending in one could turn into
  # a different path. Each capture ends in a sentinel x; git and pwd -P add
  # exactly one newline, which is removed after it.
  repo=$(git -C "$1" rev-parse --show-toplevel && printf x) || { stop "not a git checkout: $1"; return 1; }
  repo=${repo%x}; repo=${repo%$'\n'}
  common=$(git -C "$repo" rev-parse --path-format=absolute --git-common-dir && printf x) \
    || { stop "no git directory for $repo"; return 1; }
  common=${common%x}; common=${common%$'\n'}
  wts=$(cd -P -- "$2" && pwd -P && printf x) || { stop "no worktrees directory: $2"; return 1; }
  wts=${wts%x}; wts=${wts%$'\n'}
  case "$1$2$repo$common$wts" in
    *[[:cntrl:]]*) stop "a repository or worktrees path contains a control character (a newline?)"; return 1 ;;
  esac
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

# Internal: $WORKTREE is exactly the top of a linked worktree of REPO, its
# git directory is under $COMMON/worktrees/, and that directory's gitdir
# file points back at $WORKTREE/.git. Sets GITDIR, and BACKLINK to that
# file's content.
wt_ident() {
  local top back
  top=$(git -C "$WORKTREE" rev-parse --show-toplevel 2>/dev/null) \
    && top=$(cd -P -- "$top" && pwd -P) && [ "$top" = "$WORKTREE" ] \
    && [ "$(git -C "$WORKTREE" rev-parse --path-format=absolute --git-common-dir 2>/dev/null)" = "$COMMON" ] \
    && GITDIR=$(git -C "$WORKTREE" rev-parse --absolute-git-dir 2>/dev/null) \
    && [ "${GITDIR%/*}" = "$COMMON/worktrees" ] \
    && BACKLINK=$(cat -- "$GITDIR/gitdir" 2>/dev/null) && [ "${BACKLINK##*/}" = .git ] \
    && back=$(cd -P -- "$GITDIR" && cd -P -- "${BACKLINK%/*}" && pwd -P) && [ "$back" = "$WORKTREE" ]
}

# Non-creating check: wt_ident holds, the worktree is not locked, and it
# has refs/heads/$BRANCH checked out.
wt_check() {
  wt_task "$@" || return 1
  [ -d "$WORKTREE" ] || { stop "no worktree at $WORKTREE"; return 1; }
  wt_ident && [ ! -e "$GITDIR/locked" ] \
    && [ "$(git -C "$WORKTREE" symbolic-ref -q HEAD)" = "refs/heads/$BRANCH" ] \
    || { stop "$WORKTREE is not this task's worktree (top, repository, git's records, lock or branch)"; return 1; }
}

# Per writer, one at a time. The run's inventory is one file per task,
# $RUN/<task>.worktree: "started" is written before git worktree add and
# "made" once the worktree checks out. A rerun accepts only a "made" task
# that still passes wt_check; a "started" one STOPs.
wt_make() {
  local rec tmp rc
  wt_task "$@" || return 1
  rec="$RUN/$TASK.worktree"
  if [ -e "$rec" ]; then
    [ "$(cat -- "$rec" 2>/dev/null)" = made ] \
      || { stop "$TASK was recorded but never confirmed: show $WORKTREE and $BRANCH to the user"; return 1; }
  else
    [ ! -e "$WORKTREE" ] && [ ! -L "$WORKTREE" ] \
      || { stop "$WORKTREE exists but this run did not make it: ask the user"; return 1; }
    if git -C "$REPO" rev-parse -q --verify "refs/heads/$BRANCH" >/dev/null; then
      stop "branch $BRANCH exists but this run did not make it: ask the user"; return 1
    fi
    tmp=$(mktemp "$rec.XXXXXX") || { stop "cannot write in $RUN"; return 1; }
    echo started > "$tmp" && ln -- "$tmp" "$rec"
    rc=$?; rm -f -- "$tmp"
    [ "$rc" -eq 0 ] || { stop "could not record $rec"; return 1; }
    git -C "$REPO" worktree add -b "$BRANCH" "$WORKTREE" "$BASE_SHA" \
      || { stop "worktree add failed: show $WORKTREE and $BRANCH to the user"; return 1; }
  fi
  wt_check "$TASK" || return 1
  git -C "$REPO" merge-base --is-ancestor "$BASE_SHA" "refs/heads/$BRANCH" \
    || { stop "$BRANCH is not built from $BASE_SHA"; return 1; }
  [ "$(cat -- "$rec")" = made ] && return 0
  tmp=$(mktemp "$rec.XXXXXX") && echo made > "$tmp" && mv -f -- "$tmp" "$rec" \
    || { rm -f -- "$tmp"; stop "could not mark $rec made"; return 1; }
}

# The run's writer tasks: one per $RUN/<task>.worktree record.
wt_tasks() {
  local f
  [ -r "$RUN/worktree.env" ] || { stop "run wt_setup first"; return 1; }
  [ -r "$RUN" ] && [ -x "$RUN" ] || { stop "cannot list $RUN"; return 1; }
  for f in "$RUN"/*.worktree; do
    [ -f "$f" ] || continue
    f=${f##*/}; printf '%s\n' "${f%.worktree}"
  done
}

# Internal, read-only: whether the task's close evidence shows its session
# closed and quiescent in this worktree. Null leftovers prove nothing (C1
# fills them only when the close stopped the server); wt_report checks
# processes directly. Sets WHY when it does not.
wt_closed_ok() {
  local session ev st
  session=$(jq -er .session_id "$RUN/$TASK.spawn.json" 2>/dev/null) || { WHY="no spawn receipt"; return 1; }
  ev=$(cat -- "$RUN/$TASK.close.json" 2>/dev/null) || { WHY="no close evidence ($TASK.close.json)"; return 1; }
  jq -e --arg s "$session" 'type == "object" and has("leftovers")
      and .session_id == $s and .state == "closed" and .cleanup == "quiescent"
      and (.leftovers == null or (.leftovers | type == "object" and .total == 0
           and .incomplete == false and (.processes | length) == 0))' <<<"$ev" >/dev/null 2>&1 \
    || { WHY="close evidence does not show $session closed and quiescent, without leftovers"; return 1; }
  st=$(via status "$session" --json 2>/dev/null) \
    && jq -e --arg w "$WORKTREE" '.state == "closed" and .cwd == $w' <<<"$st" >/dev/null 2>&1 \
    || { WHY="via status does not show $session closed in this worktree"; return 1; }
}

# Internal: one scan of /proc for the working directory and open files of
# this user's processes. Sets PROC_OK (0 when it cannot scan: not Linux, or
# /proc unreadable), PROC_LINKS ("/proc/<pid>/...<TAB>target" entries) and
# PROC_UNREAD (this user's processes whose entries are unreadable, such as
# systemd --user). Not seen: other users' and non-dumpable processes, and
# processes outside this system (another container, a Windows editor in WSL).
wt_scan_procs() {
  local p rc try st self=0 pids=()
  PROC_OK=0; PROC_LINKS=(); PROC_UNREAD=""
  [ "$(uname -s 2>/dev/null)" = Linux ] && readlink /proc/self/cwd >/dev/null 2>&1 || return 0
  for p in /proc/[0-9]*; do
    [ -O "$p" ] || continue
    if readlink -- "$p/cwd" >/dev/null 2>&1; then pids+=("$p")
    elif [ -e "$p" ]; then PROC_UNREAD="$PROC_UNREAD $(cat -- "$p/comm" 2>/dev/null || echo '?')(${p#/proc/})"
    fi
  done
  # Each live process must be read once without a find error, in up to three
  # tries (an fd may close mid-read). An error is accepted only for a process
  # that has exited or is a zombie, which has no working directory and no
  # open files. Anything else, or a scan that did not see this shell's own
  # working directory, leaves PROC_OK=0. Records are NUL-framed, so any file
  # name parses exactly.
  for p in "${pids[@]}"; do
    for try in 1 2 3; do
      rc=0
      mapfile -d '' -O "${#PROC_LINKS[@]}" PROC_LINKS \
        < <(LC_ALL=C find "$p/cwd" "$p/fd" -maxdepth 1 -type l -printf '%p\t%l\0' 2>/dev/null)
      wait "$!" || rc=$?
      [ "$rc" -eq 0 ] && break
      st=$(cat -- "$p/stat" 2>/dev/null) || { rc=0; break; }
      case "${st##*) }" in [ZX]*) rc=0; break ;; esac
    done
    [ "$rc" -eq 0 ] || return 0
  done
  for p in "${PROC_LINKS[@]}"; do [ "${p%%$'\t'*}" = "/proc/$$/cwd" ] && self=1; done
  [ "$self" = 1 ] || return 0
  PROC_OK=1
}

# Internal: sets PROCS to " name(pid)..." for scanned processes whose
# working directory or an open file is $WORKTREE or under it.
wt_procs_in() {
  local e pid seen=" "
  PROCS=""
  for e in "${PROC_LINKS[@]}"; do
    case "${e#*$'\t'}" in
      "$WORKTREE" | "$WORKTREE"/*)
        pid=${e#/proc/}; pid=${pid%%/*}
        case "$seen" in *" $pid "*) continue ;; esac
        seen="$seen$pid "; PROCS="$PROCS $(cat -- "/proc/$pid/comm" 2>/dev/null || echo '?')($pid)" ;;
    esac
  done
}

# Read-only report on every worktree the run recorded. It makes no direct
# writes: git status and ls-files run with --no-optional-locks (the index is
# not refreshed) and core.fsmonitor=false (no FSMonitor hook or daemon), and
# no git call here runs a hook. What it invokes may still have side effects:
# git may run configured clean or process filters (git-lfs, for example) to
# compare file content, and via status may start the VIA daemon. For a worktree that is merged,
# quiescent, with no process inside, clean apart from ignored files, with
# no hidden-change flags or populated submodules, and unlocked, it prints
# commands the USER may run.
wt_report() {
  local tasks task target head ref tracked untracked ignored failed rec xy skip why ok
  local state miss hidden subs lsfail against aname del note
  [ "$#" -eq 0 ] || { stop "usage: wt_report"; return 1; }
  wt_task x >/dev/null || return 1
  target=$(git -C "$REPO" rev-parse --verify "refs/heads/$TARGET_BRANCH^{commit}") \
    || { stop "no target branch refs/heads/$TARGET_BRANCH"; return 1; }
  tasks=$(wt_tasks) || return 1
  wt_scan_procs
  echo "Worktrees of run $RUN_ID (target refs/heads/$TARGET_BRANCH at $target):"
  [ -n "$tasks" ] || echo "  none"
  for task in $tasks; do
    wt_task "$task" || continue
    why=""; ok=1
    echo; echo "$TASK"; echo "  path:   $WORKTREE"; echo "  branch: $BRANCH"
    state=$(cat -- "$RUN/$TASK.worktree" 2>/dev/null) || state="(unreadable)"
    if [ "$state" != made ]; then
      echo "  record: MISMATCH: recorded as '$state', never confirmed (worktree add did not finish)"
      echo "  commands: none offered: check $WORKTREE and $BRANCH yourself"
      continue
    fi
    miss=""
    git -C "$REPO" rev-parse -q --verify "refs/heads/$BRANCH" >/dev/null || miss="$miss; branch $BRANCH is gone"
    [ -d "$WORKTREE" ] && wt_ident || miss="$miss; no worktree of this repository at this path"
    if [ -n "$miss" ]; then
      echo "  record: MISMATCH: this run made it, but${miss#;}"
      echo "  commands: none offered: check $WORKTREE and $BRANCH yourself"
      continue
    fi
    ref=$(git -C "$WORKTREE" symbolic-ref -q HEAD) || ref="(detached)"
    head=$(git -C "$WORKTREE" rev-parse --verify -q "HEAD^{commit}") || head=""
    if [ -n "$head" ] && git -C "$REPO" merge-base --is-ancestor "$head" "$target"; then
      echo "  head:   $ref at $head, merged into $TARGET_BRANCH"
    else
      echo "  head:   $ref at ${head:-?}, NOT merged into $TARGET_BRANCH"; ok=0; why="$why; HEAD not merged"
    fi
    [ "$ref" = "refs/heads/$BRANCH" ] || { ok=0; why="$why; not on $BRANCH"; }
    if wt_closed_ok; then echo "  close:  closed and quiescent"
    else echo "  close:  $WHY"; ok=0; why="$why; $WHY"; fi
    if [ "$PROC_OK" != 1 ]; then
      echo "  processes: unknown (cannot read /proc)"; ok=0; why="$why; processes unknown"
    else
      wt_procs_in
      if [ -n "$PROCS" ]; then
        echo "  processes: in use by$PROCS"; ok=0; why="$why; processes inside"
      else
        echo "  processes: none of this user's readable processes is inside${PROC_UNREAD:+ (unreadable:$PROC_UNREAD)}"
      fi
    fi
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
    # ls-files -v -s: "<tag> <mode> <sha> <stage><TAB><path>". A lowercase tag
    # is assume-unchanged and S is skip-worktree: status does not show their changes.
    hidden=0; subs=0; lsfail=0
    while IFS= read -r -d '' rec; do
      [ "$rec" = '%fail' ] && { lsfail=1; continue; }
      case "${rec:0:1}" in [a-z] | S) hidden=$((hidden + 1)) ;; esac
      [ "${rec:2:6}" = 160000 ] && [ -e "$WORKTREE/${rec#*$'\t'}/.git" ] && subs=$((subs + 1))
    done < <(git --no-optional-locks -C "$WORKTREE" -c core.fsmonitor=false ls-files -v -s -z 2>/dev/null \
               || printf '%%fail\0')
    if [ "$lsfail" = 1 ]; then
      echo "  index:  unknown (git ls-files failed)"; ok=0; why="$why; git ls-files failed"
    else
      echo "  index:  $hidden assume-unchanged or skip-worktree, $subs populated submodules"
      [ "$hidden" -eq 0 ] || { ok=0; why="$why; assume-unchanged or skip-worktree entries (status hides their changes)"; }
      [ "$subs" -eq 0 ] || { ok=0; why="$why; populated submodules (check and remove them yourself)"; }
    fi
    if [ -e "$GITDIR/locked" ]; then
      echo "  locked: yes ($(head -c 200 -- "$GITDIR/locked" 2>/dev/null))"; ok=0; why="$why; locked"
    else echo "  locked: no"; fi
    if [ "$ok" = 1 ]; then
      # git branch -d checks the branch against its upstream if that ref
      # exists, else the HEAD of $REPO.
      against=$(git -C "$REPO" for-each-ref --format='%(upstream)' "refs/heads/$BRANCH" 2>/dev/null)
      if [ -n "$against" ] && aname="its upstream $against" \
         && against=$(git -C "$REPO" rev-parse -q --verify "$against^{commit}" 2>/dev/null); then
        :
      else
        against=$(git -C "$REPO" rev-parse -q --verify "HEAD^{commit}" 2>/dev/null) || against=""
        aname="HEAD of $REPO ($(git -C "$REPO" symbolic-ref -q --short HEAD 2>/dev/null || echo detached))"
      fi
      del=0
      [ -n "$against" ] && git -C "$REPO" merge-base --is-ancestor "$head" "$against" && del=1
      echo "  commands for the user to run, if they choose (never the coordinator):"
      # Only commands go between the markers, and every value is quoted with
      # %q. One command, as lines joined by &&: recheck the reported commit,
      # branch and admin identity, then remove, then delete the branch.
      echo "  ----- copy from here -----"
      printf '    W=%q R=%q\n' "$WORKTREE" "$REPO"
      printf '    [ "$(git -C "$W" rev-parse HEAD)" = %q ] &&\n' "$head"
      printf '    [ "$(git -C "$W" symbolic-ref -q HEAD)" = %q ] &&\n' "refs/heads/$BRANCH"
      printf '    [ "$(git -C "$W" rev-parse --absolute-git-dir)" = %q ] &&\n' "$GITDIR"
      printf '    [ "$(cat %q)" = %q ] &&\n' "$GITDIR/gitdir" "$BACKLINK"
      printf '    git -C "$R" merge-base --is-ancestor %q %q &&\n' "$head" "refs/heads/$TARGET_BRANCH"
      note=""
      if [ "$del" = 1 ]; then
        printf '    git -C "$R" -c status.showUntrackedFiles=all worktree remove "$W" &&\n'
        printf '    git -C "$R" branch -d %q\n' "$BRANCH"
      else
        printf '    git -C "$R" -c status.showUntrackedFiles=all worktree remove "$W"\n'
        note="  note: no branch command: git branch -d checks $BRANCH against $aname, which does not contain it; keep the branch, or merge it there first"
      fi
      echo "  ----- to here -----"
      [ -z "$note" ] || echo "$note"
    else
      echo "  commands: none offered:${why#;}"
    fi
  done
  echo
  echo "Warning: removing a worktree deletes its ignored files too (reports, build output); save what you want to keep first."
  echo "The commands reflect this report only. They recheck the reported commit, branch, git directory and merge before removing, but a change between that check and the removal is not caught."
}
