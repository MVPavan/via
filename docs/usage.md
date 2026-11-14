# VIA user guide

This guide covers VIA 0.1.1. The authoritative contract
is the public API, [C1](specs/via-api-v1.md); this guide describes how the
`via` CLI exposes it.

- [Install](#install)
- [Prerequisites](#prerequisites)
  - [Pi setup](#pi-setup)
  - [OpenCode models and providers](#opencode-models-and-providers)
- [Concepts](#concepts)
- [The daemon](#the-daemon)
- [Harnesses, routes and models](#harnesses-routes-and-models)
- [Bounds](#bounds)
- [Background and foreground turns](#background-and-foreground-turns)
- [Verbs](#verbs)
- [Agents over MCP (`via mcp`)](#agents-over-mcp-via-mcp)
- [The result envelope](#the-result-envelope)
- [Exit codes and errors](#exit-codes-and-errors)
- [Warnings](#warnings)
- [Where state lives](#where-state-lives)
- [Configuration (`daemon.json`)](#configuration-daemonjson)
- [Known limitations](#known-limitations)

## Install

Linux x86_64 only. macOS is not part of this release.

Build from source with the toolchain pinned in `rust-toolchain.toml` (rustup
installs it on first use):

```bash
cargo build --release --locked
# binary: target/release/via
```

### Static (musl) binary

The release target is a fully static `x86_64-unknown-linux-musl` binary
([platform packaging](specs/platform-packaging.md) §2–§3). Building it needs
the musl Rust target and `musl-gcc` (Debian/Ubuntu package `musl-tools`),
because the bundled SQLite is compiled with the target's C compiler:

```bash
rustup target add x86_64-unknown-linux-musl
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release --locked -p via-cli --bin via --target x86_64-unknown-linux-musl
# binary: target/x86_64-unknown-linux-musl/release/via (static-pie, no shared libraries)
```

`scripts/build-release.sh` (run from the repository root) does this build,
checks the binary is static, runs `scripts/check-release-features.py` (no
test failpoints in the release), checks `via --version` against the crate
version, and writes `dist/via-<version>-x86_64-unknown-linux-musl` with a
`.sha256` beside it.

Install by copying the binary into a directory on your `PATH`, for example:

```bash
install -m 755 dist/via-<version>-x86_64-unknown-linux-musl ~/.local/bin/via
via --version
```

One binary contains both the CLI and the daemon.

## Prerequisites

- The harness CLI for each harness you use, installed: `claude`, `codex`,
  `opencode` or `pi`. VIA looks the binary up on `PATH` (or uses
  `harnesses.<name>.binary`, see [Configuration](#configuration-daemonjson)).
- OpenCode must be version 2 (2.0.x or 2.2.x). Its default installer and
  npm give 1.x, which VIA refuses; install version 2 with
  `curl -fsSL https://opencode.ai/v2/install | bash`.
- Claude Code and Codex use your normal login: log in to them yourself. Pi
  needs a one-time login into VIA's private Pi directory
  ([Pi setup](#pi-setup)). OpenCode uses no login at all
  ([OpenCode models and providers](#opencode-models-and-providers)).
- VIA never reads, copies or stores credentials, and it does not pass
  API-key environment variables through:
  the daemon starts with a cleared environment holding only `HOME`, `PATH`,
  `LANG`, `USER`, `LOGNAME` and `XDG_RUNTIME_DIR`, captured from the CLI
  that started it.
- `jq` is handy for the examples below; VIA itself does not need it.

### Pi setup

VIA runs Pi with its own agent directory, `~/.via/state/vendor/pi/agent`
(under `$VIA_STATE_DIR/vendor/pi/agent` if you set that), not your normal
Pi agent directory. Before every Pi turn VIA checks that directory and refuses the turn
(`submit_failed`, `handshake_refused`, naming the rule) unless:

- the directory and its parents `vendor/` and `vendor/pi/` are yours and
  mode 0700;
- `settings.json` exists, is not group- or world-writable, and holds
  `"cacheWarming": "off"` plus, at most, the keys Pi writes itself
  (`defaultProvider`, `defaultModel`, `lastChangelogVersion`, `deviceId`);
- the directory holds nothing but `settings.json`, `auth.json` (no group or
  other permission bits), `models-store.json`, `bin/` and `sessions/`, with
  no symlinks.

One-time setup, in this order (Pi would create missing directories 0755,
which VIA refuses):

```bash
(umask 077 && mkdir -p ~/.via/state/vendor/pi/agent)
(umask 077 && echo '{"cacheWarming":"off"}' > ~/.via/state/vendor/pi/agent/settings.json)
PI_CODING_AGENT_DIR="$HOME/.via/state/vendor/pi/agent" pi   # then /login, then quit
```

Check it with a small turn:
`via spawn --harness pi --model openai/gpt-6-luna --bound full --network --prompt "Reply OK"`.
VIA never writes, repairs or deletes anything in that directory.

### OpenCode models and providers

VIA runs its own OpenCode server with private `HOME` and XDG directories, so
your normal OpenCode login and `~/.config/opencode` are not used. What
works:

- **No configuration:** OpenCode's free anonymous models, e.g.
  `--model opencode/mimo-v2.6-flash-free`.
- **A project's own configuration:** an `opencode.json` (or `.opencode/`) in
  the session's project (`--cwd`) applies, including any provider and models
  it defines. VIA never logs or stores its keys.

VIA does not start its OpenCode server if a login is stored in its private
OpenCode directory (`unexpected_credential_state`).

VIA turns off OpenCode 2.2's scheduled tasks and artifacts, even when a
project's configuration turns them on. Machine-wide managed settings
(`/etc/opencode` on Linux) override VIA's own configuration, and VIA cannot
switch them off. When they exist, the result of each turn served by OpenCode
2.2 lists `managed_settings` in its `config_switch_unverified` warning.

## Concepts

- **Session**: one conversation with one vendor session, on one route for its
  life. ID `s_` + 12 characters, e.g. `s_7f3k9q2mzr4c`.
- **Turn**: one prompt and its one result envelope. Address
  `<session>/<n>`, e.g. `s_7f3k9q2mzr4c/2`. Where a verb takes an address, a
  bare session ID means the session's latest turn.
- **Handle**: a secret `h_…` token that authorizes `resume`, `steer`,
  `cancel` and `close` on a session. `via spawn` generates one and prints it
  once, in the spawn receipt (`handle`). The daemon stores only its hash and
  can never show it again, so keep it. Read verbs (`status`, `wait`, `result`,
  `list`, `events`, `logs`, `mailbox`) need no handle.

  The CLI reads the handle from, in this order: `--handle-file F`,
  `--handle-stdin`, the `VIA_HANDLE` environment variable, then
  `--handle h_…` (visible to other processes in the argument list, so prefer
  the others). `via spawn` also accepts one of these to use your own handle.
- **Root**: an owner for sessions you spawn as its children, ID `r_` + 12
  characters. It has its own handle, which also authorizes `resume`,
  `steer`, `cancel` and `close` on every session of its tree, and a
  **mailbox** that receives one notice each time a child's turn ends. A
  root runs no agent. A session of the tree can be a parent too (up to the
  root's `--max-depth`): its handle covers its own subtree, never its
  parent or siblings, and it has a mailbox for its own children.
  See [`root open`](#root-open-a-root-that-owns-children) and
  [`mailbox`](#mailbox-completion-notices).

Results go to stdout and errors to stderr. On a terminal they are readable
text: aligned fields, tables for `list`, `models` and `events`, and an error
line with its `kind` and a hint. When the stream is piped or redirected, each
is JSON, one compact object per line, exactly as documented below; `--json`
(accepted on every verb except the entry points `via daemon` and `via serve
--stdio`) prints JSON on a terminal too. Scripts that read VIA's output
through a pipe or file need no flag, but passing `--json` makes the intent
explicit. The examples in this guide show the JSON form.

## The daemon

Any CLI verb except `via daemon stop` starts the daemon automatically if none
is running. There is one
daemon per OS user, reached over a user-only Unix socket. It exits on its own
after 60 s idle (no client connected, no running or queued work, no pending
cleanup).

```bash
via daemon status        # version, pid, sessions, live servers, health, storage
via daemon stop          # refused while any session is active or closing
via daemon stop --drain  # refuse new work, let accepted turns finish, then stop
via daemon stop --force  # force-close every session with unfinished work
```

`via daemon status` example (abbreviated):

```json
{"daemon_version":"0.1.0","pid":4242,"started_at":"2026-10-10T16:37:58.589Z",
 "sessions":{"idle":0,"active":0,"closing":0},"servers":[],"health":"healthy","store_failure":null,
 "harness_processes":{"limit":8,"in_use":0,"held_unproven":0},
 "sockets":{"limit":32,"in_use":1,"refused":0},
 "socket_path":"…/via/via.sock","store_path":"…/.via/state/store.sqlite3",
 "limits":{…},"storage":{"free_bytes":…,"below_free_floor":false,"over_warn_size":false,…}}
```

`sockets` counts client connections: the daemon holds 32 at once
(`in_use` includes the one asking), and `refused` counts those turned away
for want of a slot since it started. A refusal in normal use means too
many clients waited at once; please report it.

`daemon stop` replies `{"stopping":true}` when the stop is accepted; that is
not proof the daemon has exited. `--drain` and `--force` together are
refused. The daemon reads its environment and `daemon.json` once at start: to
pick up a changed `PATH` or config, stop it and let the next command start a
new one.

Two more entry points exist for integrators: `via daemon` runs the daemon in
the foreground, and `via serve --stdio` proxies the C1 JSON-RPC protocol
between stdin/stdout and the daemon socket.

## Harnesses, routes and models

| Harness | `--harness` | Route | `--model` | Versions checked by maintainers |
|---|---|---|---|---|
| Claude Code | `claude` | `claude-cli` | `sonnet` (default), `opus`, `haiku`, or a Claude model ID passed through unchanged | 2.1.285, 2.1.289, 2.1.290 |
| Codex | `codex` | `codex-app-server` | a Codex model name, e.g. `gpt-6-luna`; judged against the catalog the Codex server reports | 0.159.2, 0.160.0, 0.160.1 |
| OpenCode | `opencode` | `opencode-serve` | `provider/id` as OpenCode names it; no default | 2.0.22, 2.2.5 (any 2.0.x or 2.2.x runs) |
| Pi | `pi` | `pi-rpc` | `provider/id`, e.g. `openai/gpt-6-luna`; a bare `gpt-6-luna` is refused | 1.0.2 |

- `via spawn` requires `--model`. `via describe` accepts `--model` alone and
  picks the harness whose catalog lists it (`--model openai/gpt-6-luna`
  selects Pi).
- `via models [--harness H]` lists each harness's models, fetching a live
  catalog when VIA does not already know one: Codex through VIA's own Codex
  server (`model/list`; once known, its last catalog is kept across
  restarts), OpenCode through VIA's own OpenCode server, Pi through one short
  `pi --mode rpc` process in VIA's private Pi directory. A server started
  just for the listing is stopped again right after it, unless a session is
  using it. A Codex or OpenCode server still in its handshake when the 20 s
  bound passes keeps running, holding its harness-process slot, until that
  handshake ends (OpenCode within 30 s; Codex within 60 s, or 300 s on a
  first start), and is stopped then. Claude Code has no
  model listing: `sonnet`, `opus` and `haiku` are listed, and any full Claude
  model ID also works. Each harness gets at most 20 s; `--harness H` asks
  only H. The result's `harnesses` array says how each harness went:

  ```json
  {"models": [{"model": "gpt-6-luna", "harness": "codex", "aliases": [], "source": "discovered"}],
   "harnesses": [{"harness": "codex", "status": "ok"},
                 {"harness": "pi", "status": "error", "message": "discovery timed out"},
                 {"harness": "opencode", "status": "unavailable",
                  "message": "the harness binary was not found when the daemon started"}]}
  ```

  On `error` Pi still lists its bundled model; a failed harness never fails
  the command. OpenCode lists
  the models available without a project; models a project's own
  `opencode.json` defines are not listed, but work for sessions in that
  project.
- Any vendor version runs, with the warning `vendor_version_untested` if it
  is not in the checked set, unless a handshake check fails. **Exception:**
  OpenCode runs only 2.0.x and 2.2.x (untested patches with the warning);
  any other minor or major version is refused at the handshake
  (`handshake_refused`).
  OpenCode updates itself, so expect `vendor_version_untested` on it.
- A Claude turn ends at its result. Background commands the agent started
  (`Bash` with `run_in_background`) do not continue with the session; see
  [Known limitations](#known-limitations).

### Capabilities per route

| | Claude | Codex | OpenCode | Pi |
|---|---|---|---|---|
| `spawn`, `resume`, `close` | native | native | native | native |
| `cancel` | partial (`aborts_tools_then_result`) | native | native | native |
| `steer` | partial (`queued_after_current_tool`) | partial (`queued_after_current_tool`) | unsupported | partial (`queued_after_current_tool`) |
| `--instructions`, `--effort` | native | native | native | native |
| `--output-schema` | native | native | unsupported | unsupported |
| `--max-steps` | partial (`agentic_turn_limit`) | unsupported | unsupported | unsupported |
| Bounds | `full` + `--network` | `read_only`, `workspace_write`, `full` | `full` + `--network` | `full` + `--network` |
| Token usage scope | `turn` | `turn` | `turn` | `turn` |
| Cost | reported, cumulative for the session | unavailable | per turn | per turn |

`steer` per route ([`steer`](#steer-input-into-the-running-turn)):

- Claude: partial, accepted only while a tool runs; once delivered, the text
  reaches the agent when that tool finishes, inside the same turn (one
  exception: see the Claude bullet under [`steer`](#steer-input-into-the-running-turn)).
- Codex: partial, `queued_after_current_tool`: the input joins the running turn at its next step boundary, at the latest after the current tool or model call (often earlier: mid-command or mid-answer, see [`steer`](#steer-input-into-the-running-turn)).
- OpenCode: unsupported in this release; `via steer` is refused with `unsupported_verb`.
- Pi: partial, `queued_after_current_tool`: a running tool call finishes first; the input then reaches the model at its next call, in the same turn.

Where `steer` is unsupported, refused or not delivered, `cancel` the turn and
`resume` with a new prompt to redirect an agent. `via describe` prints the
live capability set for a route.

Passing a parameter the route does not support (for example `--max-steps`
on Codex) is refused; `via describe` shows the refusal in advance.

## Bounds

A bound is the sandbox the vendor applies to the agent: `--bound
read_only|workspace_write|full`, plus `--network` to allow network access
(without `--network`, network is off) and `--allow-dir D` (repeatable) for
extra writable directories. `--network` and `--allow-dir` require `--bound`.
The agent always runs non-interactively: approval requests are declined
automatically and reported in the envelope.

| Route | Accepted |
|---|---|
| `codex-app-server` | `read_only` or `workspace_write` without `--network`; `full` only with `--network`. **Always pass `--bound` on a Codex spawn**: a turn with no bound at all is rejected when it starts; later turns inherit it |
| `claude-cli` | `full --network` only |
| `opencode-serve` | `full --network` only, no `--allow-dir` |
| `pi-rpc` | `full --network` only, no `--allow-dir` (Pi has no sandbox) |

`full` means the agent can run any command as your user. Use Codex's limited
bounds when you need containment. A bound set on `resume` applies to that
turn and later ones; an omitted bound is inherited.

In a tree (a session spawned with `--parent`), every new turn's bound must
stay within each ancestor session's current bound and the root's ceiling
(`via root open --ceiling-bound`). A wider one is refused
`bound_exceeds_parent`; `data.dimension` says how it is wider (`mode`,
`network`, `write_roots`, `unstated` for a turn with no bound, or
`passthrough` for a session with `-- ARGS`) and `data.ancestor` which
session or root refused. Nothing is narrowed for you: pass a narrower
`--bound`. Under a restrictive ancestor, only Codex's limited bounds can
run, since the other routes take `full --network` only. Turns accepted
before an ancestor narrowed keep running.

## Background and foreground turns

- **Background** (`via spawn --background`): prints the spawn receipt and
  exits 0 at once. Collect the result with `via wait` or `via result`.
- **Foreground** (no `--background`): prints the receipt line, waits until
  the turn ends however long it runs, then prints the envelope line. Ctrl-C
  stops waiting (exit 130) but leaves the turn running.

`via resume` always returns as soon as the turn is accepted (it prints a turn
receipt); wait for it the same way.

Turns in one session run one at a time. A `resume` while a turn runs is
queued (at most 8 per session; `queue_position` in the receipt).

## Verbs

`via <verb> --help` lists every flag. Durations are milliseconds.

### `spawn`: new session and turn 1

```bash
via spawn --harness codex --model gpt-6-luna --bound workspace_write \
  --cwd ./myrepo --effort high --label refactor-auth \
  --prompt-file task.md --wall-ms 1800000 --background > receipt.json
```

Receipt (abbreviated):

```json
{"session_id":"s_7f3k9q2mzr4c","turn":"s_7f3k9q2mzr4c/1","state":"queued",
 "route":"codex-app-server","adapter_version":"1","vendor_version":null,"version_status":"untested",
 "capabilities":{…},"effective":{"model":"gpt-6-luna","effort":"high","bound":{…},
 "deadlines":{"wall_ms":1800000,"idle_ms":600000},"max_steps":null},
 "warnings":[],"handle":"h_…"}
```

Main flags:

- `--harness`, `--model` (required); exactly one of `--prompt TEXT` or
  `--prompt-file F` (`-` reads the prompt from stdin; a file may be up to
  16 MiB).
- Session settings, fixed for the session's life: `--cwd D` (made
  absolute; when omitted, the directory you run `via spawn` in, with
  symlinks resolved), `--instructions F` (a file whose text becomes the
  session's system instructions, up to 1 MiB), `--label L` (up to 120
  characters, filterable in `list`), `--allow-untested` (accepted for
  compatibility; no effect).
- Per-turn settings, inherited by later turns unless changed on `resume`:
  `--bound`/`--network`/`--allow-dir`, `--effort` (`low` … `max`, or a vendor
  value; on OpenCode, a variant the model offers), `--output-schema F` (a file holding a JSON Schema draft 2020-12
  object; a file holding just `null` clears an inherited schema), `--wall-ms` (default
  3,600,000), `--idle-ms` (default 600,000), `--max-steps`.
- `--require steer,cancel` refuses the spawn unless the route supports those
  verbs natively (`verb:partial` also accepts partial support).
- `--idempotency-key K`: a retry with the same key, handle and parameters
  returns the original receipt instead of starting a second session. Pass the
  same handle (for example with `--handle-file`) when you retry.
- `--vendor harness.key=value` (repeatable): vendor options the adapter
  declares; options touching sandbox, permissions, model, cwd or session
  identity are refused.
- `-- ARGS…`: raw arguments appended to the vendor's command line for every
  launch of the session. Unverified by VIA; adds the `vendor_passthrough`
  warning. Refused on OpenCode.
- `--parent r_…|s_… --parent-handle-file F`: spawn the session as a child
  of a root, or of a session in a tree. The parent's handle (or an
  ancestor's) is read from the file, or from `VIA_PARENT_HANDLE` when the
  flag is absent, never from the command line. The child still gets its own
  handle. The receipt adds `parent`, `root` and `depth`. A parent holds at
  most the root's `max_children` open children, and a child deeper than the
  root's `max_depth` is refused; both are `tree_limit` (close finished
  children to free their places). Its bound must stay within its ancestors'
  ([Bounds](#bounds)).

### `resume`: add a turn

```bash
via resume s_7f3k9q2mzr4c --handle-file handle \
  --prompt "Run the tests and fix any failure." --op-key fix-tests-1
```

Prints `{turn, state, queue_position, effective, warnings}`. Accepts the
per-turn flags above; session settings (`--cwd`, `--instructions`, `--label`,
vendor arguments) are refused. `--op-key K` makes the call safe to retry: a
repeat with the same key and parameters returns the stored receipt.

### `steer`: input into the running turn

```bash
via steer s_7f3k9q2mzr4c --handle-file handle --text "Skip the docs folder."
```

Adds the text to the session's running turn. VIA never starts a turn for
it: with no turn running it fails `no_active_turn`, and a steer sent while the
turn is being submitted waits for its acceptance. One exception, on Claude: a
steer that misses the turn can make Claude start a turn of its own, which VIA
stops (see the Claude bullet below). On success it prints
`{turn, delivery}` once the vendor took the input into that turn, with
`delivery` the route's declared semantics. `--op-key K` makes the call safe to
retry: a repeat with the same key and byte-identical parameters returns
the stored outcome, success or failure,
and never sends the input twice; the same key with other parameters is
refused `invalid_params` (`idempotency_conflict`). `--timeout-ms MS`
(default 30000) is how long the CLI waits for the answer; past it the CLI
exits 4 (`daemon_unreachable`) while the input stays with the turn, so pass
`--op-key` and repeat the call to read the outcome.

Errors (exit 2): `unsupported_verb` where the route has no steer (see
[Capabilities per route](#capabilities-per-route)); `no_active_turn` (no
turn running, or it ended first; nothing applied, though the request may
have been written and found no turn to take it); `turn_mismatch` (the steer
named another turn than the running one; nothing applied);
`admission_refused` with `data.reason: control_lane_full` (too many steers
wait at once; nothing sent); `steer_failed` with `data.reason:
not_steerable` (the turn cannot take a steer now: the vendor refused it,
or the route takes no input in the turn's current phase or form;
nothing applied), `not_delivered` with `data.delivery: uncertain` (the input may
have been written, in part or whole, and whether the agent took it is
unknown, so it may still act on it), or `not_recorded` (the vendor took the
input, but VIA could not record its `steer.delivered` event).

Per route:

- Claude: accepted only while a tool runs; the agent reads the text when
  that tool finishes (the tool is not cancelled). At any other time (the
  agent thinking or writing its answer, the turn cancelling or ending) the
  steer fails with `steer_failed`, `data.reason:"not_steerable"`
  (`delivery:"none"`): nothing was sent; send it again while a tool runs, or
  resume with it. If the turn ends, is cancelled or hits its deadline before
  VIA wrote the text, nothing is sent and the steer fails `no_active_turn`.
  If VIA wrote it but the turn ends right after the tool without reading it,
  or is cancelled or hits its deadline first, the steer fails with
  `data.reason:"not_delivered"` (`delivery:"uncertain"`). Claude may then
  have started a turn of its own for the text: VIA stops it as soon as it
  sees the turn's end, but cannot prevent it starting, and the session's
  transcript may hold the text, which a later `resume` sees.
- Codex: `delivery` is `queued_after_current_tool`, an upper bound: Codex
  takes pending input at its next step boundary, at the latest once the
  running tool or model call ends. On Codex 0.166.0 that came earlier in
  practice: during a long shell command, at the command's first output
  yield (about 9 s in), and during a streamed answer, mid-generation, with
  the input applied to that same answer. Until then `via steer` waits; raise
  `--timeout-ms` to wait out a long step, or repeat the keyed call. A steer
  counts as delivered only once Codex both accepted it for the running turn
  and recorded it in that turn. A reply naming another turn, a malformed
  reply, an unrecognised error, or a refusal after Codex recorded the input
  is `not_delivered` (uncertain); Codex's named refusals before any record
  keep their own errors (`no_active_turn`, `turn_mismatch`,
  `not_steerable`). A steer sent as the agent finishes its final answer may
  be applied to it, reported delivered without changing it, fail
  `no_active_turn`, or be `not_delivered` (uncertain). A steer still queued,
  no byte written, when its turn ends or is cancelled is never sent and
  fails `no_active_turn`; one whose write had begun is `not_delivered`
  (uncertain). If the Codex app server exits around delivery, a steer whose
  write had begun is `not_delivered` (uncertain) even if Codex applied it;
  one with no byte written fails `no_active_turn`. At most three steers
  wait at once per turn; the next is `admission_refused`, and a cancel
  always gets through.
- OpenCode: unsupported in this release; it returns `unsupported_verb`
  (exit 2).
- Pi: `delivery` is `queued_after_current_tool`: a running tool call
  finishes first; the input then reaches the model at its next call, in the
  same turn. A second steer waits until the first was taken. Pi would expand
  steer text that starts with `/skill:` into a skill's instructions. VIA
  refuses such a steer with `not_steerable` and sends nothing, so start the
  text with something else. Text with spaces before `/skill:` is also
  refused. A steer whose JSON line would pass 59,328 bytes (about 58 KiB of
  plain text) is `control_lane_full`, and nothing is sent. A steer Pi refuses
  is `not_steerable`. A steer still unsent when the turn ends is
  `no_active_turn`. After a cancel, a steer Pi had queued may stay in the
  session's history. A steer that Pi took just before a cancel or stall, but
  that VIA had not yet read back, is `not_delivered` (uncertain).

### `cancel`: stop the running or a queued turn

```bash
via cancel s_7f3k9q2mzr4c --handle-file handle --wait
```

```json
{"turn":"s_7f3k9q2mzr4c/2","state":"cancelled","already_terminal":false,
 "cancel":{"outcome":"acknowledged","cleanup":"quiescent","requested_at":"…","settled_at":"…"}}
```

`--turn N` picks a turn (default: the running one, else the latest).
`--force-after MS` (default 10,000) is how long the vendor gets to stop
before VIA forces it. Without `--wait` the reply comes at once: for a running
turn with `state: running` and `cleanup: pending`; a queued turn is
`cancelled` at once. `cleanup: uncertain` means VIA could
not prove the agent's tools stopped. On Codex, a cancel during a running
shell command settles only when the command finishes or after 60 s; see
[Known limitations](#known-limitations). Cancelling an already finished turn
returns `already_terminal: true`.

`--tree` cancels every queued and running turn below a root or session
(not the session's own turns); the sessions stay open for later rounds:

```bash
via cancel r_9c2kq7m1zt4a --tree --handle-file root.handle --wait
```

```json
{"operation":41,"node":"r_9c2kq7m1zt4a","state":"done",
 "targets":{"queued":5,"running":2},
 "outcomes":{"cancelled":6,"completed":1,"failed":0,"unknown":0},
 "turns":[{"turn":"s_c1…/3","state":"cancelled","cancel":{…}}],"total":2,
 "cleanup":"quiescent","prior_uncertain":{"sessions":[],"total":0,"incomplete":false},
 "recovered":false}
```

The targets are the turns live when the cancel is accepted. Queued ones
are cancelled at once; running ones get a cancel order with one shared
`--force-after` deadline. A target that finished on its own meanwhile
counts under its own state. Without `--wait` the reply comes once the
orders are sent (`state: running`, `cleanup: pending`); with it, when every
target has ended. `cleanup` covers only the turns this cancel stopped;
`prior_uncertain` lists the sessions below the node (open or closed) that
have any work not yet proved stopped, this cancel's own targets included.
`--op-key K` makes a retry return the same
operation, its result once done. While the cancel runs, `spawn`, `resume`
and `steer` below the node are refused (`admission_refused`,
`data.reason: tree_operation`). One tree cancel or close runs per tree at
a time: an unkeyed request of the same kind on the same node joins it (a
joining cancel takes the open one's parameters); anything else, a new
`--op-key` included, is refused `tree_operation` with `data.operation`
naming the open one.

### `close`: end the session

```bash
via close s_7f3k9q2mzr4c --handle-file handle --mode graceful --deadline-ms 10000
```

```json
{"session_id":"s_7f3k9q2mzr4c","state":"closed","cancelled_turns":["s_7f3k9q2mzr4c/3"],"cleanup":"quiescent","leftovers":null,
 "mailbox":{"head":0,"acked_through":0,"pending":0},"open_children":0}
```

Cancels the running turn, drops queued turns and closes the vendor session.
`--mode force` stops running work at once. Repeating a close is safe. A
session with open children is not closed (`children_open`, with
`data.open_children`): close its children first. `mailbox` is the
session's own mailbox cursor; `open_children` is non-zero only for a
parent that `via daemon stop --force` closed while its children were open.

A tree close closes every open session below the node, deepest first,
then the node; `via close r_…` (a root) is always one, `--tree` asks for
one on a session:

```bash
via close r_9c2kq7m1zt4a --handle-file root.handle --deadline-ms 60000
```

```json
{"operation":42,"node":"r_9c2kq7m1zt4a","state":"closed","closed_sessions":5,
 "cancelled_turns":2,"cleanup":"quiescent","uncertain_sessions":[],"uncertain_total":0,
 "uncertain_incomplete":false,"mailbox":{"head":9,"acked_through":6,"pending":3},
 "recovered":false}
```

It replies when the whole tree is closed. A parent closes only after its
children, so its mailbox already holds their last notices. `--mode` and
`--deadline-ms` (one deadline for the whole tree, not per session) apply
as for a session close; a second unkeyed close of the same node joins the
first and can only make it stricter (`force`, an earlier deadline), never
looser. Closing a closed
root returns its stored result. `cleanup: uncertain` names, in
`uncertain_sessions`, sessions in the tree whose work was never proved
stopped. From acceptance on, nothing new starts in the tree; `--op-key K`
makes a retry return the same operation. If the daemon stops or crashes
mid-close, the next start finishes it (`recovered: true`).

### `status`: a session and one turn's progress

```bash
via status s_7f3k9q2mzr4c --turn 2
```

Abbreviated:

```json
{"session_id":"s_7f3k9q2mzr4c","state":"active","harness":"codex","model":"gpt-6-luna",
 "route":"codex-app-server","vendor_version":"0.160.1","version_status":"tested",
 "active_turn":{"n":2,"state":"running","phase":"accepted","started_at":"…","cancel":null},
 "progress":{"turn":2,"current_step":4,"phase":"tools","running_tools":["shell"],"last_activity_at":"…",
             "tokens":{"total":18200,"scope":"turn"}},
 "steps":{"turn":2,"items":[…],"next_after":3,"more":false},
 "queue":[],"turns":[{"n":1,"state":"completed","revision":0},{"n":2,"state":"running"}],
 "warnings":[],"label":"refactor-auth","created_at":"…","updated_at":"…"}
```

Poll `status` to watch a running turn. `--after-step N` and `--limit N`
(default 100, max 1000) page the step history. A child's status adds
`parent` (its immediate parent, the root or a session), `root`, `depth`,
`children` (its own) and `mailbox` (its own, for its children's notices).

`via status r_…` shows a root instead: its `limits`, open `children`, the
tree's open sessions and live turns, its open tree cancel or close
(`operation`, else `null`), and its mailbox cursor:

```json
{"root_id":"r_9c2kq7m1zt4a","state":"open","label":"auth-fixes",
 "limits":{"max_children":32,"max_depth":1},"ceiling":null,"deadline_at":null,"created_at":"…",
 "children":{"open":3,"active":2},"tree":{"open_sessions":3,"queued_turns":1,"running_turns":2},
 "operation":null,"mailbox":{"head":9,"acked_through":6}}
```

### `wait`: block until a turn ends

```bash
via wait s_7f3k9q2mzr4c/2 --timeout-ms 900000
```

Prints the result envelope once the turn is terminal. The default bound is
30,000 ms; at the bound it fails with `wait_timeout` (exit 2) and the turn
keeps running, so just wait again. Exit 3 if the turn ended `failed`,
`cancelled` or `unknown` (the envelope is still printed). Ctrl-C exits 130
without affecting the turn.

`via wait r_… --tree` (or `s_… --tree`) waits until nothing below the node
is queued or running and no tree cancel or close covers it, then exits 0
whatever the outcomes:

```json
{"node":"r_9c2kq7m1zt4a","settled":true,"open_sessions":3,
 "latest":{"completed":2,"failed":0,"cancelled":0,"unknown":1},
 "mailbox":{"head":9,"acked_through":6}}
```

A session's own turns are not below it, so they never block its tree
wait. At the bound it fails with `wait_timeout` and `data: {queued,
running}`. Waiting from inside the parent's own turn can starve: that turn
holds a harness-process slot its children may need.

### `result`: the envelope, now

```bash
via result s_7f3k9q2mzr4c/2
```

Returns the envelope of a finished turn, or `turn_not_finished` (exit 2).
Exit 3 if the turn ended `failed`, `cancelled` or `unknown`.

### `list`: sessions, newest first

```bash
via list --state idle --harness claude --label refactor-auth --since 2026-10-01T00:00:00Z --limit 20
```

```json
{"sessions":[{"session_id":"s_7f3k9q2mzr4c","state":"idle","admission":"open","harness":"claude",
  "model":"haiku","label":"refactor-auth","created_at":"…","last_active_at":"…"}],"next_cursor":null}
```

Pass `next_cursor` back as `--cursor` for the next page. `--since` matches
`last_active_at` and takes any RFC 3339 timestamp: `2026-10-01T00:00:00Z`,
with fractional seconds (`2026-10-01T00:00:00.000Z`, as VIA prints them) or
with an offset (`2026-10-01T02:00:00+02:00`). Session states are `idle`,
`active` and `closed`. `--root r_…` lists every session of a root's tree, at every
depth, closed ones included; `--parent ID` lists the direct children of a
root or session. Each summary also has `parent` (the immediate parent) and
`depth`.

### `events`: durable lifecycle events

```bash
via events s_7f3k9q2mzr4c --types turn.ended,warning --after 0 --limit 50
via events s_7f3k9q2mzr4c/2 --follow
```

```json
{"events":[{"seq":41,"session_id":"s_7f3k9q2mzr4c","turn":2,"late":false,"at":"…","type":"turn.ended",…}],
 "next_after":41,"more":false,"earliest_seq":1}
```

Events are lifecycle records (`session.opened`, `turn.queued`,
`turn.started`, `turn.ended`, `cancel.requested`, `action.denied`,
`warning`, …), not the model's text or tool calls; those stay in the agent's
own transcript (see `logs`). `--wait-ms N` (max 30,000) long-polls for new
events. `--follow` keeps polling from each page's `next_after` and prints
each non-empty page until Ctrl-C (exit 130).

### `logs`: where the evidence is

```bash
via logs s_7f3k9q2mzr4c/2
```

```json
{"session_id":"s_7f3k9q2mzr4c","turn":"s_7f3k9q2mzr4c/2","vendor_session_id":"019…",
 "transcript":"…/.codex/sessions/…","folder":"…/.via/state/evidence/s_7f3k9q2mzr4c/2",
 "files":[{"name":"stderr.log","bytes":312}]}
```

`transcript` is the vendor's own transcript (a hint, or `null`); `folder`
holds VIA's evidence for the turn: `stderr.log` (absent on shared-server
routes), `undecoded.bin`, and `final_text.txt` / `structured_output.json`
when a result was too large for the envelope. Read the files yourself.

### `describe`: preflight, no vendor process

```bash
via describe --harness pi --model openai/gpt-6-luna --bound full --network --require cancel
```

Prints the route plan: `route`, resolved `model`, `capabilities`,
`effective_bound`, `version_status`, `refusals` and `warnings`. It starts no
vendor process and creates no session (like any verb, it starts the daemon if
none is running). A non-empty `refusals` list tells you why a
`spawn` with the same parameters would be refused, for example:

```json
"refusals":[{"field":"model","kind":"invalid_params","route":"pi-rpc",
  "message":"route pi-rpc takes a provider-qualified model, provider/id"}]
```

### `models`: the model catalog

```bash
via models --harness claude
```

```json
{"models":[{"model":"sonnet","harness":"claude","aliases":[],"source":"bundled"},
           {"model":"opus","harness":"claude","aliases":[],"source":"bundled"},
           {"model":"haiku","harness":"claude","aliases":[],"source":"bundled"}]}
```

### `root open`: a root that owns children

```bash
via root open --label auth-fixes --max-children 8 --deadline-ms 3600000 --handle-file root.handle
```

```json
{"root_id":"r_9c2kq7m1zt4a","state":"open","label":"auth-fixes",
 "limits":{"max_children":8,"max_depth":1},"deadline_at":"2026-11-13T18:00:00.000Z",
 "ceiling":null,"created_at":"…","handle":"h_…"}
```

`--max-children N` (1 to 32, default 32) caps each parent's open children.
`--max-depth N` (1 to 4, default 1) is how deep the tree may grow: 1 allows
only direct children of the root. `--ceiling-bound B` (with
`--ceiling-allow-dir D`, absolute and repeatable, and `--ceiling-network`)
caps the bound of every session in the tree ([Bounds](#bounds)); without
it the root sets no limit. Like `spawn`, it generates a handle when
none is given and prints it once; `--idempotency-key K` makes a retry
return the original receipt. Keep the root's handle: it is what lets you
manage the children and acknowledge the mailbox.

`--deadline-ms N` gives the whole tree one deadline, `N` milliseconds from
now; the receipt shows it as `deadline_at`, and each child's receipt as
`effective.tree_deadline_at`. It cannot be extended. When it passes, queued
child turns that have not started end `failed` with class `deadline_tree`
(each with its notice), a running child turn is stopped the same way when
its own `--wall-ms` would end later, and new `spawn` or `resume` requests in
the tree are refused `tree_deadline_passed`. A child you closed before the
deadline is cancelled by its close instead. A deadline that passes while
the daemon is down is applied when it starts again. To keep working, open a
new root.

### `mailbox`: completion notices

```bash
via mailbox r_9c2kq7m1zt4a --wait-ms 30000
```

```json
{"parent":"r_9c2kq7m1zt4a","notices":[
  {"seq":7,"child":"s_7f3k9q2mzr4c","turn":"s_7f3k9q2mzr4c/2","label":"fix-login",
   "state":"completed","revision":0,"failure_class":null,"stop_reason":"end_turn",
   "cleanup":null,"ended_at":"…","auto_declined_requests_total":0,"warnings":[]}],
 "next_after":7,"head":7,"acked_through":6,"more":false}
```

Each time a child's turn ends, however it ends (completed, failed,
cancelled, including by `close`, or `unknown` after a daemon restart), its
parent's mailbox (the root's, or the parent session's: `via mailbox s_…`)
gets one notice. A notice says only that the turn ended and how; read the
result with `via result <turn>`. If an `unknown` turn is later revised, a
second notice with `revision: 1` follows. Without `--after`, `mailbox`
returns the notices not yet acknowledged, so the same notices come back
until you acknowledge them. `--wait-ms N` (max 30,000) waits for a notice;
if the daemon's store cannot answer even the first read in that time, the
page is empty with `"more":true` and `head` `null` (nothing was read): read
again. A slower later read just ends the wait with the last page read.
`--follow` keeps waiting and prints each new page until Ctrl-C (exit 130).
`--limit N` (default 100, max 1000) and `--after SEQ` page through them.

### `mailbox ack`: acknowledge notices

```bash
via mailbox ack r_9c2kq7m1zt4a --through 7 --handle-file root.handle
```

```json
{"parent":"r_9c2kq7m1zt4a","acked_through":7,"head":7,"pending":0}
```

Marks every notice up to `--through` as handled, so a bare `mailbox` no
longer returns it. Repeating it, or a lower number, changes nothing. A
number above `head` is refused (`invalid_params`).

## Agents over MCP (`via mcp`)

`via mcp` lets an MCP client (Claude Code, Codex, or any client of the
`initialize` era of MCP) read and grow a tree you own through VIA. It is
the **standalone** server: you configure it yourself, and it acts with the
handle you give it. It serves these tools:

| Tool | What it returns |
|---|---|
| `capabilities` | The node and its tree (root, depth, limits, deadline, ceiling, open and active children), the daemon's harness-process use, and the model catalog (`harness` limits it to one harness) |
| `status` | A session's or root's status (C1 `status`) |
| `children` | One page of a node's children (C1 `list`), filtered by `state` or `label` |
| `wait` | Waits for a turn (`s_…/N`), a bare session's latest turn, or a whole tree (`tree: true`) to end, up to `timeout_ms` (default 30,000, max 600,000) |
| `result` | A turn's envelope, its final text cut to `max_text_bytes` (default 32,768) |
| `mailbox` | One page of the node's completion notices, waiting up to `wait_ms`; `ack_through` acknowledges first |
| `events` | One page of a session's events, optionally filtered by `types` and waiting up to `wait_ms` |
| `delegate` | Starts a child of the node (C1 `spawn`): `key`, `prompt`, `cwd` and `model` are required; nothing is taken from the node, and `bound` is sent only when given. Returns the receipt |
| `send` | A prompt for a session below the node: `mode` `queue` (default) adds a turn, `steer` adds it to the running turn, `auto` steers and queues only when the steer delivered nothing. Per-turn settings (`effort`, `bound`, `output_schema`, `wall_ms`, `idle_ms`, `max_steps`) apply to `queue` only |
| `cancel` | Cancels one turn, named `s_…/N` (a bare session is refused); with `tree: true` and a `key`, every queued and running turn below the node or a session below it |
| `close` | Closes a session below the node (`children_open` while it has open children); with `tree: true` and a `key`, its subtree first |

`--node` names the root (`r_…`) or tree session (`s_…`) the server acts
for; every target must be that node or one of its descendants
(`out_of_scope` otherwise). A session node may also read its root's
status through `capabilities`. Mutations act on descendants only: the
node itself takes a `delegate` (its child), a mailbox acknowledgement and
a tree `cancel`, never a `send`, a plain `cancel` of its own turn or a
`close`; close the node with the CLI.

**Keys and repeats.** `delegate`, `send`, and a tree `cancel` or `close`
take a `key` you choose (1 to 62 printable characters, no spaces).
Repeating a call with the same key and arguments returns its first
outcome and does nothing again, also after the reply was lost, the call
was cancelled, or the server was restarted; the same key with other
arguments is `idempotency_conflict`. A plain `cancel` (of `s_…/N`) and a
plain `close` need no key: repeating them is safe as they are. A mutation
whose reply did not come before its deadline is `outcome_unknown`
(`data.method`, and `data.key` when it has one): repeat it to learn what
happened. A `delegate` gives the child a handle derived from yours and the
key, so a repeat is the same request; it is never shown, and anyone holding
your handle can derive it, which gives them nothing your handle does not. `--handle-file` names a file holding the
node's handle or an ancestor's (without it, `VIA_HANDLE`); the server
reads it once at start and never prints it. Without a usable handle every
call is refused `not_authorized`. The server starts the daemon as the CLI
does, and checks, as the CLI does, that the daemon uses this state
directory's Store (`daemon_unreachable`, reason `other_store`, otherwise).
It opens one connection per C1 request, at most one at a time (a call such
as `capabilities`, or a long `wait`, makes several in turn), and keeps none
between calls. A client must read the server's stdout: one that stops
reading while it keeps sending (past 1,024 lines or 16 MiB held), or that
closes it, ends the server with exit 1.

**Claude Code.** In the project's `.mcp.json` (or with `claude mcp add`):

```json
{"mcpServers":{"via":{
  "command":"via",
  "args":["mcp","--node","r_9c2kq7m1zt4a","--handle-file","/path/to/root.handle"],
  "timeout":660000}}}
```

**Codex.** In `config.toml`:

```toml
[mcp_servers.via]
command = "via"
args = ["mcp", "--node", "r_9c2kq7m1zt4a", "--handle-file", "/path/to/root.handle"]
tool_timeout_sec = 660
```

**Time limits.** Each call's deadline counts from when the server read it,
time spent waiting behind other calls included: a `wait` or a waiting
`mailbox` or `events` answers within its `timeout_ms` or `wait_ms`, every
other call within 30 s. A `mailbox` that both acknowledges (`ack_through`)
and waits answers within the larger of its `wait_ms` and 30 s, since the
acknowledgement keeps its own 30 s. A `close` answers within its
`deadline_ms` (default 10,000) plus 30 s, and a `cancel` with `wait`
within its `force_after_ms` (default 10,000) plus 30 s. The default bound (30 s) fits every
client's default. Set the client's own per-call limit above the largest
bound you use: Claude Code's per-server `timeout` (else
`MCP_TOOL_TIMEOUT`), in milliseconds; Codex's `tool_timeout_sec` is 60 by
default, so raise it or keep bounds at most 50,000 ms. A call that a client
gives up on is cancelled: a `wait` stops at once; a read or a mutation the
daemon is already answering finishes first (a mutation still takes
effect), and the next call waits for it. Calls
run one at a time, at most 8 waiting (`server_busy` past that); a waiting
call whose bound passes before it starts is `expired`, never sent.

**Inside VIA's own agents.** Claude and Codex load your MCP configuration in
the sessions VIA starts, so a `via mcp` you configured would also start
there, holding your handle. The server refuses (`not_authorized`, reason
`under_via_agent`) when VIA's process marker is in its environment, or when
its parent chain reaches the daemon or a VIA process. This is a heuristic,
not a security boundary. It misses a server whose agent drops the marker
from its environment **and** whose parent chain does not lead back to VIA
(an intermediate process exited, or `/proc` hides other processes), a VIA
binary replaced on disk under another daemon, and deliberate evasion; it
is Linux only. For certainty, switch inherited MCP servers off for Claude
children in `daemon.json` (`harnesses.claude.inherit.mcp_servers: off`).
Codex has no such switch.

## The result envelope

`wait` and `result` print the envelope; a foreground `spawn` prints it as its
second line (on a terminal, after the receipt and a blank line, with the
final text last). Abbreviated:

```json
{"api_version":1,"session_id":"s_7f3k9q2mzr4c","turn":2,"address":"s_7f3k9q2mzr4c/2","revision":0,
 "state":"completed","failure":null,"stop_reason":"end_turn","vendor_stop_reason":"…",
 "harness":"codex","model":{"requested":"gpt-6-luna","resolved":"gpt-6-luna"},
 "route":"codex-app-server","vendor_version":"0.160.1","version_status":"tested",
 "final_text":"All 42 tests pass.","final_text_file":null,
 "structured_output":null,"structured_output_file":null,
 "denied_actions":[],"auto_declined_requests":[],"steps":null,
 "usage":{"input_tokens":18000,"cached_input_tokens":12000,"output_tokens":900,
          "reasoning_output_tokens":300,"total_tokens":19200,"scope":"turn","provenance":"reported"},
 "cost":{"usd":null,"scope":"turn","provenance":"unavailable"},
 "duration_ms":48210,"evidence":{"folder":"…","transcript":"…"},"warnings":[],…}
```

| Field | Meaning |
|---|---|
| `state` | `completed`, `failed`, `cancelled` or `unknown` (VIA cannot tell how the turn ended, e.g. after a daemon restart) |
| `stop_reason` | `end_turn`, `max_steps`, `budget`, `refusal`, `interrupted`, `deadline`, `error` or `other`; the vendor's own word is in `vendor_stop_reason` |
| `failure` | `null`, or `{class, message, vendor_code?, retryable, data?}` when `state` is `failed`; classes below |
| `final_text` | the agent's final answer. Over 256 KiB it is `null` and `final_text_file` gives `{path, bytes, truncated}` |
| `structured_output` | the JSON validated against `--output-schema`, or `null`; large values spill to `structured_output_file` |
| `usage` | token counts; `scope` says what they cover (`turn`, `session_cumulative`, or `vendor_interval`: not verified per turn); `provenance` `reported` or `unavailable` |
| `cost` | `usd` (may be `null`), with its own `scope` and `provenance` (`reported`, `estimated`, `unavailable`). On Claude, `usd` is the session's cumulative cost |
| `warnings` | at most one entry per code, `{code, message, data?}`; see [Warnings](#warnings) |
| `cancel` | cancel outcome and cleanup certainty when the turn was cancelled |
| `denied_actions`, `auto_declined_requests` | actions the vendor's sandbox denied and approval requests VIA declined |
| `revision` | starts at 0; an `unknown` turn can later be revised when late vendor evidence arrives, so re-read it if you care |

Failure classes (`failure.class`): `deadline_wall`, `deadline_idle` (raise
`--wall-ms`/`--idle-ms`), `deadline_tree` (the root's `--deadline-ms`
passed; more time on a resume will not help, open a new root), `submit_failed` (rejected before the vendor accepted
it; `failure.data.reason` says why, e.g. `handshake_refused`,
`launch_failed`), `auth` (log in to the vendor CLI again), `rate_limit`
(the vendor account hit a rate or usage limit; retry after it resets),
`context_exceeded`, `budget_exceeded`, `vendor_error`, `resume_mismatch`,
`process_exited` and `server_lost` (check `stderr.log` via `via logs`),
`protocol`, `overflow`, `structured_output_invalid`, `daemon_restart`,
`store`.

`failure.message` is VIA's own wording. For an error the vendor reports
about a turn it names only the error's status, provider type and code, for example `Claude reported a
failed turn (status 401, code authentication_failed)`. VIA never copies the
vendor's error text, because it can echo a secret such as part of an API
key. For the vendor's own words (a login hint, a model explanation), run
`via logs <session>/<turn>` and read the vendor transcript it names, or
`stderr.log` in the turn's private evidence folder. OpenCode server-setup
failures are the exception: a refused handshake names the version the server
printed, and a credential-state failure can name the provider integrations.

## Exit codes and errors

| Exit | Meaning |
|---|---|
| 0 | success: the command printed its result; for `spawn` (foreground), `wait` and `result`, the turn `completed` |
| 2 | request error: a JSON-RPC error object on stderr (`{code, message, data: {kind, …}}`; readable text on a terminal), including CLI argument errors (`invalid_params` with `data.field`; on a terminal, the argument parser's own message) |
| 3 | foreground `spawn`, `wait` or `result`: the turn ended `failed`, `cancelled` or `unknown` (the envelope is still printed) |
| 4 | daemon unreachable: it could not be started or reached (`data.kind: daemon_unreachable`) |
| 130 | interrupted while a foreground `spawn`, `wait`, `events --follow` or `mailbox --follow` was waiting; the turn keeps running |

Exit 3 from `wait` and `result` applies from this release; earlier builds
exited 0 for those envelopes. `--help` and `--version` exit 0. Bare `via`
prints help on stderr and exits 2.

Common errors (`data.kind`) and what to do:

| Error | Fix |
|---|---|
| `invalid_params` | read `message` and `data.field`; `data.kind2` is `vendor_option_conflict`, `session_scope_on_resume`, `idempotency_conflict` or `unknown_field` when it applies |
| `unknown_model` | check the model name and form for the harness (`provider/id` for OpenCode and Pi); `via models` |
| `harness_unavailable` | install the vendor CLI and put it on `PATH`, then `via daemon stop` so the daemon restarts with the new `PATH`; or set `harnesses.<name>.binary`. `data.reason: handshake_refused`: the vendor version is not usable (OpenCode: install version 2 with `curl -fsSL https://opencode.ai/v2/install | bash`) |
| `bound_unsupported` | choose a bound the route accepts ([Bounds](#bounds)) |
| `missing_capability` | a `--require` verb is not supported on that route |
| `unsupported_verb` | the route does not support the verb (`steer` where [Capabilities per route](#capabilities-per-route) says unsupported) |
| `invalid_handle` | pass the handle printed in the spawn receipt for this session, or an ancestor's (its parent session's or its root's); for `--parent`, the parent's or an ancestor's handle (`data.field: parent_handle`) |
| `session_not_found`, `turn_not_found` | check the ID; `via list` |
| `root_not_found` | check the `r_` ID from `via root open` |
| `tree_limit` | the parent already has `max_children` open children, or the child would be deeper than `max_depth` (`data.limit`, `data.max`); close finished children, then spawn again |
| `tree_deadline_passed` | the tree's deadline (`data.deadline_at`) has passed; open a new root with a later `--deadline-ms` |
| `bound_exceeds_parent` | the turn's bound is wider than an ancestor's or the root's ceiling (`data.dimension`, `data.ancestor`); pass a narrower `--bound` ([Bounds](#bounds)) |
| `children_open` | `close` of a session with open children (`data.open_children`); close the children first |
| `session_closed` | the session is closed or closing; spawn a new one |
| `queue_full` | 8 turns already queued in the session; wait or cancel some |
| `wait_timeout` | the turn is still running; call `wait` again or raise `--timeout-ms` |
| `turn_not_finished` | `result` on a running turn; use `wait` |
| `admission_refused` | a daemon-wide limit was hit, e.g. free disk space below the floor (default 5 GiB, `disk.free_floor`) or too many unresolved turns; free space or wait. On `steer`, `data.reason: control_lane_full`: too many steers wait in this turn (wait and retry), or the steer is too large for the route (shorten it; waiting will not help). `data.reason: parent_changed`: an ancestor took new turns while this request was checked; retry. `data.reason: tree_operation`: a tree cancel or close covers the session or tree; wait for it (`via wait --tree`) and retry. `data.operation` names it on a refused tree cancel or close, `steer` or `close`; a refused `spawn` or `resume` has none, so read `operation` from `via status r_…` |
| `no_active_turn` | `steer` found no running turn; nothing was applied. Use `resume` to start a turn |
| `turn_mismatch` | `steer --expect-turn N` named another turn than the running one; nothing was applied |
| `steer_failed` | `data.reason: not_steerable`: the turn cannot take a steer now (nothing applied; retry later or `resume`). `not_delivered`: delivery uncertain, the agent may still act on it. `not_recorded`: delivered, but VIA could not record it. See [`steer`](#steer-input-into-the-running-turn) |
| `version_mismatch` | a daemon from a different `via` binary is running; `via daemon stop` it (it must be idle) and retry |
| `daemon_stopping` | the daemon is shutting down; retry after it exits |
| `store_error` | VIA could not persist state; see `via daemon status` (`health`, `store_failure`) and `<state>/via.log`. Do not blindly resend an unkeyed `spawn`; retry with the same `--idempotency-key`. On a tree cancel or close with `data.operation` and `operation_state: open`: the operation's own record could not be written; it stays in force and the next daemon start finishes it |
| `daemon_unreachable` (exit 4) | on `steer` this can also mean the request was sent but its reply did not come within `--timeout-ms`; the steer then still proceeds in the daemon, and repeating the call with the same `--op-key` reads its outcome. Otherwise read `message`: it carries the daemon's startup error. Common causes: an invalid `daemon.json` (`daemon config invalid: …`, daemon exit 78); `runtime directory too long` (anchor socket paths must fit 108 bytes, so set a shorter `VIA_RUNTIME_DIR`); a daemon serving another state directory |

## Warnings

Warnings appear in receipts, envelopes and `status`. None of them stops a turn.

| Code | Meaning and action |
|---|---|
| `vendor_version_untested` | the installed vendor version is not in the checked set. It runs; prefer a checked version if you see odd behaviour |
| `config_switch_unverified` | VIA could not apply or verify an inherited-configuration setting (hooks, MCP servers, plugins, skills, agents, instruction files). `data.categories` lists `{category, requested, effective}`; your own vendor configuration may apply |
| `vendor_passthrough` | the session passes raw vendor arguments after `--`; VIA's guarantees depend on them |
| `instructions_partial` | the route prepended `--instructions` to the prompt instead of using a native system prompt |
| `usage_interval_unverified` | token numbers are reported but not proven to cover exactly this turn |
| `structured_output_missing`, `structured_output_invalid` | `--output-schema` was set but the agent returned no value, or one that fails the schema |
| `cancel_cleanup_uncertain` | the turn was cancelled but VIA could not prove its tools stopped; check for leftover processes (`leftovers` in the envelope) |
| `predecessor_cleanup_uncertain` | this turn started after a predecessor whose cleanup was uncertain |
| `observations_lost` | some vendor messages of a shared server were dropped; the envelope may be incomplete; the transcript has the full record |
| `credential_state_unchecked` | VIA could not check the credential state of a VIA-started vendor server on this version |
| `deprecated` | a request used a deprecated API feature |

## Where state lives

| Path | Contents |
|---|---|
| `~/.via/state/` (override: `VIA_STATE_DIR`) | `store.sqlite3` (sessions, turns, events), `daemon.json` (optional config), `via.log` (daemon warnings and errors, rotated at 10 MiB), `evidence/<session>/<turn>/` (per-turn evidence), `vendor/<harness>/` (adapter-private vendor state) |
| `$XDG_RUNTIME_DIR/via/`, else `~/.via/run/` (override: `VIA_RUNTIME_DIR`) | `via.sock`, the daemon lock, private anchor sockets |

Both overrides must be absolute paths without `..`. Directories are created
mode 0700. `via daemon status` prints the resolved `socket_path` and
`store_path`. Vendor transcripts stay where each vendor writes them; `via
logs` points to them.

## Configuration (`daemon.json`)

Optional, in the state directory, read once at daemon start. Unknown keys
are refused (the daemon will not start). Example:

```json
{"harness_processes":{"limit":8},
 "disk":{"free_floor":5368709120},
 "harnesses":{"claude":{"binary":"/opt/claude/bin/claude"}}}
```

- `harness_processes.limit`: how many vendor processes VIA runs at once
  (default 8). A Codex or OpenCode server takes one slot however many
  sessions it serves; each Claude or Pi turn takes one.
- `disk.free_floor`, `disk.warn_size`, and `wal.*`: storage thresholds in
  bytes.
- `harnesses.<name>.binary`: absolute path of the vendor CLI (default: a
  `PATH` lookup).
- `harnesses.<name>.inherit.{hooks,mcp_servers,plugins,skills,agents,instruction_files}`:
  booleans choosing whether the vendor loads your own configuration of that
  kind; `harnesses.claude.restricted` and `harnesses.codex.memories` are
  vendor-specific switches. See [runtime contracts](specs/runtime-contracts.md)
  §8 for defaults.

## Known limitations

- **Linux x86_64 only.** macOS, ARM64 Linux and Windows are not supported in
  this release.
- **`steer`** differs per route:
  - Claude: accepted only while a tool runs; otherwise `not_steerable`. A steer that misses the turn can make Claude start a turn of its own, which VIA stops at once; the text may stay in the session's history.
  - Codex: partial; the input joins the running turn after its current tool or model call at the latest.
  - OpenCode: no `steer`; cancel and resume instead.
  - Pi: partial; the input reaches the model at its next call, after any running tool call; text starting with `/skill:` is refused.
- **OpenCode change-set overflow.** OpenCode's per-step changed-files event
  can exceed VIA's 1 MiB event limit when one step creates thousands of
  non-ignored files; the turn then fails with `overflow`. Deferred (bead
  `via-ty8`).
- OpenCode runs only 2.0.x and 2.2.x (2.0.22 and 2.2.5 are tested), refuses
  raw vendor arguments, and supports neither `--output-schema` nor
  `--max-steps`. Pi supports neither either.
- **OpenCode `--effort`** must be a variant the chosen model offers;
  otherwise the turn fails `submit_failed` with `failure.data.reason:
  invalid_param` and `field: effort` (seen with
  `opencode/mimo-v2.6-flash-free` and `--effort low`).
- **Codex cancel during a shell command.** VIA interrupts at once but settles
  the cancel only when the command reports finishing, or after a 60 s
  grace. Codex may leave the command running in the background, so the
  result can say `cleanup: uncertain` (`cancel_cleanup_uncertain`) and the
  next turn may warn `predecessor_cleanup_uncertain`. Without `--wait`,
  `via cancel` returns at once.
- **Claude background tasks.** A Claude turn ends at its result; Claude Code
  gets up to 5 s to exit, then VIA stops it. Background commands the agent
  started (`Bash` with `run_in_background`) do not continue as part of the
  session, and Claude Code's own follow-up turn for them never runs.
- **Slow or free providers** can keep a turn in progress phase `model` for minutes;
  `--idle-ms` (default 600,000) bounds it and `via cancel` stops it.
- After a daemon restart (crash or forced stop), a turn that was running is
  reported `unknown`; VIA never resends it.
