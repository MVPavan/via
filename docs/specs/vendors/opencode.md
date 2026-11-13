# OpenCode serve adapter contract

Status: **design candidate rev7 for 2.x, 2026-10-06, via-4sw.3** (an
owner-approved cut-down: no mechanisms for unobserved problems; each
hypothetical risk is a named live qualification item, §13). Pinned to
**OpenCode 2.0.22**, SHA-256
`32cf5aa0a69a650e36277e3315d189835ddc79fb9aa1d0aef5025be5af5ad122`, and
**2.2.5**, SHA-256
`8d060e1d2fbb9bb44cf09ae6ed1f3f6a7cff070b5227e2f90970132b23a92050`
(via-w4a, 2026-11-07; §12 records what changed).
Scope: one VIA-owned, private, shared `opencode serve --stdio` for all of
VIA (owner, 2026-10-06), reusing the [Codex packet](codex.md)'s
shared-server machinery by reference. Design plus evidence only. Revision
history is in `scratchpad/execution/opencode2/history.md`.

**Revision rev7 (owner decisions, 2026-10-06, bead via-4sw.3).** The first
release runs **one OpenCode server for all of VIA**: one private namespace,
whose project configuration is always on ("disable nothing"); a request to
turn off a category only the project switch could turn off is `unknown`
with `config_switch_unverified`, never a second server (§4.5). VIA's data
stays private and credential-free; the free anonymous provider is the
default, and a project may configure its own provider, whose secrets VIA
never keeps (§4.3). The user's own OpenCode service, user configuration and
data are never touched. The one-live-server fence holds across daemon
restarts, not as a Store record (§3.2): the server dies with its anchor
(a parent-death signal; one that loses it, a §3.2 limit, is still named
by the server record and fenced), the anchor alone holds a kernel `flock`
on the data root, and a new generation proves its predecessor's server
gone before ARM. The
`"opencode:<namespace>:<generation>"` `owner_server` label is withdrawn
(it did not fit `ServerId`; this supersedes decision C-1 of
`scratchpad/execution/c2-gap/report.md`), and no Store schema change is
needed. Only patches of a checked version's series (2.0.x, and 2.2.x
since via-w4a) run, refused at the handshake otherwise (§12; owner, 2026-10-10, superseding the
checked-only rule). `vendor_args` stays refused (§2.2). Changed:
§§2.2, 2.3, 3, 4.1–4.5, 5, 6, 7.1, 7.3, 8, 9, 10, 11, 12, 13 (OC01, OC02,
OC02b, OC04, OC07, OC09, OC10, OC11, OC12b, L4, L5, L9, L11, L14), 14 and
15. Revisit items after the release are in §14. Critical review round 3
replaced an earlier fence (the server inheriting the lock, qualified by a
lock-retention gate) and a pre-launch version probe; round 4 stated the
threat model and added back a best-effort version check that the fence
does not depend on; §14 records why.

Authority: [C1](../via-api-v1.md), [C2](../adapter-contract.md),
[runtime contracts](../runtime-contracts.md),
[platform contract](../platform-packaging.md),
[goal](../../workstreams/rust-foundation/goal.md) and
[invariants](../../../.repo-context/invariants.md). The C1, C2 and runtime
edits this packet required are integrated into those contracts (section 15).

Labels: **observed** (probe of 2.0.22, 2026-10-04/05), **source** (the
binary's embedded JavaScript), **doc** (the served OpenAPI document),
**proposal**. `E<n>` cites `scratchpad/execution/opencode2/evidence.md`, a
private, ephemeral local evidence packet (not a public fixture dependency).

**Sharing verdict.** The evidence shows no sharing hazard that a recipe
cannot fix. The one cross-session reach found, the code-mode
`opencode_session_move` / `opencode_session_rename` tools, is removed by
session deny rules, proved live (E43). What remains is within the same-user
boundary C1 §2 already excludes (§4.4).

## 1. Pin and evidence boundary

| Item | Value |
|---|---|
| Binary | `opencode` 2.0.22 and 2.2.5, Bun single-file ELF x86-64, SHA-256s above |
| Served OpenAPI | 3.1.0, SHA-256 `540fdf565da27de9df69b6c3864582344e74ac4ffa225c283b289481d215d241` (E7); 2.2.5: `f5c4571bf7e9afc22a440875a746f593f988c4c31bf824f602601c04b20e6c8e` (isolated serve probe, via-w4a) |
| Platform | WSL2, Linux 6.6 x86-64; macOS deferred (§13) |
| Model access | No login; the vendor's no-key free catalog (`apiKey:"public"`); live turns used `opencode/mimo-v2.6-flash-free` (E9) |
| Probes | 20 cases, 36 private servers, each with a private `HOME`, every XDG root under the case directory and a fresh password; all stopped and confirmed absent; the owner's background service was never contacted |

## 2. Transport and launch

### 2.1 `serve --stdio`

`opencode serve --stdio` is **not** an API carried on stdin/stdout (E2). It
starts the loopback HTTP server, hands the URL over as one stdout line
`{"url":"http://127.0.0.1:<port>"}`, and lives until stdin ends (E4). It
reads the server password from `OPENCODE_PASSWORD`, then deletes
`OPENCODE_PASSWORD` and `OPENCODE_SERVER_PASSWORD` from its own environment
before serving (E2); tool children did not see it (E35). Without a password
it generates an unprinted one and every request is 401 (E5). OpenCode's own
`--standalone` client launches exactly `serve --stdio --port 0` with a
generated `OPENCODE_PASSWORD` (E3).

**Choice.** HTTP plus SSE on `127.0.0.1` in `--stdio` mode: stdio carries
only the URL handoff and the lifetime, so VIA chooses no port, needs no
listener scan, and closing stdin is the graceful stop (15–164 ms, E4, E6).
Wire needs bounded HTTP/1.1 and SSE splitting (runtime contracts §4). Plain HTTP mode is
rejected: tools would inherit the password.

### 2.2 Launch and handshake

| Step | Rule | Evidence |
|---|---|---|
| Launch | Host's anchor starts `<resolved program> serve --stdio --hostname 127.0.0.1 --port 0` as a process that dies with its anchor (§3.2; runtime §5, `die_with_anchor`), cwd = the namespace directory (§3.2), environment exactly §4.1, stdin a pipe VIA holds open and never writes, stdout a pipe, stderr drained and counted only, never persisted (§4.3; runtime §4) | E2, E3 |
| URL handoff | The first stdout line, at most 4 KiB, must be a JSON object whose `url` is `http://127.0.0.1:<1–65535>` with no path, credentials or query. Later stdout bytes are read, counted and discarded | E4 |
| Authentication | HTTP Basic `opencode:<password>` to that exact origin only; no proxies, no redirects, no unauthenticated fallback | E5 |
| Identity and version | `GET /api/info` must be 200 JSON with string `version` and integer `pid`; `pid` must equal the vendor child pid in Host's `Spawned` report, which Host passes up as passive data (runtime §5 `AcquiredProcess.vendor_pid`, through Wire to the route); `version` must be a patch of a checked version's series, 2.0.x or 2.2.x (§12), else the server is refused before publication (owner, 2026-10-10) | E5 |
| Credential state | §4.3 | E41 |
| Catalog | `GET /api/model` (no location) repeated 200 ms apart until non-empty, decoded through §4.3's allow-list; cached per server generation with the version for `models`; effort is checked in `run_turn` against a fresh per-location fetch instead (§5) | E10 |
| Events | `GET /api/event` (SSE) opened; `server.connected` received before the server is published | E18 |
| Deadline | 30 s from spawn for all of the above, independent of any turn; a waiting turn's own deadlines end only its wait (Codex §2) | proposal |

No session mutation or prompt is sent before publication.

**Best-effort version check before launch** (coordinator, critical review
round 4; runtime §5 `version_probe`). It protects the private data's
compatibility, not the fence (§3.2), which does not depend on it. While
Host configures the launch, before the lock is taken or the data root is
touched, the anchor runs `<program> --version` through the same exec
entry as the server, so the check dies with its anchor (within §3.2's
limits). It runs in a
separate probe root, `<vendor_state_dir>/opencode/probe/`, with its own
private `HOME`, XDG directories and `TMPDIR`,
`OPENCODE_DISABLE_AUTOUPDATE=1` and no password (`--version` writes a log
and creates XDG directories, E58); stdin `/dev/null`, stdout kept up to
256 bytes, stderr discarded, killed and waited for at 2 s. Exit 0 with a
trimmed output of `opencode v<series>.<digits>` for the series of a
version in `checked` (`opencode v2.0.26` for 2.0.x) admits; exit 0 with any
other output is `handshake_refused`, cached by binary identity and naming
the output, the accepted range and the checked set, with nothing launched. A
non-zero exit, a timeout, output over the cap or a failure to run it is a
transient startup failure, not cached. The handshake's `/api/info.version`
check stays authoritative. An in-place overwrite of the binary, or an
atomic replacement of its path, between this check and the server's exec
can still let a version outside the range start,
during an upgrade race only; that is accepted, because the check guards
data compatibility, not the fence.

**Vendor argument passthrough: refused in the first release (owner,
2026-10-06; C2 §6.3).** Arguments on the server's argv are per server,
and §3.2's fence allows one live server on the one namespace's data root,
so a session with a different list would need a second server on a data
root that already has one. The route therefore refuses any non-empty `vendor_args` in
`plan` and `check_turn`, before any receipt or vendor I/O, as
`InvalidParam { field: "vendor_args" }`: C1 `invalid_params` naming
`vendor_args`, with no kind2, the same refusal the `fake` harness gives.
`vendor_option_conflict` is not used, because it means "sets what the
route owns", and this refuses every list, reserved or not. The session's
results carry no `vendor_passthrough`, since no session of this route has
the arguments.

Revisit after the release, if OpenCode passthrough is wanted (§14 R3).
How to support it is a future architecture choice that needs an owner
decision; one possibility is a separate server, namespace and data root
per distinct list, which the per-data-root lock (§3.2) would fence
unchanged. Reserved flags would then be extracted from the pinned binary, as
the Claude and Codex packets do: `serve --stdio --port --hostname`,
`--service`, `--standalone`, `--cors`, `--mdns*`, help and version, any
flag that selects configuration, profile, project, data directory or log
destination, every operand, and `--`.

**Failure classes.**

- **Transient startup failure**: a version check that failed, timed out
  or overflowed (above), a held data-root lock, a predecessor still
  present or uncertain or a privileged program file (§3.2), spawn error, exit before the URL line, the deadline passing (including an
  empty catalog), a connection or 5xx error, or a `pid` mismatch. The process is retired through Host; the acquiring
  turn fails through C2's server-acquisition failure path; nothing is
  cached.
- **Incompatible handshake**: a version check whose output is outside
  the accepted range (above, nothing launched); a first stdout line that is not JSON, is
  over 4 KiB, or is JSON of the wrong shape or with a non-loopback URL;
  `/api/info` 200 with HTML, non-JSON or missing `version` or `pid`; an
  `/api/info.version` outside the accepted range (§12), even when every other check
  passes; a first SSE event other than `server.connected`; or a required
  endpoint answering 404. These are server-level `handshake_refused` (C2
  §5): nothing is launched (version check) or the server is retired
  through Host before publication, and the acquiring turn is
  `submit_failed` with
  `failure.data.reason:"handshake_refused"`. The refusal is cached under C2
  §5's key: program path and file identity (device, inode, size, mtime,
  ctime) plus the recipe hash, 10 minutes, so a binary replaced at the same
  path retries at once. A refused version's message names the version
  found, the accepted range and the `checked` set. A readback that differs from a value VIA has
  just sent is a session-level refusal with its own key (§5).

### 2.3 Password

VIA generates 256 random bits per server generation, keeps them in daemon
memory and passes them only as `OPENCODE_PASSWORD` in that launch
environment; never in argv, Store, keys, traces, diagnostics or
decode-failure evidence; `Authorization` headers are stripped before any
transport logging. Tests use synthetic secrets and Boolean leak checks.

Under `--stdio` the vendor removes the password from the environment its
children inherit (source E2; observed for the shell tool, E35), so the 1.18
exception (tool children inherit the password) is **withdrawn** (C1
§9). This is not isolation: the server's initial environment
(`/proc/<pid>/environ`) is readable by same-user processes, so a full-bound
tool can recover the password and reach **every session on that shared
server**, which in the first release is every OpenCode session VIA runs
(§3). That sits inside the same-user boundary C1 §2 excludes for
full-bound sessions.

## 3. Shared ownership (A8, P11)

Same as Codex §2 "Shared ownership" for leases, pins, reservations,
publication after the handshake, concurrent equal-key acquisition, one
harness-process slot per live server, idle retirement when the last lease, pin
and reservation are released (stdin close, then S1's hard stop), daemon
stop, and never attaching to a pre-existing vendor server. In the first
release there is one namespace and so **one OpenCode server for all of
VIA** (owner, 2026-10-06): every OpenCode session leases it, whatever its
inherited-configuration request (§4.5), and it holds one harness-process
slot. Differences:

### 3.1 Launch key

```text
namespace   = (provider_profile_id, provider_profile_epoch)
launch_key  = namespace + recipe_hash
recipe_hash = H(domain "via-opencode-serve-v2", adapter_version,
                resolved_program_path, argv, passed environment
                (names and values, excluding OPENCODE_PASSWORD and Host's
                VIA_PROCESS_MARKER; namespace paths written as placeholders),
                generated config digest, server cwd placeholder,
                protocol pin "opencode-api-v2")
```

The first release has exactly one namespace,
`(opencode-free-anonymous-v1, 1)` (§4.1). Project configuration is always
on (§4.5), so it is no longer part of the namespace, and no session setting
selects a namespace. Nothing per session enters `recipe_hash` either
(`vendor_args` is refused, §2.2), so every OpenCode session of a daemon run
has the same launch key. A launch key that differs from the live server's,
should one arise, cannot start a second server: it waits for that server's
retirement under the fence (§3.2).

Not in the key: credentials, binary contents or stats (they key only the
refusal cache), the observed version (reported, not keyed; an upgrade takes
effect at the next launch, Codex parity), the bound, model, effort, agent,
instructions, permission rules and session cwd (all per session, §5),
the session's inherited-configuration request (§4.5), and the password and
port. The bound leaves the key because v2 permission rules
are per session (E7, E15) and the route admits only `full` with
`network:true` (A4). `ServerReport.key` is 16 hex digits of
`H(launch_key)`.

### 3.2 Namespace and its fence

The namespace has one private directory
`<vendor_state_dir>/opencode/<16 hex of H(namespace)>/` (0700, runtime
§6.1) holding `home/`, `config/`, `data/`, `state/`, `cache/`, `runtime/`,
`tmp/`. The vendor database, which also stores any credential (E41), is
`data/opencode/opencode.db` (E2, E38). Every OpenCode session uses it, so
no per-session namespace record is needed. Sessions, messages, settings
and pending inbox items persist in the database across server restarts
(E31, E32, E53). VIA never reads, writes or contacts the user's own
user-level OpenCode configuration, data or service (§4.1; revisit items R1 and R2,
§14).

**One live server, across daemon restarts: the server dies with its
anchor, and the lock is the anchor's alone** (coordinator rule, critical
review round 3, 2026-10-06). The vendor takes no lock: a second server
over the same data root served the same sessions (E32).

**Threat model** (coordinator, critical review round 4). The vendor
binary is the user's installed, non-hostile software, checked or not.
The fence protects against crashes, restarts, upgrades, races and VIA's
own failures. It does not protect against a vendor binary that
deliberately defeats supervision: clearing its parent-death signal,
escaping by `setsid` or daemonizing, or launching another server. Those
are out of scope, listed in the limits below with the descendant-server
boundary.

1. The namespace directory holds `server.lock` (0600, created on first
   use, never unlinked, as `daemon.lock` and `store.lock` are, runtime
   §6.1).
2. While Host configures the launch, before any ARM intent and after the
   best-effort version check (§2.2), the server's anchor opens it
   close-on-exec and takes `flock(LOCK_EX | LOCK_NB)` (runtime §5,
   exclusive launch lock). Only the anchor ever holds it: the descriptor
   stays close-on-exec, so the server and its children never inherit it.
   The anchor never unlocks or closes it; the kernel releases it when the
   anchor exits, however it ends. If the lock is held, the anchor refuses
   the configuration and exits: nothing is launched, and the acquisition
   fails at once through C2's server-acquisition failure path with the
   no-launch evidence (C1 `submit_failed`,
   `failure.data.reason: launch_failed`, with the `launch_failed` warning
   naming the lock step).
3. **Predecessor check.** Holding the lock, the anchor reads the server
   record from `server.lock` and requires the server it names proven gone
   before it accepts the configuration (below).
4. At ARM the anchor starts the server through Host's exec entry, as a
   process that dies with it (runtime §5, `die_with_anchor`; limits
   below). The
   child sets the parent-death signal `SIGKILL` and checks that its parent
   is still the anchor. The anchor, still holding the lock, reads the
   child's start ticks from `/proc/<pid>` (the pid its spawn returned; the
   child is unreaped) and writes the server record (boot ID, PID
   namespace, time namespace, that pid and start ticks) into
   `server.lock` itself. The
   child meanwhile reads `server.lock` by path, read-only and without the
   lock, about every 2 ms, checking its parent again each time, and
   executes OpenCode only once it reads a record with a valid checksum
   that names its own boot ID, PID namespace, time namespace, pid and
   start ticks (read from `/proc/self`). A changed parent, a read error or its 5 s bound
   exits without executing OpenCode. The pid and start ticks carry over
   through exec, so the record names the server. A failed record write
   fails the launch: the anchor kills its unreaped child, and the
   acquisition fails before any handshake.

So the server lives only while its anchor lives, the anchor holds the lock
for its whole life, only the live lock holder writes the record, and no
child executes OpenCode before a record naming it exists. The cases:

- **Anchor dies before writing the record.** Only lock holders write, and
  a successor's record names its own child (another pid, or other start
  ticks), so no record ever names this child: it never executes OpenCode,
  and exits on its parent check or bound if the parent-death signal has
  not already killed it.
- **Anchor dies after writing it.** The record names the child, which
  may execute OpenCode before the signal lands; the successor finds it in
  the record and waits on its pidfd until the whole process has exited
  (below).
- **A successor's record never names an older child**, for the same
  reason: it carries the pid and start ticks of the successor's own child.
- **No late overwrite.** Nothing but a lock holder writes, and an anchor
  writes only while it is alive, so while it holds the lock.

A lock that can be taken means the previous anchor has exited and its
server has been sent `SIGKILL`. One window remains: an exiting anchor's
descriptors close (releasing the lock) a moment before the kernel signals
its children, and the server dies only when that signal is delivered. The
predecessor check closes it.

**The server record** is one small fixed-size record with a checksum, at
the start of `server.lock`. It is written only by the lock holder's
anchor, after that holder proved the previous server gone, and read by the
next lock holder and by the holder's own child. The named server is proven
gone when:

- the record is missing, empty or fails its checksum: an anchor that died
  during its write left no record naming its child, so its child never
  executed OpenCode, and the server named before it was already proven
  gone;
- its boot ID differs from the current one (no process survives a
  reboot);
- with the same boot, PID namespace and time namespace, an exact exit
  proof holds. The anchor first reads `/proc/<pid>/stat`: start ticks
  other than the record's mean the pid was reused, as a process or as a
  thread of another process, so the recorded process is gone. A missing
  entry (or `ESRCH`) proves nothing alone: `hidepid` can hide a live
  same-user process that is not dumpable, so the check goes on. It calls
  `pidfd_open(pid)`: `ESRCH` means gone. After the open it reads
  `/proc/<pid>/stat` again: other start ticks mean gone; equal ticks mean
  the pidfd names the recorded process (a missing entry again goes on;
  a pid reused meanwhile then reads as present, which costs only
  availability). It then polls the pidfd; readable means the whole
  thread group has exited (Linux `pidfd_poll` in `kernel/fork.c` reports readable only
  when `thread_group_exited` in `kernel/exit.c` holds: the task has an
  exit state and its thread group is empty). That holds for an exited
  process nobody has reaped yet (for example under a container init that
  does not reap), and never for a leader whose other threads still run,
  including while a non-leader thread's exec replaces the leader. Any
  other outcome is present: identity that cannot be read (a permission or
  read error), `pidfd_open` failing after a matched identity with
  `EINVAL`, `ENOSYS`, a permission error or anything but `ESRCH`, or the
  poll not reporting readable. Unavailability is uncertain and fails
  closed.

A record from the same boot but another PID namespace cannot be checked
from here (processes of another namespace may be invisible), nor can one
from another time namespace (`/proc/<pid>/stat` shifts start ticks by the
reader's time-namespace offset; a kernel without time namespaces records
`time:none`): it is uncertain, and the anchor refuses the configuration as
`PredecessorUncertain`, a `launch_failed` whose detail names the other
namespace, not cached. Manual recovery: stop the other VIA that uses this
state directory, then, with no OpenCode server of either VIA running,
remove `server.lock` by hand (a reboot also clears the record).

A server still present is waited for by polling its pidfd with a timeout,
for up to 1 s in all (the remaining window is microseconds); still
present, the anchor refuses the
configuration as `PredecessorAlive`, a `launch_failed` whose detail names
the recorded pid and its start time in UTC (nothing launched, not cached; a later acquisition
checks again). Recovery for a server left running (for example one that
lost its parent-death signal, below): before stopping the named process,
the user checks that it is VIA's OpenCode server, because a command line
alone does not show that: its start time, read in UTC
(`TZ=UTC ps -o lstart= -p <pid>`), matches the UTC start the refusal's
detail shows, and its working directory is VIA's private
OpenCode namespace (`ls -l /proc/<pid>/cwd`). Then the user stops it, and
the next acquisition admits. A server still present
after that may be finishing uninterruptible kernel work (for example
I/O at exit), delayed by scheduling, or kept alive by a same-user
process's interference; refusing is the safe outcome in each case. The check signals nothing, needs no
reaping and reads no Store row: VIA's Store cannot tell OpenCode server
anchors from Codex ones (no route column; the `owner_server` label was
withdrawn), and the server's start ticks are kept in Host memory only
(runtime §5, AR2), so the record lives beside the lock it guards. No
`fsync` is needed, because the record matters only within one boot.

| Path | Fence |
|---|---|
| Idle retirement, drain or server loss | the anchor's own-group stop ends the server, then the anchor; the lock is free and the recorded server gone |
| Failed acquisition, before or after ARM | the anchor holds the lock until it exits; its server, if any, dies with it |
| Daemon crash before ARM | only the anchor existed; it exits on controller EOF or its 5 s bootstrap bound; no server |
| Daemon crash after ARM | each anchor stops its group on controller EOF (runtime §5.1); an anchor that lingers keeps the lock, and its server dies with it (one that lost its parent-death signal, a limit below, stays named by the record and fenced) |
| Anchor killed from outside | the kernel kills the server; the next anchor's predecessor check waits out the window, and an unreaped zombie counts as gone |
| Anchor died before the child set its parent-death signal | the child sees another parent and exits without executing OpenCode |
| Anchor died after the child's signal setup, before exec | before writing the record: no record ever names the child, which exits or is killed without executing OpenCode; after writing it: the record names the child, and the next anchor waits on its pidfd until it is gone |
| Reboot | no process survives; the record's boot ID differs |

This replaces any Store-based fence: no `owner_server` label, startup
anchor cohort, Store absence-proof gate or schema change is involved. An
OpenCode server's anchor is an ordinary `ProcessOwner::Server` with a
minted `ServerId`, as a Codex server's is. Host's absence proofs still
decide cleanup evidence (§10); they do not gate a launch.

Within a daemon run the route starts a new server generation only after
Host's retirement of the previous one has returned (§8); turns that arrive
meanwhile wait for it within their acquisition budget. A refused lock
therefore means an anchor VIA no longer controls is still alive: one of a
crashed daemon that has not finished its cleanup, or a generation whose
retirement left it running. Each later acquisition tries again; nothing is
cached or recorded.

Limits.

- Out of scope under the threat model: a server that clears its
  parent-death signal, leaves its group by `setsid` or daemonizes, hands
  its role to another process, or launches another server, and a
  descendant (a tool or plugin) that runs OpenCode over the inherited
  data root. The record names the spawned pid whatever group it moves to,
  so even a server that clears its signal and calls `setsid` is still
  seen as present; one that daemonizes into a new pid is not.
  `/api/info.pid` equal to the spawned pid (§2.2) shows the server is the
  child, and L14 qualifies the rest per checked version.
- The lock and the record are advisory and same-user: a process that
  unlinks, replaces or rewrites `server.lock`, or unlocks the anchor's
  descriptor, defeats them, inside C1 §2's boundary.
- The parent-death signal is Linux only (macOS is deferred, L10). The
  kernel clears it when the child's effective or filesystem user or group
  ID changes, when it executes a set-user-ID, set-group-ID or
  file-capability program, or under a security-module transition that
  marks the execution secure. Precondition: VIA runs as one unprivileged
  identity. The anchor refuses the configuration (`PrivilegedVia`, a
  `launch_failed` naming the step, not cached) unless, in
  `/proc/self/status`, the four `Uid:` values (real, effective, saved,
  filesystem) are equal and not 0, the four `Gid:` values are equal, and
  `CapPrm`, `CapEff` and `CapAmb` are zero. The server inherits those
  credentials. Without capabilities, `setuid`, `setreuid`, `setresuid`
  and `setfsuid` (and their group forms) can only choose among the
  current real, effective, saved and filesystem IDs, which are all equal,
  so no call changes an ID; `setgroups` needs `CAP_SETGID` and changes
  none of those IDs. Exec gains no credentials either: the anchor also
  refuses, at configuration, a program file with the set-user-ID or
  set-group-ID bit or a `security.capability` attribute (`launch_failed`
  naming the step, not cached), and a non-root user with no ambient
  capabilities gains none at exec. A same-user swap of the path to such
  a file after that check, and a security-module transition, are not
  detected (C1 §2's boundary).
- The fence assumes the server never executes a program from a
  non-leader thread. Linux gives a new thread no parent-death signal, and
  an exec from a non-leader thread makes that thread the process, with
  the same pid and start time but without the leader's signal, so a later
  anchor death leaves the server running. This is ordinary kernel
  behaviour, not deliberate defeat; it was not observed in 2.0.22, and L14
  qualifies it per checked version. An unchecked version during the
  accepted upgrade window could do it: the record still names the
  surviving server, so it is fenced (`PredecessorAlive` naming its pid)
  and no second server starts, at the cost of availability until the user
  stops it (recovery above).
- Accepted limit (coordinator, 2026-10-06, Host critical review): an
  exec in the server's chain that gains privilege also clears the
  parent-death signal, so the server can outlive its anchor. Examples: a
  `#!` interpreter, or an `env` `PATH` lookup, that reaches a set-user-ID,
  set-group-ID or file-capability binary; the anchor checks only the
  program path. The record still names the server, so the next launch
  fails closed with `PredecessorAlive` and its recovery text: the
  one-server guarantee holds, and only dying with the anchor is lost.
- It covers the server process only. The server's own descendants (tool
  shells, MCP and LSP servers, plugins) are not killed with it; they never
  hold the lock (it is close-on-exec) and are left to the leftover report,
  as for every harness.
- Only one PID namespace and one time namespace per state directory are
  supported; another one's record is refused as uncertain (above).
- VIA's state directory and VIA's own executable must be on a local,
  responsive filesystem (runtime §5, filesystem requirement): the
  anchor's synchronous spawns change into the namespace directory and the
  probe root and execute VIA's binary, so a stalled network or FUSE
  filesystem can hold the anchor and its lock.
- The lock does not touch harness-process capacity. Core reserves a
  `harness_processes` permit for every recovered anchor row it cannot
  prove gone and releases it once an absence proof commits; but an
  identity-less pre-ARM intent can never get that proof, so its permit is
  never released (a recovery problem for every harness, bead via-joc; a row
  from an earlier boot is proved absent by the boot change, runtime §5.2).
  Enough such rows can exhaust
  `harness_processes.limit`, and a new OpenCode server then waits for
  capacity before it reaches `Configure`, even with the lock free. Stale
  rows never block through the lock itself.

A lease is held while the session's driver is open. Close of one session
detaches it (§6); only Host's lifecycle stops the server.

## 4. Environment, configuration, credentials and isolation

### 4.1 Launch environment (profile `opencode-free-anonymous-v1`, epoch 1)

Start from an empty environment:

| Keys | Value |
|---|---|
| `PATH` | the daemon's `PATH`, forwarded as Codex's recipe forwards it (coordinator, 2026-10-06); absent when the daemon has none |
| `LANG` | fixed `C.UTF-8` |
| `HOME`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`, `XDG_CACHE_HOME`, `XDG_RUNTIME_DIR`, `TMPDIR` | the namespace's private directories (§3.2) |
| `OPENCODE_CONFIG_CONTENT` | the generated configuration (§4.2) |
| `OPENCODE_DISABLE_AUTOUPDATE` | `1` (source flag, E14) |
| `OPENCODE_PASSWORD` | the generated password (§2.3) |
| `VIA_PROCESS_MARKER` | set by Host; tools inherit it (E36), so the leftover scan works with scope `server` |

Never forward provider keys, other `OPENCODE_*` (including `_API_KEY`,
`_AUTH_CONTENT`, `_DB`, `_MODELS_URL|PATH`), proxy credentials or caller
configuration. With no project provider configuration the vendor then uses
its public free route (E9); a project may configure its own provider, which
then applies (§4.3). VIA never
sets `OPENCODE_DISABLE_PROJECT_CONFIG`: project configuration is always on
(§4.5). The
per-session environment endpoint is unused: it replaces the tool
environment wholesale and is lost on restart (E36, E32).

### 4.2 Generated configuration

```json
{"$schema":"https://opencode.ai/config.json","autoupdate":false,"share":"disabled",
 "default_agent":"via",
 "tool_output":{"max_bytes":51200,"max_lines":2000},
 "experimental":{"schedules":false,"artifacts":false},
 "permission":{"*":"allow","question":"deny"},
 "agent":{"via":{"mode":"primary","description":"VIA",
                 "permission":{"*":"allow","question":"deny"}}}}
```

V1 keys are converted to V2 (E14, E54). `OPENCODE_CONFIG_CONTENT` loads
**last**, after global and project documents (source and `/api/config`
order, E54); a project `default_agent` lost to it live (E54). `tool_output`
pins the vendor's preview defaults (E55); the largest tool event observed
was 55,022 bytes (E18), a measurement, not a guarantee. Keys VIA does not
set (a project's `instructions`, `plugins`, `mcp`, extra agent fields) still
always come from the project (§4.5). No `steps` (§5).

`experimental` (via-w4a) turns off two 2.2.x features whose effects reach
beyond a VIA turn. **Schedules** persist and wake a session with a prompt
later, without a VIA turn, including after a server restart; the scheduler
runs in every `serve`. **Artifacts** are project-scoped: a session can read,
replace, adopt or delete another session's artifact. 2.2.x reads each flag
through `Config.latest(entries, "experimental")`: the whole `experimental`
object of the highest-ranked document that has one, with no per-key merge
(2.2.5 `core/src/config.ts`). `OPENCODE_CONFIG_CONTENT` ranks above every
global and project document; only managed settings (§4.5) rank above it. So
a project that sets `experimental.schedules` or `experimental.artifacts`
cannot turn either back on. The same flag gates the tools
(`core/src/tool/plugin/schedule.ts`, `artifact.ts`: not registered while
off), schedule creation and firing (`core/src/schedule.ts`: `DisabledError`;
a due schedule is marked `disabled`), and the artifact HTTP routes (403
`ForbiddenError`). The claim is that VIA turns schedules off, so no schedule
can be created or fire in VIA's server state. That state is VIA-private
(§3.2): the server runs on a cleared environment whose `HOME` and XDG roots
are the namespace's, and 2.2.5 keeps its schedules and inbox in the
database under `XDG_DATA_HOME` (`util/src/global-roots.ts`,
`cli/src/database-path.ts`). 2.2.x's start-up `rewake`
(`core/src/schedule.ts`) restarts a scheduled prompt left pending in the
inbox without checking the flag. That needs a schedule row, which VIA's
state holds only if a server ran on it with schedules enabled: 2.0.x has no
schedules, released VIA accepted only 2.0.x, and every 2.2.x server VIA
starts has them off unless managed settings (§4.5) turn them on. The
argument therefore covers VIA state never served under schedule-enabling
managed settings; schedules created under such settings can persist after
the settings are removed, and that case is part of §4.5's stated
limitation.

Side effect: VIA's `experimental` object wins whole, so the project's
values are lost for every key read through `Config.latest(entries,
"experimental")`: `todo`, `background_compaction` and `media_blob` (off),
and `subagent_depth` (its default 1; a project's 0 no longer stops
subagents). Keys read by searching the documents for that field still
come from the project: `location_idle_timeout`
(`core/src/location-activity.ts`) and `image_generate`
(`core/src/tool/plugin/image-generate.ts`). 2.0.22 does not know either key
and drops both when it normalizes the configuration. The isolation phase's
`config` case checks this live (§13).

### 4.3 Credentials and provider configuration (owner rules, 2026-10-05 and 2026-10-06)

VIA's private data is credential-free; a project may configure its own
provider.

**Private data.** VIA **never** calls `GET /api/credential`: it returns
secret values (doc, E41). Stored credentials live in the namespace database
(E41), so a file check cannot see them.

- **Fresh namespace** (no `data/opencode/opencode.db`): clean by
  construction. VIA created it private and empty, never writes a credential
  and forwards none (§4.1).
- **Otherwise**, during the handshake: `GET /api/integration` (no
  location). On 2.0.22 its connection entries are typed
  `{type:"credential", id, label, method}` or `{type:"env", name}` with no
  value field (doc), and a stored synthetic credential's value was absent
  from the response (Boolean, E41). 2.2.5 adds the `external` method and an
  optional `status` problem to the same two types, still with no value
  field (source `schema/src/connection.ts`; L11, via-w4a); VIA reads only
  each connection's `type`, so the shape is the known one.
  - Known shape with any connection: refuse startup,
    `unexpected_credential_state` (evidence of a stored credential); the
    acquiring turn fails through the acquisition path naming only
    integration IDs; not cached.
  - Known shape, no connection: proceed.
  - Unknown shape: skip the check, proceed, and add the warning
    `credential_state_unchecked` to every turn on that server generation.
    Only 2.0.x and 2.2.x run (§12), so this needs such a version's
    response to differ from its known shape.
- Keep no state file.

**Project provider configuration (owner, 2026-10-06).** A session
location's project configuration may define providers and models with
`settings` (including `apiKey`), `headers`, `body`, `options` and endpoints
(doc: `Config.ProviderEncoded`, `Config.ModelEncoded`; `Model.Info` and its
variants carry `settings`, `headers` and `body` in `/api/model`). It is the
user's own project configuration and applies, following "disable nothing";
the free anonymous route is only the default where no project sets a
provider. If the state directory lies inside a project, the server's own
location (§2.2's catalog) sees that project's providers too. VIA never
logs, stores, returns or writes into evidence any provider key, header or
endpoint secret, from any source:

- Every `settings`, `headers`, `body`, `apiKey` and `options` value is
  treated as secret. VIA decodes through two typed allow-lists and skips
  every other field without keeping it (serde `IgnoredAny`): a catalog
  entry of `/api/model` keeps `providerID`, `id`, `name` and
  `variants[].id`; a session model reference (`Model.Ref` in the session
  readback) keeps `providerID`, `id` and `variant`.
- **No payload capture anywhere** (runtime §4 exception): an OpenCode
  connection is opened with payload capture off, so neither Route's
  decode failures nor Wire's automatic oversize and unterminated-message
  captures write `undecoded.bin` or any other copy of HTTP or SSE bytes;
  the failure records only the endpoint or event type, status, length and
  failure kind.
- In production VIA calls only the endpoints §§2, 5–8 and 11 name. It
  never calls `GET /api/config`, `/api/provider*`, `/api/mcp`,
  `/api/plugin` or `/api/credential`; where §4.5 mentions them they are
  qualification probes.
- Vendor error text is never copied into an envelope, log or evidence
  (§7.3); only `error.type` and the status are kept.
- The vendor's stderr is never persisted (coordinator, critical review
  round 4; runtime §4, `StderrCapture::CountOnly`), the same rule as
  `Capture::Off`: the anchor drains it and records only its byte count and
  the exit facts, so nothing a server prints, checked or not, before or
  after its handshake, reaches VIA's files. Diagnostics come from
  OpenCode's own log files in the private namespace
  (`data/opencode/log/`), which are vendor-owned like its database; VIA
  never reads or copies them.

### 4.4 Isolation on a shared server

| Surface | Reach of one session into another | Control |
|---|---|---|
| HTTP API | Everything, with the password | Only the daemon is given it; a same-user tool can read it from `/proc` (§2.3), inside C1 §2's boundary |
| Event stream | One stream carries every session's events (E16) | Demultiplexed by session (§7.1) |
| Model tools | Code-mode `opencode_session_move` / `opencode_session_rename` reach other sessions and move the current one (E37, E42) | **Denied** by session rule (§5); proved live for other-session rename, move and self-move (E43) |
| Tool environment | Shared server environment; no password (E35) | Leftovers have scope `server` (Codex parity) |
| Files and database | Full bound: tools can read the namespace database | Same-user boundary, C1 §2 |
| Saved approvals | Project-scoped `always` approvals apply to every session (E15) | VIA only ever replies `reject` |
| Blast radius | A session's tool can crash or stop the server, which every OpenCode session of VIA shares (§3) | Every leased session sees `server_lost` (§10), as on Codex |

### 4.5 Inherited configuration (C2 §6.2, owner OD2)

Project configuration is one server-level switch, and in the first release
it is **always on** (owner, 2026-10-06, following the release rule
"disable nothing"). The server reads each session location's walk-up
`.opencode`, `opencode.json(c)`, `.claude`, `.agents` and `AGENTS.md`, per
location on one shared server (source E13; observed for two locations,
E54). `OPENCODE_DISABLE_PROJECT_CONFIG=1` would stop all of them loading
(E12, E54), but it is per server: honouring it for one session would need
a second server on the one data root (§3.2), so VIA never sets it.
User-level sources are VIA's private, empty ones; the user's own OpenCode
configuration is never read (§3.2; revisit R1, §14).

**2.2.x managed settings (via-w4a).** 2.2.x also reads host-managed
settings: the system directory (`/etc/opencode` on Linux,
`/Library/Application Support/opencode` on macOS) and, on macOS, the MDM
plist `ai.opencode.managed.plist` under `/Library/Managed Preferences`
(global or per user). They load after every other source, VIA's generated
configuration (§4.2) included, so they override it, and their `policies`
outrank all others (2.2.5 `core/src/config.ts` `load`,
`core/src/config/discovery.ts`). `serve` has no switch for them. VIA does
not refuse such a host. It decides the warning on every turn, from the
generation that serves the turn: once that generation's handshake is read,
a version outside 2.0.x (which has no managed settings) makes VIA check
whether a managed source exists at that turn, as 2.2.x does (the system path
as a directory, a plist as a file, symlinks followed). When one does, the
turn carries `config_switch_unverified` listing
`{category:"managed_settings", requested:"off", effective:"on"}`, joined to
the session's own categories in the envelope's one
`config_switch_unverified`. Nothing about it is cached by binary path or
frozen at spawn, so spawn, resume and reopen decide it alike: a turn on a
2.0.x generation has none, even after the binary at its path was replaced,
and the first turn on a 2.2.x generation has it. Receipts, made before any
generation serves the turn, and `status`, which reports the session, do not
carry it; the turn's envelope and its `warning` event do.

**Stated limitation:** managed settings can change anything a configuration
can, including permissions (and so the never-ask rule, §11), MCP servers,
plugins, providers and their endpoints or inline credentials, instructions,
agents, and the `experimental` switches of §4.2. VIA neither reads nor
validates them, so its guarantees on such a host depend on them. L11 sees
stored connections, not inline provider keys. No qualification covers a
managed host (none exists on the qualification host). Revisit when a
managed host is in scope.

`on` keeps C2 §6.2's meaning for every harness: the user's configuration
applies. Here only its project-level part can, so a requested `on` is
`unknown` for every category, instruction files and skills included, with
`config_switch_unverified` (owner, 2026-10-06). Project loading is still
observed (E12, E54); it does not make the state `on`.

A request to turn off a category that only the switch controls is not
applied: the session runs on the same server, its effective state is
`unknown` (C2 §6.2: an `off` VIA cannot apply), and it carries
`config_switch_unverified`. Skills are the one category a session can turn
off, by its own permission rule (§5).

In default/skills-on sessions, pinned OpenCode 2.0.22 also loads skill
descriptions from directories above the project's Git root (qualification
attempt 15, native `instruction_state` and `instruction_blob`, confirmed
2026-10-07). The effective skills state remains `unknown`. Skills requested
`off` still uses the session deny rule; whether that rule also removes ancestor
skill descriptions from instructions is **unverified**: attempt 15 did not
exercise skills-off. Ancestor `AGENTS.md` did not cross the nested Git boundary.

C1 freezes effective states at spawn, so the frozen state is what the recipe
guarantees; later evidence (`/api/mcp`, `/api/plugin`, instruction deltas)
is a diagnostic only.

| Category (OD2 default) | Requested on | Requested off |
|---|---|---|
| instruction files (on) | `unknown`: project `AGENTS.md` per location loads (E12, E54); user-level instructions are private and empty | `unknown`: not applied, project files still load |
| skills (on) | `unknown`: project and ancestor skills above the Git root load (E12; qualification attempt 15); user-level skills are private and empty | `off`: session rule `{skill,*,deny}` (§5, E12) |
| agents (on) | `unknown`: project agents load (source), no inventory (`/api/agent` returns `[]`, E11); VIA always runs its own `via` agent | `unknown`: not applied |
| plugins (on) | `unknown`: project plugins load (source) | `unknown`: not applied |
| MCP servers (off) | `unknown`: project MCP loads (source) | `unknown`: not applied; the MCP resource helpers are denied (§5) |
| hooks (off) | `unknown`: OpenCode hooks are plugin hooks | `unknown`: not applied |

Every `unknown` or differing state produces `config_switch_unverified`
(C1 §5). Every spawn therefore warns: with the default request for all six
categories; L4–L5 (G18–G19, §13) qualify what loads, but cannot make a
category `on` while user-level sources stay private. Only skills requested
`off` is verified and drops out of the warning.

## 5. Per-session settings

| Setting | Request and rule | Evidence |
|---|---|---|
| Model identity | `POST /api/session` `model:{providerID,id}`; the frozen identity is `(providerID, id)`; readback must match on every reopen | E7, E16, E32 |
| Effort (variant) | Per-turn state. An effort of `"default"` is first normalized to null, before any catalog step (C2 §5: omitted and `"default"` are the same value). Effort null ⇔ variant omitted ⇔ readback `"default"` (E46). A turn whose effort is still non-null fetches `GET /api/model?location[directory]=<canonical cwd>` fresh in `run_turn`, just before the variant step (no cache, no retry), and the requested variant must be in that response's `variants` for the session's model, else `Rejected(InvalidParam{field:"effort"})`, nothing sent. The check is needed because an unknown variant is accepted and stored silently, so the readback cannot reject it (E46); it is per location because project configuration applies per location (E54) and `/api/model` takes a location (doc). On 2.0.x the vendor says a snapshot may precede plugin settlement (doc), so a location whose plugins have not settled can transiently refuse a variant they add: a clear `submit_failed` naming `effort` that the caller may retry. 2.2.x waits for plugin activation instead, and answers 503 `ServiceUnavailableError` after 5 s: `submit_failed` with that `vendor_code`, nothing created or sent, which the caller may retry (OC11). When the session model readback's `variant` differs from the request, `POST /api/session/{id}/model {model:{providerID,id,variant?}}` (omitting `variant` clears it), then read back: the readback's `variant` must equal the request (`"default"` for null), else the just-sent rule below (an ignored switch) | E9, E33, E46 |
| Agent | `agent:"via"` at creation; readback `via` (unknown names are accepted silently, E32) | E11 |
| Instructions | `PUT /api/experimental/session/{id}/instructions/entries/via {value}` after creation; readback must equal; null puts nothing. A context block the model sees (E12), not a system-prompt replacement. Vendor limit: **262,144 UTF-8 bytes of the JSON-encoded value** (E45); `plan` refuses more via `ParamSizes.instructions_json`, `InvalidParam{field:"instructions"}` | E12, E32, E45 |
| Permission rules | At creation: `{*,*,allow}`, `{question,*,deny}`, `{opencode_session_move,*,deny}`, `{opencode_session_rename,*,deny}`, `{opencode_list_mcp_resources,*,deny}`, `{opencode_read_mcp_resource,*,deny}`, plus `{skill,*,deny}` when skills are off; readback must equal exactly; never patched later. A tool whose last matching rule denies it is removed from the turn's tool snapshot (E42, E43) | E15, E42, E43 |
| Working directory | `location:{directory:<canonical cwd>}`; readback must equal; `move` is never called | E7, E16, E43 |
| Max steps | No per-turn field → **unsupported** | E7, E11 |
| Output schema | No structured-output field → **unsupported** | E7 |

Fixed at launch: binary, argv, environment, generated configuration,
password and server cwd.

**Readback rules.** A readback that differs from a value VIA has **just
sent** (creation, instruction entry, variant switch) is demonstrated
incompatibility: `handshake_refused` for that turn only; the server stays
published. It is cached under a **session refusal digest**: H(recipe hash,
the values the readbacks compare: model identity, agent, the exact
permission rule list, canonical cwd, the SHA-256 of the instruction text,
variant), with C2 §5's program identity. As Codex's `Echoed` inputs do,
this keeps the refusal off any session whose readback inputs differ: a
skills-off session's permission refusal never blocks a default session. On reopen VIA sent
nothing, so a difference is a session-state fault: `Rejected { reason:
StartRejected::SettingsMismatch { setting } }` with `setting: VendorSetting`
(`Model`, `Agent`, `Permissions`, `Instructions`) → `failed(submit_failed)`,
`failure.data.reason:"settings_mismatch"`, with `failure.data.field` for
`Model` and `Instructions` (C2 §2 `StartRejected`); not cached (C2 §5
refusal cache).

## 6. Operations

| C2 operation | OpenCode 2.0.22 mapping | Evidence |
|---|---|---|
| `describe` / `plan` | Process-free: profile, effort mapping, last version and the live server's catalog only (no bundled entries or per-program catalog cache); refusals per §12; `server_key` from §3.1. The session refusal digest is checked in `run_turn`, not `plan` | — |
| `models` | The live owned server's `GET /api/model` catalog only (public fields; no bundled entries or per-program catalog cache). With none live, C1 `models` acquires VIA's own server for the call through the registry, lists its handshake catalog and releases it, so it retires unless a session took it (owner 2026-10-12, C1 §3.13) | E9 |
| `check_turn` | Pure: `full,network:true` only; same refusals as `plan`; the prompt admission bound (§9); no location-dependent effort check: a variant is judged in `run_turn` (§5) | E9, E47 |
| `prepare` / `readiness` | `Pinned(Server)` when the OpenCode server is live or launching and not draining, else `NeedsConnection`; readiness changes on publication, drain start (§8) and retirement | C2 §3 |
| First `run_turn` of a connection generation, new session | `POST /api/session {model, agent:"via", location, permissions}`; persist the returned `ses_…` ID via `session.vendor_identity_confirmed`; then the instruction entry and readback. Never send a caller-chosen session ID: the free tier rejects it (403 FreeTierError, E29) | E7, E16, E29 |
| First `run_turn` of a connection generation, reopen | `GET /api/session/{id}`: 404, or a different `id` or `location.directory` → `ResumeMismatch`, never create. Then the settings readback (§5). On the session's first attachment in a server generation, the leftover cleanup of §7.2 | E31, E32, E46 |
| `run_turn` submission | The execution rule (§7.2), the effort step (§5), then one `POST /api/session/{id}/prompt {id:<caller ID>, text}`; outcomes §8 | E17, E30, E50 |
| Acceptance | 200 whose `data.id` is the caller ID and `data.sessionID` the session, or `session.inbox.enqueued{sessionID, inboxID:<caller ID>}`, whichever first; deduplicated | E17, E19, E30 |
| Observations, terminal, final text | §7 | E19, E23 |
| `steer` | **Unsupported in the first release** (owner deferral; Claude, Codex and Pi steer are partial: via-1l3, via-gaz, via-1ca). On 2.0.22 a busy `delivery:"steer"` prompt is injected at the next step boundary of the running execution with one terminal (E26), so AD10's "separate conversation" reason is stale | E26 |
| Interrupt (stop order; the wall's cleanup step) | §7.4 | E24, E49 |
| `close` (one session) | Cancel queued/active work under C1 (§7.4), then detach at a cutoff in decode order (C2 §3), release the lease; no vendor call; `vendor_closed:false`, `leftovers:null`; never `DELETE` the vendor session | — |
| Idle retirement, daemon stop | Same as Codex | E4, E25 |
| `health` | Sticky first cause: protocol, transport loss, overflow, `ServerLost`, `RetirementUncertain`, Store | C2 §2 |
| `recover` | No live rejoin: `Unknown`, or `Dead` only with Host-confirmed death; no resend (§10) | E31 |

## 7. Execution, routing and terminal

### 7.1 Routing and attribution

One SSE connection per server, opened before publication. Each `data:`
event's envelope is decoded first: `type` and the routing session
(`data.sessionID`, or `data.form.sessionID` for `form.created`, E44).
Events are routed by `(server generation, sessionID)` to the leasing
session's lane, then to a turn by these keys:

| Key | Learned from | Names |
|---|---|---|
| caller input ID | the turn (deterministic, below) | inbox events |
| assistant message ID | `session.step.started` | steps, text, tool events, usage samples, `permission.asked.source.messageID` |
| tool call ID | `session.tool.input.started` or `session.tool.called` | tool completions, `permission.asked.source.id` |
| child session ID | `session.created{parentID}` while the parent's execution is owned by turn T | descendants' interactive requests → the root's originating turn T, including grandchildren and deeper descendants |

Executions carry only `sessionID` (E19), so the execution a turn owns is the
one in which `session.inbox.delivered` named its caller ID; that
execution's terminal is the turn's terminal, even if a vendor-originated
input started it or joined it (E52, E53). After a turn settles its keys are
retained as a tombstone; later matching events are that turn's late
observations (`late:true` up to the close cutoff, C2 §3), never the
successor's. Unmatched events are counted diagnostics. Events without a
session (`*.updated`, `server.*`, `project.*`, `vcs.*`) are ignored; child
session events are not the root turn's observations (C1 §5) except
interactive requests (§11).

**Caller message ID.** `msg_via` + 22 base62 characters of
`H("via-opencode-input-v1", VIA session id, turn number)`, echoed as
`inboxID` (E30). It is never sent twice: a repeated ID returns the original
record and starts a spurious empty execution (E30, E56). Being
deterministic, VIA recognises its own leftover inputs without a Store
column (§7.2).

| Event | C2 observation |
|---|---|
| `session.inbox.*`, `session.execution.started` | execution state (§7.2); `inbox.enqueued` of the caller ID is acceptance |
| `session.text.delta`, `session.reasoning.*` | `progress` `model` |
| `session.tool.called` | `tools_started` |
| `session.tool.success`, `session.tool.failed` | `tools_ended`, always; a `tool.failed{error.type:"permission.rejected"}` also yields `action.denied` unless it is a VIA decline (§11) |
| `session.text.ended` | final-text candidate (§7.3) |
| `session.step.ended|failed`, `session.compaction.ended|failed` | usage sample (§12) |
| `session.execution.succeeded|failed|interrupted` | terminal (§7.3) |
| `permission.asked`, `form.created` | decline (§11) |
| other known types (`session.step.*`, `session.tool.input.*`, `session.retry.scheduled`, `session.usage.updated`, `session.instructions.updated`, `session.renamed`, …) | activity only |

**Forward compatibility.** The terminal set is an explicit allow-list of the
three types above; any other type, including an unknown
`session.execution.*` suffix, is activity only. Unknown fields are ignored.
A known type whose required fields do not decode fails that session's
driver `protocol` and drains the generation (§8), since the session's
execution state may have missed it; an undecodable envelope or non-JSON
`data:` fails the server generation `protocol`. Only events that carry a
`seq` are checked: a non-increasing per-session `seq` is `protocol` and a
gap is only a diagnostic (E20); events without one, such as permission
requests, are not checked.

### 7.2 The execution rule (E51, E52, E53)

OpenCode's interrupt and inbox controls address the session, not a turn
(E24, E49); concurrent inputs merge into one execution (E52); a delayed
interrupt stopped a later execution (E51); queued input survives a crash
and wakes into the next execution (E53). One rule prevents all three
hazards. **VIA sends a session's next prompt only when:**

1. every earlier request VIA made for that session (prompt, setup,
   interrupt, inbox cancel, decline) has a complete response or was never
   sent; and
2. the stream has shown the predecessor's execution end (its terminal, or
   `session.inbox.cancelled` of its never-delivered caller ID), or the
   predecessor was proven not accepted (§8: 400, 401, 404, or never sent);
   and no execution of the session is running.

If this does not hold within `min(remaining wall, 30 s)`, the turn is
`Rejected { reason: VendorError(Some(VendorCode("session_busy")), detail) }` →
`failed(submit_failed)`, nothing sent. The rule gates only a successor
prompt. Interrupts, inbox cancels and declines count as requests of rule 1,
so a stop still in flight blocks the successor even after the predecessor
ended naturally (E51); but they are never held behind the session's pending
prompt: they go out at once on their reserved pools (§8, C2 §2).

**Server-scoped session state.** The route's single per-server task that
consumes the stream records, per session and server generation, the facts
the rule needs: the last turn's state (sent, accepted, delivered, ended,
not accepted, never sent), whether an execution is running, and the
session's requests without a complete response. It applies each event
before staging it into the session's lane and keeps the record when a
driver is closed or fails, so a driver reopened on the same generation
(after an idle-lane close or an overflow) reads the same state. It records
everything decoded, including a terminal the lane could not admit, and is
used **only** for the rule above, never to decide a turn's outcome. The
generation's end discards it.

**Leftover cleanup.** When a session is first opened on a server generation
(reopen), before its first dispatch and outside the dispatch decision, VIA
reads `GET /api/session/{id}/inbox` once and cancels every item whose ID is
one of VIA's recomputed caller IDs for the session (a leftover input of an
`unknown` turn, E53): `DELETE …/inbox/{id}`, then wait for its
`inbox.cancelled` (the 204 proves nothing, E48). The cleanup records
nothing and revises no turn. Other items are left to the vendor; foreign
inbox writers are a qualification item (§13). A sent cancel claim on any path
is resolved only by proof of that input's fate (stream cancellation or
delivery, typed non-acceptance under §8, or positive withdrawal before send)
or the generation ending; proof is retained in either ordering with the claim,
and delivery still waits for the execution rule above.

### 7.3 Terminal and final text

| Vendor terminal of the owned execution | `VendorTerminal` | Evidence |
|---|---|---|
| `succeeded` | `Completed`; stop reason from the last `step.ended.finish`: `stop` → `EndTurn`, `length` → `Budget`, `content-filter` → `Refusal`, else `Other` | E19, E8 |
| `failed{error}` | `Failed`; `vendor_code` = `error.type` when it is a C2 §2 safe token (else none), class hint §12; no vendor message text, which can echo project provider configuration (§4.3) | E29, E33 |
| `interrupted{reason:"user"}` after VIA's interrupt for this turn | `Interrupted` (acknowledgement, §7.4) | E24 |
| `interrupted{reason:"shutdown"}` after VIA's successful decline of a **permission** request correlated to this turn by `callID` | `Completed`, `Other`, decline recorded (VO1 b parity; owner Q5) | E27 |
| any other `interrupted`, including `shutdown` after only a form decline | `Failed`, `vendor_error`, `vendor_code:"interrupted"`, `vendor_stop_reason:<reason>` when it is a C2 §2 safe token, else `"unknown"` | E28 |
| `session.inbox.cancelled` of the turn's caller ID, never delivered | input-cancellation terminal (§7.4) | E49 |

A cancel racing a natural `succeeded` or `failed` keeps the natural
terminal (C1 §7.6). **Outcome boundary:** a turn's outcome is decided only
by what reaches its driver through its lane, in order; the server-scoped
state (§7.2) never decides it.

**Final text.** On `Completed` only: the `session.text.ended` texts of the
turn's last owned step, in `ordinal` order, sent as `final_text` pieces of
at most 256 KiB encoded (C2 §4); earlier steps' text is progress (E23).

### 7.4 Cancellation

A stop (caller cancel/close order, or the wall's cleanup step) for the
current turn:

| Turn state | Action | Acknowledgement |
|---|---|---|
| prompt not yet sent | withdraw it (§8); nothing reached the vendor | the stop ends the turn as C2 does for withdrawn input (Codex parity) |
| sent, not delivered | `DELETE …/inbox/{caller ID}`; never interrupt first (an interrupt leaves queued input parked, E49) | `inbox.cancelled{ID}` → input-cancellation terminal; `inbox.delivered{ID}` first → interrupt |
| delivered | `POST /api/session/{id}/interrupt` (no `resume`) | `execution.interrupted{reason:"user"}` of the owned execution → `Acknowledged`; `{"interrupted":false}` means nothing was running and the natural terminal decides |

At most one inbox cancel and one interrupt per turn per server generation.

**Input-cancellation terminal.** `session.inbox.cancelled` of the turn's
caller ID with no delivery is native evidence that the input never ran:
`VendorTerminal { status: Interrupted, stop_reason: Other,
vendor_stop_reason: "input_cancelled", vendor_code:
"session.inbox.cancelled" }`, no usage, cleanup `Quiescent`. After a caller
stop it is C1 §7.6 row 1 (`cancelled`, `acknowledged`); after the wall's
cleanup step the deadline failure stands; for an accepted turn that became
`unknown` at its order's `force_at` it revises the turn like a late terminal
(→ `cancelled`). A turn whose acceptance was never recorded is never
revised.

**Cleanup** for delivered turns: every reported tool item ended
(`tool.success` or `tool.failed`). The interrupt kills the tool's own
process group and `tool.failed{aborted}` precedes the terminal (E24, E25),
so cleanup is normally `Quiescent` at acknowledgement; otherwise wait within
`min(ack + tool_grace, wall)` (C2 §4.1), then `Uncertain`. Descendants that
leave the tool's group survive (E25); they are reported where a destination
exists (§10).

**Deadlines.** A caller order without acknowledgement by `force_at` → outcome
`unknown` (C1 §7.6 shared-server force row); never kill the shared server
for it. The wall's cleanup step has S1's 3 s bound; without acknowledgement
the turn stays `failed(deadline_wall)`, cleanup `Uncertain`.

## 8. Request outcomes and drain

Requests run on per-server connection pools, one request per connection:
**decline** 2 (permission reply, form `DELETE`; first priority, so A6's 5 s
holds while other requests wait), **stop** 2 (interrupt, inbox `DELETE`),
**general** 4 (prompts, session create, readbacks, settings, instruction
entries, inbox reads, catalog). Pools never borrow from each other. Only a
successor prompt waits for the session's unanswered requests (§7.2); a stop
or decline never waits for the session's pending prompt.

**Sent.** A request is *sent* once any byte of it was written; it can be
withdrawn only before that (runtime §4's existing rule). Each request has a
response timeout: a decline 5 s, a stop its order's `force_at` or S1's
cleanup bound, others `min(remaining wall, 30 s)`; at the timeout VIA closes
the socket. Caller stop or session close withdraws unsent setup or prompt requests, but a sent
setup or prompt retains its original socket and response timeout while its native stop
proceeds independently. E56 observed that an interrupt whose header block was never
completed had no effect; this is evidence only, not a mechanism.

A stop racing a sent session create or its instruction entry can leave one
unadopted vendor session in VIA's private data root; VIA never uses it.

| Request | Complete response | Meaning |
|---|---|---|
| prompt | 200 JSON, `data.id` = caller ID, `data.sessionID` = session | accepted |
| prompt | 400 `InvalidRequestError` (payload decode, E56) | proven non-acceptance: `Rejected(Protocol("invalid_request"))` |
| prompt | 404 `SessionNotFoundError` (E56) | proven non-acceptance: `Rejected(SessionGone)` |
| any | 401 | proven non-acceptance of a prompt; the server generation fails `protocol` (the password no longer works) |
| interrupt | 200 `{interrupted}` | settled; acknowledgement only from the stream |
| inbox `DELETE` | 204 | settled; proves nothing about cancellation (E48) |
| permission reply | 204 / 404 | declined / request gone |
| form `DELETE` | 204 / 404 / 409 | cancelled / gone / already settled |
| create, model switch, entry `PUT` | 200 / 204 | settled; the readback decides (§5) |
| non-prompt setup | other complete status | the turn `Rejected(VendorError(Some(<error _tag or "http_<status>">), detail))`, its prompt never sent; the code is the vendor's error type (`_tag`, as `error.type` in §4.3) when it is a C2 §2 safe token, else the status, and `detail` is generated by VIA ("<request> answered <status>"), never vendor text |

**Everything else drains.** No complete response before the timeout, a
socket failure after a byte was sent, or an inconclusive or malformed
response (a prompt 409, 5xx or other status; a 200 that does not decode or
names another ID; any undecodable body) means VIA can no longer know the
request's effect. The server generation **drains** (Q10, decided):

A response that breaches a §9 HTTP limit ends the affected turn `protocol`
and drains the generation, preserving other sent turns; 401 still fails
the generation `protocol`, and ordinary malformed or inconclusive responses
keep the lane-order outcome below.

1. The route publishes the drain as a readiness change: `prepare` gives
   `NeedsConnection`, Core reserves a slot (C2 §3 rule 3), and new turns
   wait for the next generation within their acquisition budget (the
   data-root lock, §3.2, forbids a parallel server).
2. No new prompt or setup request is sent on the generation. A turn pinned
   to it whose prompt was never sent ends with `StartRejected::SessionGone`
   (C2 §3 rule 4, as the driver already returns for a dead pin) →
   `submit_failed`; the caller may retry on the next generation.
3. Stops for turns already sent, and declines, are still sent.
4. Turns already sent continue to their end or to the generation's end.
   The turn whose prompt response was inconclusive resolves by what reached
   its lane first: its terminal stands; acceptance means it continues;
   otherwise C2's unknown-submission failure (`unknown`, never revised
   later). This is not a driver health failure: the stream is intact.
5. When no sent turn runs, the route retires the server through Host (stdin
   close, S1's hard stop, anchor absence proof). That also stops any vendor
   execution no turn owns. The next generation starts fresh (about 0.2 s to
   the URL line, E4); leftover cleanup (§7.2) runs at each session's reopen.

## 9. Bounds

| Resource | Bound | Full |
|---|---|---|
| SSE line and assembled event | 1 MiB | server generation `overflow` |
| Route staging | 1,024 messages / 4 MiB per server | server generation `overflow` |
| Per-session ingress lane | 128 messages / 1 MiB, within staging; the read loop yields every 16 dispatched events (via-u6h) | lane overflow (below) |
| C2 observations | 1,024 items / 4 MiB per session, 10 s stall | lane overflow |
| Prompt admission (`check_turn`, `plan`) | `json_len(prompt) + json_len(cwd) ≤ 1,048,576 − 8,192` | `invalid_params` naming `prompt` |
| Instruction entry | 262,144 encoded value bytes (§5) | `invalid_params` naming `instructions` |
| HTTP | headers 64 KiB; response bodies 1 MiB (`/api/model` 4 MiB; inbox listing below); JSON depth 64, 65,536 nodes, including the larger bodies | the turn `protocol`, and the generation drains (§8) |
| Inbox listing (`INBOX_BODY_BYTES`, `GET /api/session/{id}/inbox`) | 2,097,152 bytes: `2 × ((1,048,576 − 8,192) + 8,192)` | the turn `protocol`, and the generation drains (§8); no prompt for this turn; the draining generation admits no new turns |
| Final-text candidates | 4 MiB per turn | turn `overflow` |
| Retained per server | session states 1,024; tombstoned turns 4,096; child sessions 4,096; pending interactive requests 64; requests without a complete response 64. Session states count only sessions VIA opened; descendants count only as child mappings, and sessions of neither kind retain no state. | server generation `overflow` |
| Correlation keys (aggregate) | caller input, assistant message, tool call and interactive request IDs of every live and tombstoned turn, and child-session IDs, together: 65,536 entries and 8 MiB of retained ID bytes per server | server generation `overflow` |
| Liveness | heartbeats every 15 s (E18); 45 s without a byte | transport loss (§10) |

The 64 requests without a complete response are counted from their first byte;
pool waiters count only toward the session execution rule (§7.2).

**Inbox listing (owner raise-limit decision, via-4sw.3.5).** §7.2 admits
at most one unanswered VIA input per session: a successor cannot be sent
until its predecessor has ended or is proven not accepted, and a new
generation cancels persisted VIA leftovers before dispatch. Allow one
additional foreign input of the same encoded size (vendor-originated or
another writer, L3), for two prompt echoes in total. Each gets the prompt
admission bound plus 8 KiB for IDs, session fields, item metadata and JSON
framing; the top-level framing shares that allowance. This is a bounded
tolerance, not a vendor maximum: foreign writers and vendor extra fields
have no such cap, and a larger listing still takes the HTTP-limit outcome
above. Foreign items exceeding this bound make every reopen of that session
fail `protocol` and drain the shared generation. Other sessions retain their
sent turns but lose that server until a new generation is admitted. Revisit
this bounded foreign tolerance when L3 observes larger persisted inboxes;
it does not promise cleanup of an arbitrarily large foreign listing.
The byte cap does not impose a two-item count cap; many smaller
items fit subject to the unchanged JSON depth and node limits. Only this
listing gets the new bound; prompt responses, stops, setup and other
ordinary responses remain at 1 MiB, and `/api/model` keeps its existing
4 MiB bound. Echoed text is discarded after decoding the listing IDs.

**Prompt admission (security).** The prompt is echoed whole in the 200
response and in `session.inbox.enqueued` (E47); OpenCode has no cap (3 MiB
accepted). The event's `data` is the JSON-encoded text plus about 424 bytes
(E47). `json_len` is the UTF-8 length of the JSON string encoding, quotes
and escapes included (serde_json and JavaScript escape identically for
valid UTF-8, E45, E47). A prompt that fits can never overflow the shared
stream through its echo, so one session cannot fail every session's
stream. Core fills `ParamSizes.prompt_json` and `cwd_json` (C2 §2).

Retained items are IDs and short fields copied from single events, each
at most 1 KiB (runtime §8's ID and code bound; longer is `protocol`). One
long turn can learn many assistant and tool IDs, so these are bounded in
aggregate, not per turn. Retained memory is therefore at most the 9,344
counted items above times 1 KiB plus the 8 MiB correlation bound, about
17 MiB per server before allocator overhead. Long-run memory is a
qualification item (§13).

**Ingress bursts (via-u6h).** A streamed answer arrives as thousands of
small SSE events, and the event stream returns what a read already holds
without waiting, so the read loop dispatches every 16 events
(`DISPATCH_QUANTUM`) and then yields to the runtime, giving the woken
consumers a chance to run; the 128-message lane absorbs what accumulates
while a consumer lags (measured high-water 16 on a current-thread
runtime, up to 61 on four workers). At 16 messages without the yield a
healthy 2,000-delta burst overflowed the lane (the scripted regression
`oc_a_healthy_sse_delta_burst_completes`). A burst larger than the lane,
already read while its consumer is starved (every CPU busy), still
overflows it and fails honestly. The trade-off is Codex's: lane
items keep their staging permits, so a lane whose consumer stops taking
fails only its own session when it passes 128 messages or 1 MiB, while
lanes holding the staging between them (eight at 128 messages, or four at
1 MiB) exhaust it and fail the generation, every session on it,
`overflow`. The adapter's pre-acceptance and deferred-permission bounds
reuse the lane count, so they are 128 as well.

**Lane overflow** is exactly Codex's rule (C2 §4): sticky driver overflow
with `ObservationLoss`; a terminal admitted before the overflow is kept;
every other nonterminal turn fails `overflow` (cleanup `Uncertain`, stop
posted as a cleanup intent), including one whose terminal found the lane
full. No drain: the server-scoped state (§7.2) still records the
execution's end, so the session's next turn, on a new driver, dispatches.

## 10. Server death, transport loss and recovery

A terminal admitted to a turn's lane before a loss signal is that turn's
result (C1 §7.6 first matching row); the loss is signalled after everything
already admitted. On SSE EOF or error the route stops dispatch and asks
Host for the process state within S1's cleanup bound (3 s):

| Host evidence | Every leased session's nonterminal turns |
|---|---|
| exit confirmed | `ServerLost` → `failed(server_lost)` |
| process alive | `TransportLost` → `unknown`; the server retires through Host |
| unconfirmed at the bound | `TransportLost` → `unknown`; later confirmation rewrites nothing |

Leftover reports, cleanup certainty from Host's group evidence and the
`server_turns` link are the same as Codex; tool processes in their own
groups can survive a SIGKILL of the server group (E25) and appear in the
shared leftover report (`scope: server`) without by themselves making
cleanup `Uncertain`.

**Restart and recovery.** A replacement starts only when its anchor gets
the data-root lock and its predecessor is proven gone (§3.2), in the
same daemon run and after a restart: an anchor a daemon crash left behind
holds the lock until it exits, and its server dies with it (or, past
§3.2's limits, is named by the record and fenced), so no second server
starts meanwhile. Each session is re-verified on its first `run_turn` (§6),
and its leftover inputs are cancelled (§7.2); the password rotates. After a
crash the vendor keeps no outcome: no completion, no idle record, nothing
resumes on its own (E31), queued input stays parked (E53). Daemon-crash
recovery follows P12: submitted or accepted turns become `unknown`; no
resend. Conversation history survives restart (E31).

## 11. Never-ask and declines

Every session on a VIA-owned server is never-ask, whoever owns it. Session
rules (§5) allow everything except `question` and the denied tools. Any
interactive request on the server is declined within
`min(remaining operation budget, 5 s)` from decode (C2 A6) on the decline
pool; never `once` or `always`.
For a tombstoned owner, the decline uses its own 5 s timeout from decode,
even when the owner's operation budget has expired (§8).

| Request | Decline | Settlement |
|---|---|---|
| `permission.asked{id, sessionID, action, resources, source:{messageID, id:callID}}` | `POST /api/session/{sid}/permission/{rid}/reply {"decision":"reject"}` → 204; 404 means gone, not declined | `permission.replied{reply:"reject"}`; the tool fails and the vendor ends the execution `interrupted{shutdown}` (E27): §7.3's decline row applies only when correlated by `callID` |
| `form.created{form:{id, sessionID, title, …}}` | `DELETE /api/session/{sid}/form/{fid}?message=declined%20by%20VIA` → 204 (E44); 409 means already settled | `form.cancelled` settles the request only; its effect on the execution is unobserved (G20), so the terminal follows §7.3's ordinary rows |

**Attribution:** through the child map's originating turn, else
`source.messageID`, else `source.id` (callID), live or tombstoned; for a
form, the turn owning its session's execution. An unattributed request is
still declined and recorded only as a diagnostic, never credited to the
current turn. A decline not settled within 5 s fails closed:

- attributed to a turn that is still running: that turn is stopped and
  fails `protocol` (C2 rule 8);
- attributed to a turn that has already settled (a tombstone): the
  settled turn's result never changes, and VIA sends **no** interrupt for
  it, since a session-scoped interrupt would stop the successor (§7.2).
  The failure is recorded on the settled turn as a late
  `vendor.request_declined` observation with `summary` saying the decline
  did not settle (`late:true`, up to the close cutoff, C2 §3; after it, a
  counted diagnostic). The decline's effect is unknown and a request left
  pending could wedge the session's execution, so the server generation
  **drains** (§8): the successor and other sent turns finish or meet their
  own deadlines, and retirement then ends the pending request. Drain is
  the existing path for an unknown request effect, keeps unrelated
  sessions' turns, and needs no new state;
- unattributed: the server generation fails `protocol` (C2 rule 8).

**Observations.** `vendor.request_declined {vendor_method:
"permission.asked:<action>" | "form.created", summary, blocking:true}`
(summary bounded, never tool input or values); one decline per vendor
request ID. Request IDs are retained for exactly as long as their owning
live or tombstoned turn and count in §9's correlation aggregate; the 64
pending interactive requests count only unsettled requests.
The declined `callID` suppresses the matching `action.denied`;
`tools_ended` is still emitted. Any other `tool.failed` with
`error.type:"permission.rejected"` (a rule denial, E55) yields
`action.denied` with `kind` from the action (`bash`/`shell` → `command`;
`edit`/`write`/`patch` → `file_write`; `webfetch`/`websearch`/`browser` →
`network`; else `other`).

## 12. Usage, errors, capabilities and version

**Usage.** Per model call inside the owned execution: `tokens` of
`session.step.ended|failed` (keyed by assistant message ID; a repeat
supersedes) and of `session.compaction.ended|failed` (keyed by the
compaction's `inputID`, else its event ID; source E55), summed, provenance
`reported` (E22). Scope `turn`; a turn with any compaction sample reports
tokens and cost as `vendor_interval` with `usage_interval_unverified` until
live compaction is qualified (G21). `input` excludes cache reads;
`cache.read` → cached input, `cache.write` → `vendor`.
`session.usage.updated` is cumulative and counts hidden title calls (E22):
never used. Child sessions are excluded. Cost: the summed `cost`, same
scope, `reported`; never priced from tables. Missing values are
unavailable, not zero.

**Class hints** (`error.type`, `status`; E34), first matching row:

| Vendor error | Class |
|---|---|
| `provider.auth`, or `status` 401/403 | `auth` (observed 403, E29) |
| `provider.quota`, or a 2.2.x usage limit (`provider.free-limit`, `provider.go-limit`, `provider.budget-limit`, `provider.model-budget-limit`, `provider.chatgpt-limit`), whatever its `status` | `budget_exceeded` (source; the 2.2.x limits refine `provider.quota` and carry 429, 2.2.5 `core/src/session/to-session-error.ts`, via-w4a) |
| `provider.rate-limit` or `status` 429 | `rate_limit` (source) |
| `provider.no-route`, other `provider.*`, unknown | `vendor_error` (no-route observed, E33) |

A bad model is accepted at creation and fails after acceptance (E33).
`session.retry.scheduled` is activity, never authority to resubmit.

**Version (owner, 2026-10-10; supersedes the 2026-10-06 checked-only
rule).** `/api/info.version` is reported. `checked = {"2.0.22", "2.2.5"}`
holds the versions that passed every gate (L4, L5, L11, L14); they report
`tested`. Any other patch of a checked version's series (2.0.x or 2.2.x: a
version whose text after its last `.` is digits and whose text before it
is a checked version's) runs as `untested` with C2 §5's
`vendor_version_untested` warning, as Claude, Codex and Pi do. Any other
version (2.1.x, 2.3.x, 3.x, 1.x, or a malformed one such as `2.2.6-beta`)
is refused at the handshake before the server is published (§2.2):
`handshake_refused`, cached by binary identity, with a message naming the
version, the accepted range (`2.0.x, 2.2.x`) and the checked set, and the
server is retired through Host.
The range is narrower than OD1's because one server carries every
OpenCode session, and another minor's protocol and behaviour (event
routing, the execution rule, permission and secrecy behaviour, dying with
its anchor) are not qualified, and a handshake cannot show them.
`allow_untested` does not waive the refusal. The pre-launch version check
(§2.2) and the `/api/info.version` check apply the same rule. `describe`
starts no process and reports the last version seen: `tested` for a
checked version, `untested` for another 2.0.x or 2.2.x patch or none seen,
`refused` outside the range.

Limitation: a version outside the range, or an untested patch, could
migrate VIA's private database to its own schema, and a checked version
restored later (the natural workaround for a refusal or odd behaviour)
would then meet that schema. Untested patches run by the owner's decision,
so that risk is accepted for them. For other minors, the best-effort
version check (§2.2) refuses the binary before the data root is touched;
the residue is an in-place overwrite or an atomic replacement of the
binary's path between that check and the server's exec (an upgrade race),
or a binary whose `--version` disagrees with its server, after which the
refused server runs until its handshake refusal. That residue is accepted
(coordinator, critical review round 4). The fence holds throughout (the
lock is the anchor's, and the server dies with it or, past §3.2's limits,
is fenced by the record). Revisit when an untested patch is observed to
break the database or the protocol.

**2.2.5 against 2.0.22 (via-w4a, 2026-11-07).** Upstream source at both
tags, the served schemas and an isolated serve probe; the live gates are
in §13.

| Surface | 2.2.5 |
|---|---|
| `serve --stdio`, password, URL line | Unchanged: the URL line, `OPENCODE_PASSWORD` removed from the server's environment before serving, stdin end stops it (`cli/src/server-process.ts`); `/api/info.pid` equals the spawned pid (probe) |
| `/api/info` | Adds optional `hostname` and `capabilities`; `version` and `pid` unchanged |
| `/api/integration` (L11) | Adds the `external` method and a connection `status`; no value field (§4.3) |
| `/api/model` | The allow-listed fields are unchanged; the free catalog still lists `opencode/mimo-v2.6-flash-free` (probe). The listing now waits for the location's plugins to activate, and answers 503 `ServiceUnavailableError` after 5 s (`server/src/handlers/model.ts`, `server/src/location.ts` `awaitPlugins`): at the handshake a transient `launch_failed`, as for any 5xx (§2.2); at the per-turn effort check (§5) `submit_failed` with `vendor_code` `ServiceUnavailableError`, nothing created or sent (OC11) |
| Session, prompt, inbox, interrupt, model, permission reply, instructions | Same operations and request bodies; 404 bodies may also be `LocationNotFoundError`, which VIA's prompt decoder treats as inconclusive, as before for any untyped 404 (§8) |
| Events | Same names and the fields VIA reads; adds `session.archived`, `session.unarchived`, `artifact.updated`, `persistent-pty.updated` (unknown types are ignored, §7.1); `providerState`/`state` fields renamed `native`, unread |
| Error types | Adds the usage limits in the class-hint table and `tool.input-incomplete` |
| Tools | Adds `todowrite` (behind `experimental.todo`), `experimental_image_generate` and `opencode.worktree_*` (session location only); `opencode.schedule_*` (calling session's schedules) and `opencode.artifact_*` (any artifact of the project) exist only when `experimental.schedules` or `experimental.artifacts` is on, which VIA's configuration turns off (§4.2) |
| Lifecycle | Schedules: a scheduler runs in every `serve` and fires persisted schedules without a VIA turn (`server/src/process.ts`, `core/src/schedule.ts`); off by §4.2, so its shell-check spawns (`core/src/schedule/check.ts`) never run, and its start-up `rewake` has nothing to restart in VIA's private state (§4.2). Persistent terminals: a detached daemon (`core/src/persistent-pty/daemon.ts`, `detached`, `unref`) that outlives the server, started only by `POST /api/experimental/session/{id}/terminal` (`persistentPty.create`); VIA never sends it, plugins can only read terminals, and the model's tools cannot reach the password-protected API, so a VIA session never starts one; L14 checks no daemon registered (§13) |
| Configuration | Adds managed settings (system directory, macOS MDM plist), which rank above VIA's configuration (§4.5); `experimental.schedules`, `artifacts`, `todo` and other switches (§4.2); a `.claude` switch VIA does not set |

2.2.5 joined `checked` after its live gates passed (via-w4a, 2.2.5
qualification attempt 4, 2026-11-07, `scripts/qualify/opencode.py --live
--acquire --opencode-version 2.2.5`; private evidence
`scratchpad/w4a-live/run4/summary.json`): result `pass`, 16/16 gate cases
(among them L2, L3, L4, L5, L11 and L14, whose 13 anchor-kill samples all
passed), record-only L7, L8 and L9 passed, and L1, L6, L10 and L12 deferred
with the same reasons as 2.0.22; the acquired binary and the served schema
matched the pin above, public turns ran on `opencode/mimo-v2.6-flash-free`
under the zero-cost hard stop, and cleanup was proven. Attempts 1 to 3
stopped before any vendor start: on a self-test that VIA 0.1.1's model
discovery had made stale and on the runner's fetch worker, both fixed in
the same change, and on a flaky real-VIA self-test (bead via-gzw).

After the review fixes (schedules and artifacts off, managed-settings
warning, PTY check), qualification attempt 10, 2026-11-07, passed again
(private evidence `scratchpad/w4a-live/run10/summary.json`): 16/16 gate
cases. Both `config` fixtures enabled schedules and artifacts in project
configuration; the effective configuration had both off, schedule creation
and the artifact list answered 403 "disabled", and no top-level schedule
or artifact tool was offered (§13 says what that check does not show). L4 passed, and all 13 L14 samples passed with no
persistent-PTY daemon registered. Attempts 5 to 9 were blocked by runner
races, each fixed in the runner: a descriptor closed between its fdinfo
open and read (attempt 5); `net/tcp` growing past the per-file bound on a
busy host (7); and the idle-exit guard rejecting the exiting daemon's own
repeated lock row (8 and 9; attempt 6's earlier lock-ownership block had no
diagnostic yet).

**Declared capability** after its tests pass:

| Surface | Declaration |
|---|---|
| Spawn / resume | native: vendor session create, persistent history, reopen by exact ID (E16, E31) |
| Steer | unsupported in the first release (§6) |
| Cancel | native: inbox cancel before delivery, interrupt after (§7.4) |
| Close | native detach; vendor history kept |
| Recover | unsupported (P12) |
| Instructions | native session instruction entry, at most 262,144 encoded bytes |
| Effort | native only for a variant of the model in the session location's catalog, checked in `run_turn` (§5) |
| Version | `checked` (2.0.22, 2.2.5) is `tested`; other 2.0.x and 2.2.x patches run `untested` with `vendor_version_untested`; any other version is refused at the handshake (`handshake_refused`) before publication |
| Output schema | unsupported |
| Max steps | `params.max_steps:{support:"unsupported",reason:"No per-turn step limit on opencode-serve"}`; non-null refused by Core preflight before server acquisition or vendor I/O |
| Bound | `full` with `network:true` only; nonempty `extra_write_dirs` → `invalid_params` |
| Prompt size | encoded prompt plus cwd at most 1 MiB − 8 KiB |
| Usage / cost | scope `turn`, or `vendor_interval` with a compaction sample until G21; `reported` |
| Vendor options | allow-list empty; reserved keys C2 §6.1 |
| Vendor arguments | refused in the first release: any non-empty `vendor_args` is `invalid_params` (§2.2) |
| Inherited configuration | project configuration always on; every category `unknown` with `config_switch_unverified`, except skills requested `off` (`off`); §4.5 |

## 13. Acceptance fixtures and live qualification

Failure-first fixtures run real VIA/Core/Host/Wire/Store against a fake
HTTP/SSE vendor replaying sanitized 2.0.22 transcripts; live sets use the
pinned binary and a free model.

| Fixture | Required observation |
|---|---|
| OC01 handshake | URL line not JSON, wrong shape, non-loopback or oversized; `/api/info` HTML, non-JSON, missing fields → incompatible, cached; a fake vendor whose server is fully compatible but whose `/api/info.version` is `2.1.0` → `submit_failed`/`handshake_refused` naming `2.1.0` and the checked set, the server retired through Host before publication, no session created and nothing prompted, cached by binary identity, and the same path replaced by a `2.0.22` binary → admitted at once; an accepted patch (`2.0.26`, `2.2.6`) → runs `untested` with `vendor_version_untested`, and `2.2.5` → `tested`; best-effort version check: a fake binary whose `--version` prints `opencode v2.1.0` → `handshake_refused` at configuration, cached, no ARM intent, the lock never taken and the namespace directory unchanged (no file created or modified), only the probe root touched; a `--version` that sleeps past 2 s, exits non-zero or overflows 256 bytes → transient `launch_failed`, not cached, and an immediate retry with a well-behaved binary admits; the anchor killed alone while `--version` hangs → the probe process is gone within 1 s (it dies with its anchor); a fake vendor that prints a synthetic secret on stderr at startup and then reports `2.1.0` at `/api/info` → refused, and the secret appears in no file, Store row, log, diagnostic or envelope (stderr is counted only); `allow_untested:true` does not waive any of it; URL line missing or exit before it → transient; `pid` mismatch, timeout, empty catalog, 5xx → transient, not cached; wrong password → 401; no proxy or redirect |
| OC02 namespace and credentials | Sessions with different inherited-configuration requests share one process and slot; the default request → every category `unknown` and one `config_switch_unverified` listing all six; instruction files or skills requested on → `unknown`, never `on`; instruction files requested off → same server, `unknown`; skills off → `off` by session rule and absent from the warning; the launch environment never has `OPENCODE_DISABLE_PROJECT_CONFIG`; the generated configuration turns `experimental.schedules` and `experimental.artifacts` off (§4.2); a managed source on a 2.2.x generation → `managed_settings` joins the turn's warning, decided per turn from the serving generation (§4.5); private roots only; fresh namespace proceeds; known integration shape with a synthetic credential → `unexpected_credential_state`; known shape, none → proceeds; unknown shape → proceeds with `credential_state_unchecked`; Boolean scan: the synthetic value never appears in any byte VIA read; `GET /api/credential` never requested |
| OC03 full path | Live spawn/result, background/wait, events/logs on a free model; close never deletes vendor history |
| OC04 continuity and settings | Two-turn context answer; idle retirement then reopen with one identity read; missing or mismatching ID → `resume_mismatch`, no create; reopen settings mismatch → `SettingsMismatch` → `submit_failed`/`settings_mismatch`, not cached; just-sent readback differing → `handshake_refused`, cached under the session refusal digest: after a skills-off session's permission readback is refused, a default session with otherwise equal inputs and the same binary is admitted and runs, and a second skills-off session is refused from the cache; the server stays published throughout; variant readback: a non-default variant read back as sent; null clears it to `"default"`; a fake vendor that ignores a switch (readback still the previous variant) → `handshake_refused` for that turn, nothing prompted |
| OC05 execution rule | Interrupt still in flight when the predecessor ends naturally blocks the successor (replays E51); predecessor terminal not yet on the stream blocks it; 400/404 and never-sent predecessors release it; a terminal before own delivery is not `protocol`; a vendor-originated execution racing dispatch is not the turn's; a driver reopened on the same generation (idle close, overflow) dispatches from the server-scoped state; leftover VIA input at reopen is cancelled once and revises nothing; `session_busy` after 30 s |
| OC06 routing | Interleaved sessions on one stream; `form.created` routed by `form.sessionID`; child requests credited to the originating turn; late events by input, assistant and tool keys to tombstones, never the successor; unknown types, fields and `session.execution.*` suffixes; malformed known payload → driver `protocol` and drain; non-JSON data; non-increasing seq |
| OC07 never-ask and isolation | Create/readback rules; other-session rename/move and self-move unavailable (live); declines within 5 s with the general pool full and observations saturated; a late request naming a settled turn's IDs credited to it; with T1 settled and T2 running, a late permission request naming T1's tool ID whose decline does not settle in 5 s: T1's envelope unchanged, a late `vendor.request_declined` on T1, no interrupt sent, the generation drains, T2 finishes or meets its own deadline, then the server retires; unattributed declined and credited to none; a child (task) session gets the same deny rules (other-session rename/move, self-move, `question`, `skill` when off) and its permission requests are declined (live); only a callID-correlated permission decline maps `interrupted{shutdown}` to `Completed/Other`; form decline leaves the ordinary rows; `vendor.request_declined` fields; `tools_ended` kept; `permission.rejected` → `action.denied`, deduplicated |
| OC08 control | Cancel before send withdraws; before delivery → inbox cancel → input-cancellation terminal → `cancelled`/`acknowledged`, quiescent; same after wall cleanup keeps `failed(deadline_wall)`; lost cancel race → interrupt; interrupt during a tool → `interrupted{user}`, quiescent; no acknowledgement by `force_at` → `unknown`, no kill, later terminal or input cancellation revises an accepted turn |
| OC09 outcomes, drain and overload | Prompt status table; timeout and socket failure after a byte → drain; inconclusive prompt → turn by lane order (terminal, acceptance, else `unknown`); drain publishes readiness; a pinned unsent turn → `SessionGone`; sent turns finish; retirement through Host; next generation fresh. Lane overflow → `failed(overflow)` as Codex, terminal-overflow case, no drain, successor dispatches; oversize event, full staging and each §9 count → generation `overflow`, including one long turn that learns 65,537 assistant and tool IDs, and the 8 MiB ID-byte bound reached by live and tombstoned turns together; an ID over 1 KiB → `protocol`; prompt admission at both sides of the limit with escaping-heavy text; 45 s silence |
| OC02b fence | Through real Host anchors (a `test-failpoints` build) and a fake vendor that reports its pid, parent, open descriptors and `fdinfo`: `server.lock` is created 0600 and never unlinked; the anchor holds it from configuration and the vendor and its children never hold it (no descriptor of it and no `lock:` line in any of their `fdinfo` entries). A held lock refuses the configuration: no ARM intent commits, no vendor starts, the turn is `submit_failed`/`launch_failed` with the lock step, nothing cached, and a later acquisition succeeds once the holder exits. Dies with its anchor: `SIGKILL` of the anchor's pid alone (never its group) with a barrier holding Host's retirement → the vendor is gone within 1 s, its leftover children in their own groups survive and hold no lock; the same after a daemon crash after ARM, and with a fake vendor still alive more than 12 s after an idle anchor (the spawning thread outlives any blocking-pool thread). Parent death before the parent-death signal: a failpoint holds the child after it starts and before its signal setup, the anchor is killed, the child resumes → it exits without executing the vendor, and no vendor process appears. Server record: a failpoint holding the anchor before its record write shows the child polling and not executing the vendor; once the record is written the child executes; a record naming another pid or other start ticks never releases it; a failed record write → the anchor kills its child, which never executed the vendor, and the launch fails before any handshake; the child's 5 s bound and a changed parent each exit without executing the vendor; no descriptor of `server.lock` or any other extra descriptor is open in the vendor after exec (`/proc/<pid>/fd`). Handover: anchor A's child paused by a failpoint after its parent check, A killed alone before writing its record, anchor B configured and launched as soon as A's lock is free → A's child, whose parent-death signal is already set, dies with A, so it never reads B's record and never executes the vendor; only B's server runs, and B's record is intact afterwards (no late overwrite). The record poll's changed-parent re-check is defence in depth that cannot be reached while the signal holds; the exec entry's unit test covers it. Anchor dies after the record write and before the child's next poll → the record names the child, which may execute the vendor until the signal lands; B's configuration waits on its pidfd until it has exited, then admits. Predecessor check: a fake vendor that clears its own parent-death signal and calls `setsid` (out of the threat model, used here only to keep a predecessor alive), then its anchor killed alone: the vendor survives in its new group, and the next configuration re-probes for 1 s, then refuses `PredecessorAlive` (`launch_failed`, no ARM intent, not cached) and admits after the vendor exits; a missing or torn (checksum) record, another boot ID, or a record naming a gone vendor or a pid with other start ticks → admitted at once; an unreaped predecessor (the anchor and vendor killed under a test subreaper that does not reap: the vendor is a zombie) → admitted (pidfd readable); a recorded pid that no longer exists → admitted (`pidfd_open` `ESRCH`; a missing `/proc/<pid>/stat` alone never admits, since `hidepid` can hide a live process: unit-tested, as the fixture's procfs is not mounted with `hidepid`); a recorded pid reused by another process → admitted by the start-tick check; a recorded pid reused as a non-leader thread ID of a long-lived unrelated process (set up inside a private PID namespace through `ns_last_pid`, where the environment allows; `pidfd_open` would answer `EINVAL`; a privileged gate, not yet implemented: the Host slice's `oc02b_record_naming_a_thread_id` covers the identity check with a record naming a live thread ID instead) → admitted by the identity check before any open, while an unreadable identity → refused; a predecessor whose leader thread has exited while another thread still runs → refused; the review's interleaving, forced at one boundary: a fake vendor whose leader thread has exited and whose worker threads execute the vendor again one after another (each exec replacing the leader through `de_thread`); for each exec, a failpoint holds the predecessor proof after its first identity read and before `pidfd_open`, the worker's exec is released and completes, then the proof goes on → present; unforced checks before and after each exec → present; admitted only after the process exits (the boundaries between the open, the second identity read and the poll are not forced); a forced exec from a worker thread (the fake vendor re-executes itself from a non-leader thread), then the anchor killed alone → the vendor survives (the worker had no parent-death signal), the next configuration refuses `PredecessorAlive` naming its pid, no second server starts, and once the test stops that process the next acquisition admits; a record from the same boot but another PID namespace (written by a VIA in a child PID namespace) → `PredecessorUncertain`, `launch_failed` naming that namespace, not cached; the same for a record from another time namespace (the fixture writes one naming this process with other start ticks, which this namespace would otherwise read as another process). The acquisition carries the vendor's pid (`AcquiredProcess.vendor_pid`, equal to the pid the vendor reports and the record names); a launch without the fence passes `None` through Wire. A program file with set-user-ID, set-group-ID or a `security.capability` attribute → refused at configuration, nothing launched; an anchor whose effective and saved GID differ from its real GID, or whose `CapPrm`, `CapEff` or `CapAmb` is non-zero, or whose user IDs are 0 (each set up by a test harness where the environment allows) → `PrivilegedVia`, nothing launched. Store rows never gate a launch through the lock: with spare `harness_processes` capacity, a Store holding an identity-less pre-ARM server intent, a server anchor with another boot ID, and unproven Codex server anchors from earlier runs admits an OpenCode server at once when no lock holder lives; a live Codex server never blocks it. Identity-less rows exhausting recovered capacity is the separate limitation of §3.2 (bead via-joc), not tested here |
| OC10 recovery | Server death during N sessions' turns → `server_lost` with one shared leftover report; a terminal admitted before the loss kept; EOF with process alive → `unknown`; quiescent with `GroupAbsent` even when tool leftovers are listed; daemon crash → `unknown`, no resend; a daemon crash after ARM, then restart: a lingering anchor's lock refuses a new server until the anchor exits, and its server never outlives it, assuming no exec from a non-leader thread and no privilege-gaining exec in its chain (a survivor of either limit is fenced and named for the user to stop, §3.2) (OC02b); password rotation |
| OC11 parameters and usage | Variant check and switch: two locations on one server whose project configurations give the same model different variants: on every turn, including later turns of each session, each session's effort is accepted or refused in `run_turn` by a fresh fetch of its own location's catalog, before any prompt, and `check_turn` accepts both (no location-dependent preflight); a location whose variant appears only after its first catalog response: the first turn is refused `submit_failed` naming `effort`, a retried turn is accepted; non-default readback, clearing to default and an ignored switch as OC04; `effort:"default"` is equivalent to omitting effort (no catalog fetch, the variant cleared or left clear, readback `"default"`), including on a location whose catalog lists no `default` variant; instruction size at 262,144/262,145 encoded bytes; output schema and max steps refusals; step-keyed usage excluding `usage.updated`; a compaction sample → `vendor_interval` plus `usage_interval_unverified`; class hints |
| OC12b provider secrets | Synthetic project configurations at two locations set `providers.opencode.settings.apiKey`, a provider header, a model and a variant header and `body`, and a custom endpoint URL with a token; the fake vendor echoes them in `/api/model`, the session model readback, an error event's message and its stderr. Boolean scan: none of the synthetic values appears in any envelope, event, status, `models` or `describe` result, log, diagnostic, Store row or evidence file, and no `stderr.log` exists for the server (its stderr is counted only); a `/api/model` body that fails to decode, an HTTP body over its cap, a body truncated before its declared length, an SSE event over 1 MiB and an SSE stream ending mid-event, each carrying the synthetic values in their first bytes: no `undecoded.bin` or other payload copy anywhere, only endpoint or event type, status, length and failure kind; `GET /api/config`, `/api/provider*`, `/api/mcp`, `/api/plugin` and `/api/credential` never requested |
| OC12 password | Password only in the launch environment; absent from tools (Boolean), argv, Store, keys, diagnostics and captures; synthetic secrets only |

**Live qualification items.** Each is a named test in `via-4sw.3.4` (or
later where noted), not a mechanism; until it passes, the behaviour above
stands. Items that gate route enablement (L4, L5, L14) say so.

| Item | Risk | Test |
|---|---|---|
| L1 409 trigger | The doc lists prompt 409 (`PromptConflictError`, `InboxConflictError`, `BusyError` in source); no trigger was found | Drive concurrent prompts, reused IDs and busy sessions; record which yields 409 and confirm drain is the right response |
| L2 mid-write cancel | A stop while a prompt body is being written or its response is pending | Cancel during a large prompt write, and again while the prompt response is still pending; confirm the stop is served at once on its reserved pool, independent of the prompt, that an indeterminate write drains, and that there is no enqueue or a single enqueue |
| L3 foreign inbox writers | A non-VIA item in a session's inbox (vendor `synthetic`, `compaction`, `move`, or another writer) delays or joins a turn | Provoke vendor-originated items and an external writer, including foreign input arriving between VIA's execution-state check and its prompt's delivery; confirm delivery-ownership attribution (§7.1) and that the execution rule holds |
| L4 (G18) hostile project config | Project config overriding `share`, permissions, MCP or plugins despite the generated config; project provider configuration with keys, headers and endpoints | Synthetic project fixtures per key; gates route enablement. With the pinned binary, OC12b's secrecy matrix live: project provider `settings.apiKey` and headers, model and variant headers and `body` values, an endpoint URL carrying a token, and the error paths (a provider error, a decode failure, an oversized and a truncated response): the session uses that provider (it applies), and a Boolean scan finds none of the synthetic values in any VIA output, Store row, log or evidence file (the server's stderr is never persisted); any occurrence fails qualification until resolved |
| L5 (G19) MCP, plugins, hooks | MCP tool permission names; plugin and hook loading | Project MCP server and plugin fixtures; record the MCP tool permission names and exact OD2 states. Denying MCP tools is a qualification probe only: production adds no MCP tool denial (MCP requested `off` stays `unknown`, §4.5) beyond §5's resource helpers; gates enablement |
| L6 (G20) model-driven forms | A form raised by the model; the execution after `DELETE` | Trigger a form live; record the terminal after decline |
| L7 (G21) live compaction | Compaction events and their usage | Force automatic compaction; verify keys and totals, then allow scope `turn` |
| L8 rate-limit, quota, context shapes | Error shapes unobserved | Trigger each on a free or synthetic provider; confirm class hints |
| L9 long-run memory | Retained state over hours with many sessions; the one server carries every OpenCode session, so §9's per-server counts are daemon-wide | N sessions on one server for a long run, with escaping-heavy and large event fields; measure retained memory and RSS against §9's count bounds |
| L10 macOS | Platform deferred | Run OC01–OC12 on macOS under the platform contract |
| L11 new-version credential shape | A new version's `/api/integration` may change shape or carry values | Before a version joins `checked`, rerun E41's synthetic-credential probe with every other gate (L4, L5, L14) |
| L12 other unobserved | `superseded` and `inactivity` interrupt reasons; agent `steps`; durable replay; `OPENCODE_DISABLE_AUTOUPDATE` behaviour; truncated-body handling (E56) | Probe each at the next pin review |
| L14 (gate) server dies with its anchor | The fence (§3.2) holds only while the server keeps the parent-death signal Host set, stays the process Host spawned, and never holds `server.lock`; OC02b shows Host's side with a fake vendor, not the real server's behaviour | **Gates route enablement and every pin review.** With the pinned real OpenCode, each sample is one server generation started through the real Host launch with a test barrier, e.g. SIGSTOP of the private daemon, holding Host and the route from retiring the generation or closing its stdin, and driven to a point in its life: just after publication, during and after each spawn path (the model's tool runner, location and session shells, a project MCP stdio server, LSP when offered by the pinned configured-read probe, and a plugin spawn), after each reload the version offers (for example a project configuration change or instance disposal, where the API has one), and after a long run. At each point: (1) a scan of every readable same-uid `/proc/*/fdinfo` finds the `server.lock` flock line only on the anchor's descriptor, never on the server or any descendant; anchor, server and all descendants must be fully readable; an unreadable outsider is excluded only with verified pre-run/pre-first-generation birth and ancestry, retaining PID/start ticks, fixed comm class and errno; (2) `/api/info.pid` equals the spawned pid, and the server record names it; (3) `SIGKILL` the anchor's pid alone, never its group; (4) the server process (pid and start ticks) is gone within 1 s, and a new generation's configuration admits after its predecessor check. After the samples, no 2.2.x persistent-PTY daemon registration (`<namespace>/state/opencode/pty/*/service.*`) exists: that detached daemon would outlive the anchor, so one registering is a failure; a VIA session never starts it (§12 2.2.5 table, Lifecycle), and the schedule check spawn is unreachable while schedules are off (§4.2). Step 4 after the reload points shows the parent-death signal still in force at the tested life points; it observes the effect directly, where `exe`, `comm` and the start ticks cannot (a self re-exec from a worker leaves all three unchanged). It does not prove that the server never executes from a non-leader thread (§3.2), only that no sampled point lost the signal. **Pass:** every sample. **Fail:** any server surviving its anchor, any lock line outside the anchor, or a server whose pid differs from the spawned one; OpenCode qualification then fails until resolved |

### Qualification runner

`scripts/qualify/opencode.py --self-test` runs only fakes, loopback mocks and
synthetic process observations. Building this runner or passing its self-tests
does not pass any live row. Live invocation is explicitly opt-in with `--live`,
two prebuilt VIA artifacts (`--via` for release and `--via-failpoints` for the
test-only build), a new private `--evidence` directory in the worktree's
scratchpad, and either `--opencode` for the verified read-only pin or `--acquire`
for official exact-version acquisition. `--opencode-version` chooses the
reviewed pin (`scripts/qualify/opencode_pins.py`: 2.0.22, the default, or
2.2.5); every version-bound check (archive anchors, binary SHA-256, E7, the
version VIA must report) follows the chosen pin, and no other version can
be selected. Offline self-tests run under the default pin, whose fixtures
they model, and the run's pin is restored before acquisition. Both VIA
hashes are recorded. Seam
cases use the test-only build; L14 and the other gates use release VIA.
When all three built artifacts (release VIA, failpoints VIA and
`via-fake-agent`) are present, self-tests also run the real VIA CLI interaction
audit against the scripted OpenCode fake. Missing artifacts are reported as
optional skips, never as executed tests or live qualification.
Before acquisition or any start, `--fake-gate-manifest` (defaulting to the
`scratchpad/execution/oc-live/fake-gate-manifest.json`) must show successful fake
gates and the required seam tests, bound to the current Rust source and both supplied
VIA hashes. Missing or stale proof blocks; a live observation never substitutes
an invented fake-control result.

The runner carries `claude.py`'s cooperative same-user threat model, strict
reply schemas, bounded loops, deferred signals, pid plus start-tick identities,
positive stop proofs and rule that unverifiable evidence never passes. Pinned
acquisition uses plain HTTPS, never npm/npx. Registry SHA-512 and unpacked size
must equal the chosen pin's reviewed constants before the archive is fetched;
the archive SHA-512 is verified before decompression, and the pin's binary
SHA-256 follows extraction. The reviewed unpacked sizes are 204482252 bytes
(2.0.22) and 252713371 bytes (2.2.5).
An alternative npm platform archive needs the same reviewed archive anchors;
unanchored GitHub fallback is disabled. A read-only binary/directory and an
end re-hash apply. A copy on PATH is never substituted for the acquired pin. System `rg` and
`python3` are checked before acquisition.

The qualification-only password exception reads the exact password key once
from the verified owned vendor's initial environment, in memory only. Evidence
and rotation comparisons return Booleans; the password and bearer handles are
never written. Scans cover evidence, fixture content, private logs and the
owned VIA store. Password and bearer checks apply to every readable regular
file in the scanned roots, including previously returned bearer handles.
Synthetic hostile-provider values gate only VIA-owned sinks: evidence and
phase/summary files, state outside the vendor tree, the Store,
stderr/undecoded captures and the daemon's private HOME/XDG/TMPDIR roots.
One ownership registry retains every created or handed-off root for the entire
run, with a fixed VIA-owned, vendor-private, runner-evidence or helper class.
Each path uses its longest registered prefix; active state/namespace switches
never remove or reclassify earlier roots. Every state's whole `vendor/` tree
is vendor-private, including the version-check probe. The evidence directory
is a discovery boundary: evidence files and directories are registered when
written or created, and an uncovered regular file blocks with
`unregistered evidence file`. Credential-name checks inspect only path parts
below the classified root. L11 uses the neutral directory name `l11-state`.
Every regular VIA sink is read regardless of suffix, including rotated logs
and Store blobs; every registered state's Store/WAL content uses a consistent
in-memory backup. Only a state whose daemon actually started requires a Store,
including after shutdown. Cleanup preserves the original failure ahead of
secondary provider-shutdown errors; an unstarted L11 state does not create a
spurious missing-Store failure. The summary's `failure_order` lists the original
case/runner failure before cleanup and proof failures, using safe identities
and exception kinds rather than arbitrary exception text.
Non-regular VIA roots or entries, missing required state/Store, vanished VIA
entries persisting through three whole-scan attempts, and unverifiable backups
block qualification. A transient VIA disappearance restarts the entire scan.
Protected matches already observed survive retries; a later scan cannot erase
evidence that a secret was written.
Traversal and Store backup order are deterministic. The named operational
exceptions are the `helpers/rg` symlink and `via.sock` and `anchors/*.sock`
sockets in the registered runtime root (evidence or the N9 short `/tmp` root);
the daemon lock remains a regular file.
The pinned acquisition, `acquisition-home` and `helpers` artifacts are outside
the VIA sink set. Unexpected credential content in a VIA-owned area blocks
without being read. Observed synthetic matches in readable vendor-private
files are a labelled file count, never a gate failure; fixture config values
remain labelled input. Vendor credential/config files and databases remain
metadata-only exclusions, reported as a proof limitation. `server.lock` in the
vendor-private namespace is also never read by the secrecy scan: it is VIA's
fixed binary fence record (§3.2), containing identities rather than arbitrary
content. Vendor-private non-regular entries are skipped and counted as
metadata-only; entries vanishing
during the walk, lstat or read are skipped and counted separately as
`vendor_private_vanished_entries`. The scan never follows non-regular entries.
Returned bearer handles join the in-memory forbidden forms. Structural
spending controls are checked before model-capable
requests: known empty integrations, an environment allow-list, frozen free
catalog/session identities, and loopback endpoints for every overridden
provider. Missing cost is unavailable; positive cost or a paid identity stops
admission. Session shell requests consume no model turn unless they invoke a
model-capable path. Public-free results and synthetic token/cache/compaction
observations are labelled separately. No network-destination sampling can establish a gate.

**Qualification plan amendment (owner ruling):** `via models` only lists
models on an acquired server; it does not acquire one. (Superseded for
`models` on 2026-10-12, owner: with no live server it now acquires one for
the call, C1 §3.13; the bootstrap below is unchanged.) For each required
acquisition, the runner may submit one labelled
`qualification-bootstrap-mock-only` turn to its owned loopback mock. Each
acquisition's bootstrap has its own mock provider, written into the namespace
project configuration (a new acquisition's configuration, never checked as a
reload against the retired generation's identities), so no provider's
64-connection transport ceiling spans the run; only an acquisition for the namespace sentinel's own turn reuses that
fixture's provider. The
bootstrap, the namespace repository sentinel and the L11 metadata attempt use
the state's small namespace project, `projects/<state name>` in the run root,
as their `--cwd`. It is a private Git fixture outside every vendor HOME/XDG
root, VIA state and runtime directory and other project; its creation and
every `start` check that separation against every registered state and
runtime root and every other distinct fixture or namespace project, and block
if it is violated; fixture creation checks it too. A vendor
storage directory is never a turn's cwd, so step snapshots never include the
vendor's own database, logs or snapshot store (an earlier runner used the
namespace directory and produced `session.step.ended` `files` lists over the
1 MiB event bound). VIA's own server still starts in the namespace directory
(§3.2), and L11's direct seed server mirrors that. Before
the spawn it verifies the namespace project configuration's credential-free provider
shape, loopback-only endpoints, private environment allow-list and frozen mock
model/auxiliary selectors. Every mock response (including an error) is held
until pid/start-tick identity, the owned listener and §2 handshake are verified,
and all four structural spending checks above pass on served facts, including
the native session's mock identity. A failed check aborts the hold, requests
cancellation and blocks; the response is never released. Acquisition/checks
have a 30 s absolute bound, followed by a bounded 30 s mock completion wait
within the remaining phase deadline. Missing or invalid proof blocks.
The bootstrap is evidence labelled as non-gating, charged only to the phase's
existing physical mock-request ceiling (including auxiliary requests), and
never charged to the public-free budget. It keeps a lease until a case session
has demonstrably attached; the runner then closes the bootstrap session so it
does not alter later session-count or retirement observations. Failure and
cleanup abort all outstanding holds. This exception adds no C1 API, result
field or outcome and permits no paid provider/model.

**Qualification daemon-generation amendment (owner, 2026-10-08):**
The runner exercises VIA's designed 60 s daemon idle exit without keepalives.
Retirement waits for both the vendor and daemon to exit (90 s for each,
clipped to the phase deadline), using process observations only. Vendor death
can precede the daemon's final shutdown and lock release; returning during that
interval could let a CLI auto-start a successor behind the saved daemon identity.
A saved pid/start-tick identity is replaced only when liveness is definitively
false, both private daemon/Store locks are released, the private Store has no
open accepted work, and `via.log` contains the generation's own clean `idle`
`daemon_shutdown` record. A bounded log checkpoint taken before each start
excludes shutdown records from older generations (including one log rotation).
Missing, incomplete, non-idle or unverifiable evidence blocks. The next private
CLI acquisition identifies the new daemon through its status reply and both
owned locks, using the same private state/runtime/HOME as the first start.
Each start and proven clean idle end is retained as a numbered generation;
every process-verification block retains a fixed role and false/unknown
liveness. No daemon identity is renewed from elapsed time alone. After every
CLI execution except `daemon stop`, both private locks must have exactly the
registered PID as their sole FLOCK holder before its reply is trusted. A foreign,
additional or unregistered holder blocks; a definitively ended generation goes
through the same clean-idle proof, never adoption from a later shutdown record.
CLI calls require a registered generation; the sole initial exception is
`start()`'s own status call, whose reply is then verified by pid/start ticks
and both locks. If binding proves a generation ended cleanly, later calls
block until `start()` registers another generation. A still-live saved daemon
with one or both locks released is an idle exit in progress: wait at most
30 s, clipped to the phase, rechecking pid/start ticks and allowing only its
own remaining FLOCKs or released locks on each poll. Then require the same
clean-idle Store/log/lock proof; foreign ownership, unknown liveness or the
deadline blocks. This does not keep the daemon alive.
Cleanup also discovers daemon generations started by a private CLI before the
runner registered them: an invoking-user process must hold a private daemon or
Store FLOCK and have the exact private HOME, with pid/start ticks re-verified
around those observations. Its PID/start ticks are retained immediately after
ownership proof. Cleanup waits up to 180 s for observed processes to exit and
both locks to be released; an ambiguous holder or identity blocks. This covers
bounded mock-abort retries followed by the designed idle shutdown without
keepalives or signalling a newly discovered process. This backstop is limited:
unregistered processes are discoverable by private lock ownership or an
absolute private-run-root argument. A child with only relative arguments and
no private lock can evade that supplemental search; tracked identities and
helper lineage/markers remain the primary process proof. This is a recorded
qualification limitation, not a universal proof against hostile descendants.
Each local mock admits at most the phase's physical-request ceiling; retries
are included. Each provider also has at most 64 handled connections (16 active,
5 s header/body deadline), and exceeding that transport ceiling blocks closure.
Final receipts distinguish received, admitted, refused and admitted responses
left unreleased by the bootstrap barrier. Retries never become completed-turn
or gate evidence and never consume the public free-turn budget. A latched
spending stop (ceiling exhaustion, an unexpected mock identity, a request after
the phase deadline or during metadata acquisition), or any provider refusal or
admission failure, fails cleanup after all processes and providers are stopped,
whatever the case outcomes: such a run is blocked, never `pass` or
`diagnostic_pass`. Evidence for an owned SSE bound failure is written once;
a failed write keeps the block and never interrupts process cleanup.

**Qualification run-root amendment (owner, 2026-10-07; isolation ruling 2026-10-08):**
Every vendor/VIA-visible controlled path lives under one fresh, owned 0700
`via-oc-qual.*` root directly inside the invoking user's `XDG_RUNTIME_DIR`:
fixture and namespace projects, HOME/XDG/TMPDIR, all VIA states/runtime,
vendor namespaces, helpers, prompt/failpoint files and private copies of both
VIA builds and the pinned vendor executable. No repository path is handed to
them. System tools remain verified system executables. Only sanitized evidence
is written to the worktree's scratchpad, through the existing secrecy controls.
The runtime parent must be a canonical, non-symlink directory owned by the
invoking user with mode 0700. Every ancestor through `/` must be root-owned
or owned by the invoking user and have no group/other write permission. An
unset, unsafe or excessively long runtime parent blocks; there is no `/tmp`
fallback. Root resolution must equal its lexical path. The runtime socket
path plus the reserved 64-byte anchor suffix must fit 107 bytes.
The ancestor check also tests every parent through `/`, by existence only, for
`.claude`, `.agents`, `.claude/skills`, `.agents/skills`, `.claude/agents`, `.opencode`,
`opencode.json`, `opencode.jsonc`, `AGENTS.md`, `CLAUDE.md`, `CONTEXT.md` and `.git`
(E12/E13 and pinned-binary strings); any present or unverifiable discovery
source blocks. `CONTEXT.md` discovery is unverified (no literal in the pinned
binary) and is conservatively checked. Each run scans the hash-verified pinned
binary for these fixed names and records bounded literal offsets, never raw
strings. Evidence records the checked names, ancestor path/owner classes and
modes. Repeat the full check before every `start`, mock bootstrap, direct
vendor seeding, L11 metadata attempt, and CLI `describe`/`models` probe or
`spawn`/`resume`/`steer` submission (including driven successor generations).
Fresh phase-begin and phase-end checks bracket Host's autonomous launches;
these are phase bracketing, not a per-launch interception inside Host. Failure
cleanup's `finish` check also brackets an interrupted phase after process
cleanup and before native reads or the secrecy scan. A later planted discovery
source or weakened ownership or mode blocks admission.
The runtime parent on this host is a RAM-backed per-login tmpfs (about 3 GiB);
capacity exhaustion or disappearance at last logout blocks qualification.
Every safety/driver block caused by an OS error retains only its fixed errno
name and trusted code step/line, never the OS message, filename or path.

The qualification daemon config sets a positive `disk.free_floor` of 1 GiB
(C1 §3.14). VIA's production default is 5 GiB; this host's protected runtime
filesystem has about 3 GiB total, so that default would refuse every new turn
before vendor acquisition. The private qualification override preserves the
disk guard; it does not change VIA's default or the spending controls. A disk
refusal still blocks, retaining the fixed `admission_refused`/`disk_free_floor`
kinds and numeric `free_bytes`/`floor_bytes`, without the returned message text.

Private initial Git commits and the exact namespace's 0700 chain remain.
The nested boundary/control sentinel stays inside its owned outer fixture.
Ancestor instructions crossing the Git boundary, a missing local marker or
an insensitive control still stops qualification. Ancestor skills crossing is
a **record-only vendor finding**, with native instruction-state references,
independent blob SHA-256 hashes and marker Booleans; it is neither a pass nor
a stop. The ancestor control must remain sensitive to both markers. After
owned-process/pgrep/lock absence proof, retain allow-listed native session,
message, instruction, log and consistent VIA Store projections, reapply the
secrecy scan, and remove the private run root with an absence record. Raw
storage, credentials and bearer handles are never copied to evidence. The owner
authorized a mock-only diagnostic exception (2026-10-08):
`--diagnostic-mock-case usage` runs preflight plus that explicitly named scripted
case, with zero public-turn admission and only `oclive-mock/fixture-free`
approved. Named mock cases also cover compaction, configuration, hostile
providers, helpers/authentication, the VIA seams, the bounded long run, anchor
lifetimes and credential seeding; public free/result/continuity/cancel cases
cannot be selected. No diagnostic selection qualifies the route.
Only enrolled mock sessions may export bounded native error names
and messages and relevant private vendor log lines. Errors come only from the
documented native locations, the message `error` and a tool part's
`state.error`, never from arguments, outputs or other payloads; at most 1,024
are exported. Message `seq` must be an integer. Sizes are read with SQL
`octet_length()` before a body is fetched (16 MiB each, 256 MiB aggregate),
rows are streamed, and the discovery walk is bounded (100,000 entries, 1,024
sources). Each log is read once up to the size observed when it was opened
(16 MiB each, 128 MiB aggregate); later vendor growth is not read. A log is
named only by a hashed `vendor-log-<16 hex>` identifier. Replace every
password/bearer representation before the protected evidence write. One shared
check then searches each text and the whole assembled record, case-folded, in
raw, repeatedly percent-decoded, JSON-escaped and `\u`-escaped views, for the
raw, Base64 and hex forms of every protected value (passwords, handles and
synthetic secrets); a residual or a view still changing after eight rounds
blocks. Then run the ordinary whole-root secrecy scan. **Run-root ruling
(coordinator, 2026-10-10):** the private run root
(`/run/user/<uid>/via-oc-qual.<random>`) is not secret or personal data,
diagnostic evidence is local and gitignored, and diagnostic capture is
mock-only. So the run root is not protected material in diagnostic capture or
the assembled-record check: its exact raw, URL-encoded and JSON-escaped forms
are replaced with `<private-run-root>` as a cosmetic step, and encoded forms are
neither proven absent nor blocked. Public-turn protections are unchanged. Public-free sessions
retain only closed projections, never this text. Diagnostic runs retain the
ordinary identity, ancestor, spending and cleanup proofs and report
`diagnostic_pass` separately from qualification (exit 4, versus qualification
pass exit 0 or block/failure exit 1). Every diagnostic summary records the exact
runner source manifest/hash. Error log lines associated only by an enrolled
location boot are labelled
`location-context`, rather than claiming session attribution. The boot line's
`directory` field must equal an enrolled location exactly; a prefix does not
match.
The usage/cache fixture uses a 32,768-token mock context to measure its scripted
tool steps without triggering automatic compaction first. L7's separate mock
fixture retains its small context. The first mock-only usage diagnostic showed
`compaction.failed` with "Compaction summary did not match the required template"
at the former 4,096-token context; its canned tool/final response is not a
compaction summary. For L7, the mock recognizes the pinned initial-summary and
checkpoint-update prompts and returns the template's Objective, Requirements,
Decisions, Work State (Completed/Active/Blocked), Next Move, Relevant Files and
Important Context headings. Normal requests keep their ordinary tool recipe.
The template starts at byte 145,633,783 of the pinned binary, with native
validation at byte 145,639,418. Mock-only error/log exports run before cleanup and again
after a proven stop, so the final export includes the vendor logger's flush.
Root removal uses the current `stop_result` process/lock/pgrep proof even if
native diagnostic retention subsequently fails. That diagnostic failure is
reported separately and still blocks qualification. Every new start/stop
invalidates an earlier stop proof, so it cannot remove a later live generation.
Every native case-session message and part is retained as a closed diagnostic
projection linked by `sessionID` and message sequence: role, part type, native
built-in tool name (otherwise `other`), tool status, finish reason, fixed E34
error name (otherwise `other`) and token counts. The closed error-name set also
includes the SessionV1 and AI SDK classes found in the hash-verified 2.0.22
executable. Retain numeric `statusCode` and Boolean `isRetryable` when present
in the error or its `data`, without response bodies or headers. The E8 `streaming` tool state
maps to `pending`; an unavailable status/count remains null. Unknown part and
finish labels become `other`. Text, tool arguments, tool output and paths are
never retained in these projections. Read-only message snapshots precede
cleanup, preserving case evidence even if cleanup fails; after successful
cleanup the final native export includes the settled projections. Message and
part exports retain the existing byte/row bounds and a 65,536-part bound.
Public-free helper readiness allows 120 s for the model to produce its tool
call; loopback mock helpers and other owned readiness facts retain the 30 s
bound. Both waits check identity and signals each poll and clip to the current
phase deadline. The cancellation helper's barrier remains 180 s after readiness
and the prompt requests a shell timeout of 180,000 ms from tool launch. These
bounds outlast the immediate cancel point and its bounded acknowledgement and
cleanup; the model-readiness wait does not consume the running helper's barrier.
For every admitted public-free case turn, retain a closed timeline linked by
VIA session/turn and native `sessionID`, with elapsed milliseconds from CLI
submission dispatch: first assistant message, first tool part, verified helper
readiness, and native terminal. The pinned E8 `session.step.started` creates the
assistant message; `session.tool.input.started` creates its tool part. Timings
use the owned SSE observer's local monotonic receipt time, not vendor clocks,
and the verified helper observation. Only events after the exact owned input's
delivery and before the next delivery/terminal count, from the same owned
vendor generation. Missing milestones remain null; these diagnostics never
pass a gate. Preserve accumulated observations across event-capture resets and
export before and after cleanup, including blocked cases. Retain no message,
tool input/output, path or exception text. The timeline count is bounded by
the sum of the phase public-turn ceilings.
On a helper-barrier timeout, retain only folder/readiness-file presence,
whether readiness was seen and whether a non-ready file was seen. Failure to
retain that evidence preserves the timeout and marks retention uncertainty.
Each helper catches runtime exceptions and atomically writes `ready:false`
with its fixed exception class (otherwise `other`), errno name if available,
and step: initialization, fork, session, identity, readiness, protocol, barrier,
release or complete. No exception message or path is recorded. Release-thread
exceptions use the same writer; a failure latch prevents a later ready record
from overwriting the failure. After recording failure, the helper writes only
`VIA fixture helper failed` to stderr and exits with status 1; no traceback or
exception message reaches the shell or provider. The barrier timeout exports only that closed
projection, including when the helper has already exited; it proves no spawn
or ownership. A snapshot observer retains the projection before blocking.
No failed helper attempt causes an automatic model re-ask.
The usage-cache mock retains each request's closed model/stream/tool-presence/
message-role shape and its response status, completion/chunk shape, scripted
built-in tool name, finish reason and served usage/cache counts. No content,
arguments, header values or credentials are retained. These diagnostics are
exported after owned handlers stop, even when the case or cleanup fails; they
are not qualification or spending proof.
Native session-ID readiness uses C1 §3.7's session state `active`, distinct
from the active turn's `running` state. An active, admission-open session with
no native ID is pending under the existing ownership-verified readiness
deadline; a string ID with false verification still blocks immediately.
Before dispatch, an admission-open `idle` or `active` session is also pending
only when `active_turn` is null and `turns` identifies exactly the current
receipted turn as `queued` (C1 §§3.2, 3.7, 7.2). Live acceptance pins then wait
for that turn's `running/submitting` to become `running/accepted`; a queued
`active_turn` is not a C1 state. Closing, ended or ambiguous evidence blocks.
Each poll re-verifies ownership and obeys the phase/readiness deadline.
Reply diagnostics retain both closed state fields without message content.
CLI transport bounds allow default `cancel --wait`'s 10 s acknowledgement
window and 60 s cleanup window, plus the existing 10 s reply margin. Close
allows the CLI's default 10 s deadline plus 30 s terminal allowance and the
same margin; a foreground spawn uses the reviewed 180 s wait ceiling plus
that margin. Every bound remains clipped to the phase deadline; timeout never
resends a mutation. Typed envelope checks distinguish nullable `unavailable`
provenance from the three C1 scopes and require a nonnegative `revision`.
Close checks its used members (`session_id`, closed state, turn-address list,
cleanup); Store-derived close replays may omit the unused `leftovers` member,
so its omission proves no cleanup or leftovers property.
The public cancellation prompt names the exact project-relative command
`/usr/bin/python3 .opencode/tool-helper.py`; no private absolute path is sent
to the public provider. The hash-verified 2.0.22 embedded source defaults
`Shell.create`'s cwd to `Location.directory` (byte offset 145237309); the shell
tool forwards its optional `workdir` as cwd. Thus the default is the case's
session/project location (§5). Its foreground timeout defaults to 120,000 ms
(offsets 145733777 and 145738014); the prompt explicitly requests 180,000 ms
in the foreground. The helper's own barrier lasts 180 s, and cancellation
follows the bounded 30 s readiness wait without another model request.
The pinned shell launches detached (offset 145237865). A helper already
leading its own session preserves that session; it calls `setsid()` only
otherwise, avoiding `EPERM` before publishing readiness. Offline fixtures
cover both an already detached shell and a helper that creates its session.
For that cancellation session only, native shell-part projections additionally
retain two Booleans: `command_equals_expected` and `mentions_tool_helper`.
These compare E7's `state.input.command` in memory; command text is never
retained. Other public-free prompts ask only for fixed replies or conversation
recall; they require no fixture discovery. Mock scripts remain unchanged.
The minimal PATH links the exact checked system `rg`; fake LSP/local helpers
avoid vendor installs. Inventory still covers all private HOME/XDG, namespace
and fixture `.opencode` roots. Credential files remain existence/mode only;
package/binary additions still block except the reviewed exceptions below.
Inventory skips an ENOENT/ESRCH entry only when the exception's filename names
that exact entry. Loss of the pinned executable, a template dependency or an
unidentified file inside an acceptance check blocks rather than hiding a binary.

**Qualification inventory amendment (owner, 2026-10-07):** OpenCode 2.0.22's
Bun executable extracts multiple embedded runtime objects as its native
modules initialize. This exception allows no downloaded code: the accepted
bytes must already be part of the pinned, hash-verified executable.
It applies only directly inside the exact TMPDIR handed to an owned private
vendor serve or version-probe launch, under the verified private daemon recipe
or L11 direct launch. The candidate must be a regular file owned by VIA's uid,
with link count one and no symlink. Its name must match
`.bun-<uid>-<16 hex>.(so|node)`, with the uid equal to VIA's uid.
Each run verifies the pinned executable SHA-256
`32cf5aa0a69a650e36277e3315d189835ddc79fb9aa1d0aef5025be5af5ad122`.
Before accepting an object, a bounded search must find its exact bytes verbatim
in that executable, returning the observed offset. The executable and object
are each bounded to 256 MiB; the search uses 1 MiB windows with a prefix overlap
of at most 255 bytes, at most 1,024 full candidate comparisons and a 30 s bound
clipped to the enclosing phase/bootstrap/observation deadline. Stable file
identities are checked throughout, and the executable stays immutable through
the final rehash. Hash verification and search-offset caches never cross runs;
an offset reused within one run is rechecked against the exact candidate bytes.
Accepted extractions are evidence labelled `embedded runtime extraction`,
with Bun name class, vendor-private path class, serve/probe TMPDIR provenance,
size, SHA-256 and offset; they never count as a passed gate. The three observed
objects remain sanitized test fixtures containing only sizes, hashes and offsets,
not executable bytes. All registered states' vendor
trees remain inventoried, including earlier namespaces and version probes.
Any other new or changed binary, another copy outside those handed-off
TMPDIRs, nested copy, name/uid mismatch, bytes absent from the pinned executable
or unverifiable ownership still blocks.

**Qualification inert Git template amendment (owner, 2026-10-07):** OpenCode's
private snapshot Git repositories copy the system Git templates at initialization.
An inventory executable is accepted only as a regular, uid-owned file with link
count one, no symlink, directly inside such a repository's `hooks/`, below a
registered private vendor snapshot root. The name must end in `.sample`; Git
never executes these inert sample names. Preflight resolves the template directory
from the verified system Git, hashes each same-named template, and verifies a
private default Git initialization produces exactly those bytes. Unresolvable
defaults block preflight. On older relocatable Git builds, the compiled
`share/git-core/templates` suffix and builtin exec-path prefix resolve the default;
the copied-byte proof confirms it. The manifest is bounded to 128 files, each
at most 1 MiB, and each synchronous Git command to 10 s. The private probe's
children are reaped before its directory is removed. Neither OpenCode's nor
VIA's environment changes; no `GIT_TEMPLATE_DIR` override is used.
Each candidate is verified byte-for-byte against the preflight template, with
stable file identity checks. Evidence records the resolved system template dir,
per-file hashes, and each `inert git template copy` with name, size and SHA-256;
these records never pass a gate. A non-sample hook, changed byte, no matching
template, symlink, hard link, copy elsewhere or outside the private snapshot
roots still blocks. All other package and binary controls remain in force.

L14 persists a stopped daemon's identity before SIGSTOP and verifies pid plus
start ticks before SIGCONT, including recovery on the next runner start. Missing
recovery parents are created privately without changing existing common
parents. A definitively exited old identity clears its journal with a record
and no signal; a reused pid never authorizes signalling its new identity.
SIGINT, SIGTERM, SIGHUP and SIGQUIT are deferred through continuation and
cleanup. Run under tmux or nohup; SIGKILL cannot run cooperative cleanup.
Providers are shut down in `finally`, even if process cleanup fails. A
death sample can also be caused by SIGPIPE on stderr; the runner records this
limitation, rather than claiming a unique signal cause. OC03 proves only that
history still exists. Inheritance is frozen by daemon configuration: requested
states use fresh private daemons, two locations with the same fixed inheritance
share one server, and the cross-request same-server case retains OC02 fake
proof. No daemon reload command or new per-request CLI setting is introduced.
On a 2.2.x pin both `config` fixtures also set
`experimental:{schedules:true,artifacts:true}`. For each fixture's default
request, the case checks five things. `/api/config` at the location must
show the project document enabling both, and the last document with an
`experimental` object (2.2.x's rule) setting both false. `POST
/api/experimental/schedule` for the session must answer 403
`ForbiddenError` with 2.2.5's fixed "disabled" message. `GET
/api/experimental/artifacts` must answer the same. The mock provider must
have been offered tools. None of the offered tool names may contain
`schedule` or `artifact`. That check reads top-level tool names only: 2.2.x
offers `codemode` functions, which include the schedule and artifact
tools, behind the one top-level `execute` tool (`core/src/tool.ts`), so their
absence there does not show they were unregistered. The evidence that both
features are off is the effective `false` and the two exact 403 answers. On 2.0.x the case records that there is nothing to
turn off. The anchor case then requires that no persistent-PTY daemon
registered under any VIA state root (§13 L14).

A configured fake LSP receives a custom fixture extension and an attempted
native file-read tool call through the mock provider. Served config, the actual
read attempt and mock receipt establish the probe; a bounded absence of its
spawn marker records
`lsp: not offered by pinned <version> (read trigger; 5 s readiness window)`,
`<version>` being the selected pin's.
That exception skips only L5/L14 LSP checks. A positive probe requires a read and observed LSP spawn
in the L5 fixture and each L14 LSP sample. Missing read-attempt evidence blocks
the probe. Other lifecycle points come from observed process/API/config evidence. An absent
reload/disposal API is a labelled limitation; an offered but unsampled path
cannot pass. Synthetic compaction and cache observations carry the `FAKE` label.
The current runner defers L1 collision observations, L6 alternate field forms
and L12 other shapes until a bounded trigger exists, without turning an empty
observation into a pass. The summary lists these declared deferrals alongside
L10, counts all four separately from record-only observations, and keeps any
recorded deferral reason. This count does not change the verdict.

Each turn keeps the supported `full` bound: C1 advertises only `full` (§5), so
this runner cannot select a narrower network bound without a separate public
contract change. Incremental phase records survive a later infrastructure
failure, with the same password/bearer checks as the final evidence sink. SSE
handshakes use a bounded timeout; accepted streams clear that socket timeout
and retain the absolute phase watchdog.

On a qualification catalogue decoding block, or a spending-guard refusal
after a catalogue read, retain a `catalog-block` record projected from the same
`GET /api/model` reply used by the check. It names the checked provider/model and evidence-relative location,
HTTP status, allow-listed provider/model IDs, numeric cost fields and fixed model
statuses. It distinguishes an absent model, unverified prices and explicit zero
prices. Missing prices remain unavailable and never imply free. URLs, headers,
settings, tokens and vendor error text are discarded; known password, bearer and
synthetic forms are redacted even in identifier fields. This record diagnoses a
refusal and never admits spending or counts as a passed gate.

Every qualification block while evaluating a vendor or VIA reply retains a
`reply-block` record through one shared diagnostic projector. HTTP config,
integration, catalogue, session, message, OpenAPI and `/api/info` replies, CLI
stdout/stderr and native SSE events enter it before schema or verdict checks.
Rejected redirects and consumed partial HTTP/CLI replies are included, labelled
incomplete. A stream handshake records status without reading its body. The
record retains byte count/hash, status, allow-listed IDs, fixed enums, numeric
fields and loopback origin classes (`host:port` only). URLs, paths from replies,
headers, credentials, bearer handles and arbitrary vendor text are discarded;
known protected forms and fresh private-field values are redacted even when
mirrored into IDs or across foreground spawn's receipt/envelope lines.

Diagnostic traversal is bounded at 16 MiB of consumed reply, 2,048 nodes,
depth 12 and 64 collection items; each projection is at most 64 KiB. Exceeding
a projection bound records explicit truncation and no projected values. Up to
32 scoped/recent projections accompany the sanitized blocking reason and its
case/phase/verb. A recent-context association is labelled, rather than claiming
one reply caused the block. Phase/summary blocking records link the retained
file; failed retention preserves the initiating block and marks retention
unavailable. Projection exceptions produce a fixed `projection_failed` record
without replacing a transport result or its original block. Non-string origins
are unverifiable; identifiers admit at most the single provider/model slash.
CLI routes use fixed verbs or `unknown`. Blocking reasons are screened against
password, bearer and synthetic forms. SSE observers stash sanitized failure
context in memory and only the main thread writes it, including during cleanup.
Transport captures carry `identity_verified: false`: they precede the post-read
ownership verification and are never identity proof. This evidence never admits
spending or counts as a gate pass.

The qualification observer treats an HTTP 200, decoded catalogue as pending
when empty or when an approved checked model identity is absent: provider loading can
publish several staged updates. It repeats the location read 200 ms apart
(§2.2), within one 30 s readiness deadline clipped to the enclosing phase or bootstrap deadline,
re-verifying owned PID/start-ticks and Host generation before and after each
read. A present model proceeds immediately to the unchanged explicit-zero
price check; missing or nonzero prices block at once. Schema errors, ownership
changes and absence at deadline expiry block, with the last sanitized catalogue
record retained. Reset the diagnostic observation before each read so a failed
read does not present the previous poll as current. An unapproved identity sets
the spending stop latch and blocks immediately, before acquisition or a catalogue
wait; only the frozen public-free and fixture-mock identities may wait. Read
integration facts after catalogue and effective-config readiness, immediately before admission.
This observation wait admits no
model request and does not change §5's fresh, no-retry effort check in VIA.

After the runner writes a fixture config, its effective-endpoint observation
may wait only while the served provider map is empty or exactly matches the
previous fixture map verified for that location and owned process generation.
Compare the same provider IDs and owned loopback host:port; an unverified prior
map cannot justify a retry. Poll the config read 200 ms apart within the existing
30 s readiness ceiling, clipped to phase/bootstrap deadlines, checking signals
and re-verifying PID/start-ticks and Host generation before and after every read.
Any other map (including an unknown provider, foreign/non-loopback endpoint or
third port) blocks immediately. Schema errors and explicit selector drift still
block immediately. The expected map proceeds only with all frozen selectors
verified; reaching it clears the reload allowance. Deadline expiry blocks with
the last sanitized reply retained. Read integration after both catalogue and
effective-config readiness, immediately before the spending guard. This wait
admits no model request and requires no config.updated event as proof.

**Qualification mock admission amendment (coordinator, 2026-10-07):**
Derive the preflight request ceiling from its actual turn pattern: one labelled
bootstrap plus each repository sentinel, times the observed two requests per
mock turn. The current three sentinels yield eight mock requests and zero
public requests. The bound deliberately allows one preflight daemon generation:
an idle exit within preflight requires another two-request bootstrap charged
to the same eight-request ceiling, which can block that phase. The runner does
not replenish or enlarge a phase ceiling when a daemon restarts; later phases
use their existing finite ceilings and count every re-bootstrap request.
Persist each sentinel's received count even if its turn blocks;
the bootstrap has its own labelled receipt. A sentinel receipt explicitly
includes any re-bootstrap traffic during its spawn and records that bootstrap
count, so it is not a pure sentinel-only request count. Receipt publication
failure has a distinct `mock_receipt_failed` flag and never replaces the first
block or claims a reply-retention failure. Refresh the HTTP phase deadline
before every admission read, including when a generation survives a phase.
After stopping providers, retain
the aggregate physical received count, including rejected requests, rather than
reporting it unavailable. Crossing the derived ceiling still sets the stop latch
and blocks. Receipts and the bootstrap are diagnostic records, never gates.

**Seams mock ceiling (coordinator ruling, 2026-10-10):** the seams phase's
physical mock-request ceiling is derived like the preflight, hostile and anchor
ceilings, not fixed. Each case contributes its own physical requests plus the
re-acquisitions it causes, at two bootstrap requests each; the phase adds one
initial acquisition (2) and the fixed margin (2):

| Case | Own requests | Re-acquisitions | Total |
|---|---|---|---|
| write_cancel | 6: two setup turns (primary and title), the partial prompt stopped at its body prefix (0), the response prompt's tool step and interrupted continuation (2) | 2: each mode's cancelled generation drains and retires | 10 |
| foreign | 11: setup 2, foreign tool step and continuation 2, successor 1, near-limit inbox 6 | 2: seeding stops VIA, and the cleanup successor starts another generation | 15 |
| transport_loss | 4: setup 2, tool step 1, post-loss continuation 1 | 1: the loss retires the generation | 6 |
| identity | 3: first turn 2, reopen 1 | 1: idle retirement's successor | 5 |
| error_shapes | 57: up to three attempts of rate_limit (1 + 10 retries, two titles: 13), quota (3) and context (3) | 9: at most one per shape turn | 75 |

The deferred collision, forms and other rows make no request. The ceiling is
115 requests. The own counts match the observed requests in diag-all-final-4
and the earlier identity and error-shape diagnostics; the 32-request ceiling it
replaces was exhausted by the identity case's re-acquisition. The mocks are
local and free; the ceiling bounds runaway behaviour, and the margin stays
small. A runner test counts each seams case's model-capable call sites,
multiplied by its literal loop bounds, and fails when that pattern changes
without its declared budget. Every other spending rule is unchanged: any
request beyond the derived ceiling latches the stop and blocks.

**L4 retry-budget derivation (2026-10-08):** The pinned binary's primary retry
schedule at byte 145,631,595 allows ten retries (eleven attempts), with nominal
delays 2, 4, 8, then seven 10-second waits and 0.8–1.2 jitter (at most 100.8
seconds total scheduled delay). Local fixtures supply no retry hints; the
vendor otherwise caps such a hint at 15 minutes. HTTP 500 is retryable;
authentication 401/403 is not. Invalid provider output is retryable only for
`incomplete-stream`; transport errors generally retry, with only three retries
for timeouts. Native title generation makes at most two separate attempts
(selected model then primary fallback when the model references differ), with
no title retry schedule; this accounts for thirteen observed physical requests
in a retryable hostile fixture.

Malformed fixtures now deliver a delimited invalid SSE JSON event; oversized
fixtures exceed the pinned provider parser's 10,485,760-character pending-event cap
(the fixture is ASCII, so its byte count is identical)
(byte 144,448,787) without a delimiter. Both produce nonretryable native decode
or size failures instead of only an incomplete-stream failure. Reserve per
provider its allowed primary attempts, two title attempts, two bootstrap
requests and a fixed two-request margin: seventeen for HTTP 500 and truncated
transport, seven for malformed/oversized and authentication. The eight L4
providers sum to `2 × (17 + 7 + 7 + 17) = 96` physical requests with zero public
admission. Per-provider and shared phase latches both enforce these ceilings;
phase deadlines still apply. VIA's separate 1 MiB malformed/oversized HTTP/SSE
matrix remains fake OC12b proof. These are finite fixed-fixture bounds, not a
general bound on user-supplied retry hooks.

**Mock-fixture control corrections (2026-10-08):** L2 keeps the original
HTTP exchange paused through the observation: releasing it first can let the
vendor finish normally. Its positive drain proof has a phase-clipped 40-second
ceiling (30-second prompt HTTP deadline, three-second exit classification,
five-second retirement and two seconds fixed margin), verifies vendor/anchor
absence and committed Host retirement, and then discards the old SSE client.
The near-limit reopen fixture cancels its unsent held claim and verifies
`cancelled` with quiescent cleanup before restarting. Crash recovery would
leave an `unknown` predecessor and C1 P6 would correctly cancel the successor
before native reopen, so it cannot test this adapter cleanup path.

The never-ask fixture's project plugin requests `ask` only for an actual
scripted child shell action; VIA's rejected native permission reply must be
observed. The marker control kills the verified vendor alone, preserving the
anchor's control channel so Host can positively report server loss; L14 still
kills the anchor alone. A matching entry in Host's incomplete leftover report
is positive evidence for that particular process, while incompleteness still
qualifies the full set and cannot prove absence. The LSP probe joins the read
tool's started/called/success events by session, assistant message and tool ID;
the called event itself has no tool-name field. Configuration is read from
the served top-level config array.

The missing-ID control verifies a native 404 after acquiring the successor,
then checks the mock fixture's served configuration, catalogue and integration
without demanding readback from the deleted session. Only its exact resume
command receives the metadata refusal fence; every provider request during
that control is rejected and latches a hard stop. The native-session baseline
is taken after bootstrap, so bootstrap sessions are not replacement sessions.

L14's maximum implemented mock budget is derived separately: fourteen fresh
points each reserve two bootstrap, two primary/title and two successor
bootstrap requests; `tool_after` and the two LSP reads add three requests;
the retained L9 successor adds two; a cold capability probe adds six; a fixed
two-request margin yields `14 × 6 + 3 + 2 + 6 + 2 = 97`. Unoffered points
remain limitations and consume no requests. Every physical request counts.
L9's existing 32-request ceiling covers sixteen primary calls, eight fresh
session titles and two bootstrap calls (26), with six remaining; successful
resumed sessions do not generate a new title (pinned bytes 146,057,477 and
139,304,790). A fail-I/O transport seam has no pause to release; its helper
still receives cleanup independently.

L8's quota mock uses HTTP 400 with the recognized `insufficient_quota` error
code. The generic label `quota` is not recognized by the pinned provider
classifier (bytes 144,457,358 and 144,459,955) and produces
`provider.invalid-request`; the recognized code produces `provider.quota`
(byte 145,110,279). HTTP 429 is reserved for the separate rate-limit control.

L9 reserves the last 30 seconds of its existing 20-minute phase for final
snapshot and generation proof. Sampling consumes the earlier bounded window;
its elapsed duration is recorded. This prevents the phase watchdog from
closing SSE at the same instant the final snapshot is read. Neither the
phase deadline nor model/request ceilings increase.
Its scripted shell call explicitly requests 1,800,000 ms, matching the
30-minute helper barrier and outlasting sampling plus the first L14 sample.
The pinned foreground shell default is only 120,000 ms (bytes 145,733,777
and 145,738,014); omitting the timeout lets the shell finish long before L9.
The held turn also explicitly sets VIA's positive per-turn `idle_ms` to
1,800,000 (C1 §3.2); its silent helper otherwise hits the 600,000 ms default
before the sample ends. The normal wall deadline and phase ceiling remain
unchanged. This qualifies the intentional bounded fixture, not an idle
deadline exemption.

An inventory mismatch retains up to 128 closed difference rows: root index,
hashed relative name, size and content hash, fixed name class, executable/ELF
flags, uid/link facts, registered-TMPDIR and Git-template/marker booleans.
It retains neither unknown local names nor file content and does not change
the admission rule. Omitted rows are counted.
The L14 descriptor scan inspects every readable same-uid process. The anchor,
server and all descendants must be fully readable. An unreadable outsider may
be excluded only when its verified start ticks strictly predate the first
verified server generation and it is outside every registered anchor/server
tree. The runner conservatively also requires birth before the runner itself,
so an unreadable process born during the run blocks. Birth boundaries and owned
roots remain fixed across generations and namespace rotations. Exclusions
record PID, start ticks, fixed comm class and errno, as record-only findings.
Unknown ancestry or liveness blocks; pidfd-proven absence can be skipped.
A process directory disappearing before the uid snapshot is absent; a reused
PID is rescanned once using the replacement identity, never omitted. That
includes a replacement first noticed by the liveness check after a read error:
liveness `False` is re-read, and only a saved identity that is gone, not
replaced, counts as exit. A second identity change blocks. A `lock:` line
matches only when its parsed `MAJ:MIN:INODE` field equals the complete device
and inode of `server.lock`, never a substring; a `FLOCK` line without exactly
one such field blocks. Readable outsiders
holding the lock always fail: the first verified non-anchor `FLOCK` line is an
immediate, irreversible case failure (`lock-scan-escape` record). A later read
error, exit, exclusion or rescan of that process cannot discard it, and every
later scan in the run fails the same way. Each scan checks the phase deadline
(clipped to 60 s) and deferred interruption before every process, descriptor,
liveness and ancestry read and recheck, including historical classification's
`comm` read and final verifications, and again before it returns an exclusion,
an absence or exit disposition, or success. All of these count toward 500,000
reads; a scan that cannot finish blocks.

L11 seeds the registered loopback mock integration, not an unknown integration
ID: pinned `Integration.list` enumerates registered integrations (byte
144,986,350), while credential creation alone does not register one. The
namespace's persistent fixture config registers the mock before the direct
seed server starts, so both that server and the subsequent VIA-owned server
see the same integration. The integration read before credential creation must show no connections;
the read afterwards must show exactly one new `oclive-mock` connection with
`type: credential` and `label: VIA synthetic fixture`. Any pre-existing,
additional or differently labelled connection blocks. The synthetic value must
be absent from the raw response and from its decoded values, under the same
representation-aware check as mock diagnostics. No model request is
admitted in this phase.

Cleanup's embedded-runtime provenance checks retain their own bounded search
window after a phase expires. Expired admission and observation deadlines do
not disable cleanup or extend any model-capable request deadline.

The pinned binary exposes the promise plugin permission `evaluate` hook at
byte 146,023,383; the evaluator invokes it at 145,097,933. The shell permission
action is `shell` (constant at 145,733,769), not `bash`. L5 requires at least
one actual child ask correlated with VIA's rejected native permission reply;
denied actions without an ask cannot pass this gate.

The private binary/package inventory validates every supplied root and scans
only the outermost roots, counting each entry once when namespace and vendor
roots overlap. Its 100,000-entry bound remains unchanged. A helper the runner
writes into a fixture during a live L14 turn (the `tool_after` and shell
points) is admitted only when it is the single difference, at its exact path
and with the hash of the content the runner wrote; any other difference still
blocks. A block raised after the cleanup stop request is retained, but the
process and lock absence proof still runs, so the run root can be removed.

Mock-only error projection accepts a stored message up to the existing 16 MiB
native-message input bound, while retaining at most 1 MiB of redacted error/log
text. Near-limit fixture text is discarded, never exported. Bootstrap records
retain only the terminal state and fixed failure class; observer bound records
retain line/frame/prior-data/total byte counts and line-completion Boolean.
An oversized owned SSE frame's event facts keep a key name only on a reviewed
schema path: the envelope (`id`, `type`, `durable.seq`, `data.sessionID`), the
fields VIA's own event decoder reads for that event type, and
`session.step.ended` `files`. Every other dictionary key, at any depth and in
any unknown event type, is recorded as `*`.
These diagnostic records do not change VIA's 1 MiB SSE line/event contract.

## 14. Owner questions and revisit items

Decided (owner, 2026-10-06): transient receipt of project provider
credentials is a narrow, owner-approved exception to invariant 1. OpenCode's
`/api/model` and session model replies may carry a project's provider
credentials; VIA receives them transiently, decodes only the allow-listed
model fields (§4.3) and never logs, stores, returns or keeps them.

Decided (coordinator, 2026-10-06): OpenCode vendor error text is dropped;
envelopes and evidence keep only the vendor's error type and the status
(§4.3, §7.3, §8).

Decided (coordinator, 2026-10-06, critical review round 2): an OpenCode
connection captures no payload bytes (§4.3, runtime §4); effort is
checked in `run_turn` against a fresh location catalog, with no
location-dependent `check_turn` preflight (§5).

Decided (coordinator, 2026-10-06, critical review round 3): the server
cannot outlive its anchor, and the lock is the anchor's alone (§3.2). The
earlier fence made VIA's safety depend on the server keeping an inherited
lock descriptor, which forced version qualification before launch, whose
pre-launch probe brought its own races (an in-place overwrite between
probe and exec, probe supervision after anchor death, cached probe
timeouts). The new rule depends only on the kernel's parent-death signal
and an anchor-side predecessor check, so the pre-launch probe, the probe
root, launch through a pinned descriptor and the lock-retention gate are
withdrawn; version admission returns to the handshake (§2.2, §12).
Making the option universal for every harness is a possible follow-up,
not first-release work.

Decided (coordinator, 2026-10-06, critical review round 4): the threat
model (§3.2) treats the vendor binary as the user's non-hostile software;
a binary that deliberately defeats supervision is out of scope. The exec
entry writes the server record before OpenCode executes, so every server
that ran is named; another PID namespace on the same boot is uncertain
and refused; an exited, unreaped server counts as gone. OpenCode's stderr
is never persisted (§4.3). A best-effort version check runs before the
data root is touched (§2.2); it is not a safety mechanism, and an
upgrade race between it and the server's exec is accepted.

Decided (coordinator, 2026-10-06, critical review round 5): only the live
lock holder writes the server record, and no child executes OpenCode
until its record is written (§3.2), because the kernel closes an exiting
anchor's files before it signals its children, so a child's own write
could land after a successor took the lock. VIA runs unprivileged for
OpenCode.

Decided (coordinator, 2026-10-06, critical review round 6): the child
learns its record is written by reading `server.lock` itself (no
inherited descriptor, which safe Rust cannot adopt); a predecessor's exit
is proved exactly by a validated pidfd's poll, replacing the sampled
zombie rule; the credential precondition checks every user and group ID
and the capability sets.

Decided (coordinator, 2026-10-06, critical review round 7): the
predecessor's identity is checked before `pidfd_open`, so a pid reused as
another process's thread is not mistaken for the server; the fence
assumes the server never executes from a non-leader thread (qualified by
L14), and a server that does is fenced by the record and named in the
refusal for the user to stop (§3.2).

Decided (coordinator, 2026-10-06, Host critical review): the server
record holds the writer's time namespace, and a record from another one
is uncertain, because start ticks carry the reader's time-namespace
offset; a missing `/proc/<pid>/stat` is not proof of exit (`hidepid`), so
only other start ticks, `pidfd_open` `ESRCH` or a readable pidfd prove
it; a privilege-gaining exec in the server's chain is an accepted limit,
fenced by the record like the non-leader exec; VIA's state directory
and executable must be on a local, responsive filesystem (§3.2; runtime
§5).

Decided (owner, 2026-10-06, bead via-4sw.3): one OpenCode server for all of
VIA, one private namespace with project configuration always on; a request
to turn off a category only the project switch controls is `unknown` with
`config_switch_unverified`, never a second server (§3, §4.5); private VIA
data and the free anonymous provider profile; the one-live-server fence
stays across daemon restarts (§3.2); `vendor_args` refused (§2.2). This
supersedes **Q2** below and decision C-1 of the C2 gap report.

Decided (owner, 2026-10-06, critical review Blocker 1): OpenCode runs only
versions in `checked`, those that passed every gate; any other version is
refused (`handshake_refused`) before any server is published, even with
a compatible handshake. This differs from C2 §5's warn-and-run rule for
the other harnesses. Since critical review round 3 the reason is that an
unchecked version's protocol and behaviour are unqualified on the one
server that carries every OpenCode session, no longer that the fence
depends on it (§12).

Decided (owner, 2026-10-06, critical review Blocker 2): project provider
configuration applies; it is the user's own project configuration
("disable nothing"), and the free anonymous route is only the default
where a project sets no provider. VIA never logs, stores, returns or puts
in evidence any provider key, header or endpoint secret (§4.3).

Decided (owner, 2026-10-06, review finding 5): `on` keeps C2 §6.2's
meaning for every harness. Because only the project-level part of the
user's configuration applies (user-level sources are private and empty),
instruction files and skills requested `on` are `unknown` with
`config_switch_unverified`; requested `off` is unchanged (instruction
files `unknown`, skills `off` by the deny rule) (§4.5).

Decided (owner, 2026-10-05): **Q2** (superseded 2026-10-06), the project
switch follows instruction files; **Q10**, an
unknown request effect drains and restarts the server generation, stopping
any unowned execution after unrelated turns finish (§8); **Q11**, relaxed
credential check (§4.3).
Earlier questions were accepted as proposed (history file).

**Revisit after the release** (owner, 2026-10-06; not first-release work):

| Item | Revisit |
|---|---|
| R1 user configuration | Use the user's own OpenCode configuration and providers instead of VIA's private, empty user-level sources and the free anonymous profile |
| R2 user service | Attach to the user's own OpenCode service; invariant 11 (own vendor servers) would need the owner first |
| R3 passthrough | OpenCode `vendor_args` (§2.2); the design (for example a server and data root per argument list) is a future architecture choice that needs an owner decision |

## 15. Contract amendments (record)

The amendments this packet proposed to C1 (`via-api-v1.md`), C2
(`adapter-contract.md`) and the runtime contracts (`runtime-contracts.md`)
were integrated into those contracts on 2026-10-05; the contracts are now
authoritative, and the full amendment text is kept in
`scratchpad/execution/opencode2/history.md`.

After the critical review (2026-10-06): C1 P13 (both rows),
`version_status` and `allow_untested`; C2 §5's version rule and effort
validation.

Critical review round 2 (2026-10-06): runtime §4 (`Capture::Off`) and
§8's payload row; C2 §5's OpenCode effort exception; C1 §9; the
invariant 1 exception in `.repo-context/invariants.md`.

Critical review round 3 (2026-10-06): runtime §5 (`die_with_anchor`, the
exclusive launch lock kept close-on-exec, the predecessor record; round
2's `PinnedProgram` and version probe withdrawn) and §5.1's ARM text; C2
§5's OpenCode version exception; C1 P13 (both rows).

Critical review round 4 (2026-10-06): runtime §4 (`StderrCapture::CountOnly`
beside `Capture::Off`) and §5 (threat model line, the exec entry's server
record, the namespace and zombie rules, `version_probe`); C2 §5's
OpenCode version exception (the pre-launch check).

Critical review round 5 (2026-10-06): runtime §5 (the anchor writes the
record; `PrivilegedVia`) and §5.1's shared-server stderr note.

Critical review round 6 (2026-10-06): runtime §5 (the exec entry polls
the record by path, with no descriptor passed; the pidfd exit proof; the
full credential check).

Critical review round 7 (2026-10-06): runtime §5 (identity before
`pidfd_open`; `PredecessorAlive { pid }`; the non-leader exec limit).

Host critical review (2026-10-06): runtime §5 (the record's time
namespace; a missing `/proc/<pid>/stat` goes on to the pidfd; the
privilege-gaining exec limit; the filesystem requirement;
`AcquiredProcess.vendor_pid` through Wire as an `Option`).

Rev7 (2026-10-06) made these edits in place: C1 P11 and its §Decisions
row, and the §9 password note (one server for all of VIA; reach of a
recovered password); C2 A8, the §6.2 process-shape and
inherited-configuration cells, and the §6.3 OpenCode row; runtime §5
(the exclusive launch lock, its `PrivateProcessSpec` field and
`Configure`), §8's OpenCode server row and ownership note (no OpenCode
`owner_server` label).
