# VIA MCP server: implementation roadmap

Bead via-o7k (design pass). Design: `docs/specs/mcp.md` (section numbers
below refer to it). Decision and owner questions:
`docs/brainstorms/mcp-decision.md`. Nothing here starts before the owner
answers Q1; the order below is the recommended answer (b).

Each slice is one implementer's work on its own branch, reviewed, then
merged, and complete on its own. Each slice moves its part of the design
into C1 (`docs/specs/via-api-v1.md`), the runtime contract, C2 and the
vendor packets in the same change. Default-gate tests use the fake vendor
(`crates/via-fake-agent`) and a scripted MCP client over stdio; the gate is
`.repo-context/verification.md`. Live checks use Claude Haiku and Codex
`gpt-6-luna`; steps that need the owner's own vendor login or `~/.via` are
run by the coordinator, not the implementer.

## Order

```text
Part A                                   Part B
M1 server, reads ──▶ M2 mutations ──▶ M3 live A ──┐
                                                  ├──▶ M4 Core credential + gate ──┬─▶ M5 Claude injection (+ live)
                     B-AUTH design review ────────┘                                └─▶ P-C Codex probe ──▶ M6 Codex (if P-C passes)
Deferred: OpenCode and Pi injection (spec §8.4, §8.5)
```

- **M4 is gated twice:** M3's live record reviewed by the owner, and
  **B-AUTH** approved. B-AUTH is a design review, not code: it checks spec
  §6.2's delegation gate against each mutation path in Core (spawn and
  resume receipts, `engine/receipt.rs`; keyed steer, `engine/steer.rs`;
  plain cancel's order publication, `engine/control.rs`; plain close,
  `engine/close.rs`; tree acceptance, `engine/tree_op.rs`; mailbox ack,
  `engine/tree.rs`; and every path that commits a terminal, from
  `engine/terminal.rs`'s callers), confirms the hold windows and that the closer waits holding no lock a use needs, and
  names the pause seams M4's tests use. If it finds a path the gate cannot
  hold safely, it decides between the gate and the durable-predicate
  fallback (decision record §5) before M4 starts.
- P-C (one live run, no code) can run any time after M2; M6 needs P-C, M4
  and B-AUTH.

## M1. `via mcp` standalone: protocol, admission, connection, read tools

Scope: the `via mcp` subcommand in `via-cli`: framing with frame liveness
(§2.1); requests versus notifications (§2.1); admission, the per-call
deadline D, the bounded queue, `server_busy` and `expired` (§2.2);
connect-per-request with `hello`, one request at a time, auto-start as the
CLI, pre-`hello` retry within D (§2.3); the standalone guard (§2.4); node
validation (§1: a root or a tree session); the scope rule and its
`capabilities` exceptions (§6.3); protocol versus tool errors (§4.1, §4.2);
the long-call loop with cursor carry-forward and progress (§5.1, §5.2);
cancellation, the drain of reads the daemon does not watch, and shutdown
(§5.3); results by case for blocking reads (§5.1); tools `capabilities`, `status`, `children`,
`wait`, `result`, `events`, and `mailbox` including `ack_through`. Daemon:
`daemon/status.sockets` (§7), with its C1 and runtime §8 text. A user
section on configuring `via mcp` (Claude Code and Codex examples, §5.4's
time limits, the guard's limits and the MCP-off advice of §2.4). The tool
descriptions are reviewed against owner question Q2.

Tests:
- framing: an over-long line with a newline gets `-32600` and serving
  continues; a stalled partial line and an over-long line without a newline
  end the server (exit 1) right after one `-32600`, 10 s after the line's
  first byte, also while a drain is running; stdin EOF exits 0 at once,
  also while a drain is running;
- protocol: initialize with each supported version and an unsupported one;
  `server/discover` gets `-32601`; a request before `initialize`; an unknown
  request method; an unknown notification, a malformed and an unmatched
  `notifications/cancelled` get **no** output; an unknown tool and a
  malformed `tools/call` envelope are JSON-RPC errors; schema-invalid
  arguments are an `isError` result naming the field;
- admission: with one call running, 8 queued calls are accepted and the 9th
  is `server_busy`; queued arguments past 4 MiB are `server_busy`; a queued
  call whose deadline passes is `expired` and never reaches the daemon, for
  a `status`, a `wait`, a session-target `wait` and an acknowledging
  `mailbox` (no ack sent); a cancellation arriving while the queue is full
  is applied;
- deadline: a `wait` with `timeout_ms` 40,000 queued for 15 s behind
  another call answers at 40 s from its admission, not 55 s; with every
  socket slot held, the retry stops at D with `daemon_unreachable`
  (`no_socket`);
- results by case (§5.1): `wait` with `timeout_ms` 500, `events` and
  `mailbox` with `wait_ms` 500 each send exactly one read (bound 0) and
  return its reply; a daemon that accepts a `wait` and never answers
  (seam) gives `daemon_unreachable` (`no_reply`) at D; a bare-session
  `wait` whose `status` read never completes gives the same, and no turn is
  invented;
- acknowledging `mailbox`: `wait_ms` 600,000 with `ack_through` queued 15 s
  behind another call acks, then returns at 600 s from admission; with
  `wait_ms` 100 and an ack slowed to 2 s (seam), the ack applies, one
  page read with `wait_ms` 0 follows and the call answers in about 2 s; an
  ack refusal ends the call with no page read;
- `children` with `label` returns only matching children (C1 `list`
  filter);
- node: a session outside every tree is `not_authorized` (`not_in_tree`);
- reads against a fake-vendor daemon with a root (`max_depth` 2), two
  children and one grandchild: each tool's result equals the C1 method's;
  `out_of_scope` for another root, another tree's session and, for a
  session node, a sibling and the parent; `capabilities` reads the root
  and daemon data;
- `wait` on a bare session resolves one turn: the turn completes and a
  successor is queued between steps, and the result is the first turn's;
  a turn timeout returns `{turn, terminal: false, timed_out: true}`; a tree
  timeout returns the counts;
- `events` with a `types` filter over a history longer than one step's scan
  reaches a later match, with `after` advancing each step;
- `wait` past 30 s: at least two C1 steps on two connections, progress only
  when a token was sent, increasing; MCP cancellation mid-wait closes the
  connection and the daemon's waiter is released, and no response is sent;
- unwatched reads: `capabilities` with a fake harness whose discovery
  blocks (up to the 20 s bound), cancelled three times in a row with calls
  queued behind it: no response for it, the server keeps one connection
  until the `models` reply, the next call starts only then, and
  `daemon/status.sockets.in_use` never counts more than one for this
  server; the same for a `status` slowed by a seam, and for `events` and
  `mailbox` page reads sent with `wait_ms: 0` (a non-blocking call, and a
  short wait's b = 0 first step) held in their Store read by a seam,
  under both MCP cancellation and deadline expiry;
- sockets: with 32 slots held by blocking reads, a server's call retries
  and succeeds when one is released; `daemon/status.sockets` counts the
  refusals; with pollers re-taking slots, the call ends
  `daemon_unreachable` at D (best effort, no starvation-freedom asserted);
- guard (§2.4): `VIA_PROCESS_MARKER` in the server's environment refuses;
  a server started by a fake-vendor process launched by the daemon refuses
  by ancestry; through 40 nested wrapper processes it still refuses; a
  server whose intermediate parent exited (reparented) refuses only if the
  marker is present, and the test records that gap; a worker of a second
  daemon with another runtime directory refuses by the anchor-executable
  rule; **protected ancestors**: a server below a real non-dumpable
  same-user process (a helper that sets `PR_SET_DUMPABLE` 0, then spawns
  the server without exec-ing itself) is served, and the same helper
  placed between a fake vendor and the server still refuses (the walk
  passes it); an injected reader returning `EACCES` for `exe` (another
  user's `sshd` or `sudo`) is passed over, served outside VIA and refused
  above a VIA anchor; an injected `stat` failure (`hidepid`) or a vanished
  ancestor ends the walk and the server is served (marker absent) or
  refused (marker present); started outside VIA it works;
- secrecy: a Boolean scan of stdout, stderr and every result for the
  handle's bytes and the marker's value finds none.

## M2. Mutating tools

Scope: `delegate` (required `key`, HMAC-derived child handle, §3.2),
`send` with `queue`, `steer` and `auto`, derived op keys and the
per-turn-parameter rule (§3.3), plain `cancel` on a turn address and tree
`cancel` (§3.8), plain and tree `close`, `outcome_unknown` and the drain of
a mutation after cancellation or deadline and shutdown during a drain
(§5.3), the self-target rule
(§6.3). `delegation` is not in `delegate`'s schema until M4, so it is an
ordinary schema error (`isError`, `invalid_params` naming it), never sent.

Tests:
- `delegate` without `key` is `invalid_params` naming `key`, nothing sent;
  under a root the child is the root's; a repeat with the same `key`
  replays the receipt (same session id), also after: the MCP call was
  cancelled after the daemon committed (seam), the MCP response was lost
  (the scripted client drops it), and the server was restarted; with
  another argument the repeat is `idempotency_conflict`;
  `bound_exceeds_parent`, `tree_limit` and `tree_deadline_passed` pass
  through with their `data`;
- the derived handle authorizes the child and its descendants (a direct C1
  call with it resumes a grandchild) and appears in no output;
- `send`: `queue` twice with one key replays; `steer` on the fake vendor's
  steerable turn; `auto` on an idle session queues, on a running steerable
  turn steers, on a route refusing steer queues, and a repeated `auto`
  replays both stored outcomes; an uncertain steer is returned and nothing
  queued; `auto` or `steer` with `bound: read_only` against a running
  `full` turn is `invalid_params` naming `bound` and nothing is sent;
- plain `cancel` with a bare session is `invalid_params`; with `s_…/N`,
  the reply is lost (seam), turn N ends and N+1 is admitted, and the repeat
  answers about N (`already_terminal`) and leaves N+1 running;
- cancellation during a blocked plain `close` (graceful deadline) and a
  blocked `steer`: no response, the server keeps one daemon socket until
  the reply drains, and repeated cancellations never raise
  `sockets.in_use` above one for this server;
- D then shutdown: a plain `close` blocked past its call's D is answered
  `outcome_unknown` at D and drained; stdin EOF then, and in a second run
  an unresyncable frame, makes the server exit at once (0, then 1) without
  waiting for the drain; the daemon still completes the close, and a
  repeat from a new server returns the stored result; a `delegate` whose
  reply is held (seam) behaves the same and its repeat with the key
  replays the receipt;
- `close` of the node and `cancel` of the node's own turn are
  `out_of_scope`; tree `cancel` with the node works; `close` of a child with
  open children is `children_open`; tree `close` of a child works and
  replays by `key`;
- a failpoint drops the daemon's reply to a `delegate`: `outcome_unknown`
  with the key; the repeat returns the receipt.

## M3. Live check of part A (coordinator-run)

No code unless a defect is found. L-A1 and L-A2 (spec §12): Claude Code
(`claude -p --mcp-config`, Haiku) and Codex (`codex exec -c
mcp_servers.via…`, `gpt-6-luna`) as clients of a standalone server on a
fresh root each delegate one Codex child, wait past 60 s, read its result,
ack the notice and close it. Record: the MCP version each client sends (or
a `server/discover` probe), progress, peak `sockets.in_use`, tool listing
token cost, calls the model formed wrongly, and for L-A2 which guard rule
fired for each vendor (this tells whether each passes the marker).

Exit: the owner reviews the record (M4's first gate).

## B-AUTH. Design review of the delegation gate (no code)

See "Order". Output: an approved revision of spec §6.2 with, per mutation
path, the acquisition point, the acceptance point, the locks held, and the
two pause seams; and the list of terminal-commit paths that must close the
gate first. M4's second gate. Part A (M1–M3) does not wait for it.

**Contradictions in the current §6.2 to resolve** (second review, row 2):

1. Acceptance is defined both at commit or publication and at use
   acquisition.
2. M4's liveness test below required the gate's close to complete while a
   use waits for admission, whereas spec §6.2 requires the close to wait
   for that use.

**What B-AUTH must settle** (second review, as listed there):

- Authorization linearization versus successful mutation acceptance,
  including failures after acquiring a use.
- Atomic ordering of submission/open, terminal/close, and lane
  retirement, preventing a delayed open from restoring revoked authority.
- Whether acquisition must match the turn observed during early
  authentication; an old request must not accidentally acquire during
  N+1.
- Closing only the matching running turn's gate; a queued turn's terminal
  must not close another turn's authority.
- Every success, refusal, replay, no-op, join, cancellation, and failure
  path. In particular, uses must not span waits for operation completion
  such as `engine/steer.rs:199–205` and `engine/close.rs:108–114`.
- Lock ordering and shutdown/Store-failure behavior, with correct
  close-and-drain liveness tests.
- Credential-spawn replay before random handle generation,
  discarded-handle secrecy, and honest reconciliation limits after
  rotation.

None of these is designed here; M4's tests below follow whatever B-AUTH
approves.

**Deferred decisions that are answered here** (owner, 2026-11-14), because
part B introduces agent parents:

- the cross-session feed: scenarios A (agent parents in a deep tree) and B
  (push or progress over MCP) in `docs/brainstorms/subscription-decision.md`
  §6, each closing the need there or firing its §7 triggers;
- provisioned worktrees: the checkpoint scenario and decision rule in
  `docs/brainstorms/workspace-lease-decision.md` (a Codex
  `workspace_write` parent delegating writers), with its Q4 live check run
  first.

## M4. Core: delegation credential and gate

Scope (§6.2): `spawn.delegation` with its refusals, frozen in the session's
`params` (absent reads as `false`), in the receipt's `effective` and in
`status`; `params.delegation` in every route's capabilities (`native` only
on the fake route here); minting at lane open, the file (`<runtime>/mcp/`,
modes, contents), the start sweep; the delegation gate (open at submission,
use around acceptance, close before every terminal of the turn); credential
authentication at S's position only; Core-minted, discarded handles for
credential spawns (a supplied `handle` refused); keyed-only credential
steers; the C2 launch input `delegation` (§8.1); `via mcp --credential-file`
(no auto-start, no guard); `via spawn --delegation`; `delegate` gains
`delegation`. The fake adapter injects the server, and a fake-agent
scenario starts it and calls tools.

Tests:
- refusals: `delegation` outside a tree, at `max_depth`, on a route that
  declares it unsupported, on `resume`; accepted at depth 1 under
  `max_depth` 2;
- the authority table of §6.2, each row, through the injected server and
  directly over C1 with the credential;
- **linearization, per mutation** (spawn, resume, keyed steer, plain
  cancel of a running and of a queued turn, plain close, tree cancel, tree
  close, mailbox ack): with the request paused between its early check and
  its acquisition, end S's turn: the request is `invalid_handle` and leaves
  nothing; with the request paused inside its hold (after acquisition,
  before its acceptance point), end S's turn: the terminal commit waits for
  the use, the request is accepted, and its work continues after the turn
  ended; a request after the close is refused; a use acquired in turn N is
  never accepted after turn N+1 opens;
- liveness: the close-and-drain cases B-AUTH defines (contradiction 2
  above), and a latched Store releases uses;
- lasting authority: a credential spawn with a `handle` is refused; after
  revocation no handle obtained through the credential (none is returned)
  authorizes the child; the coordinator's ancestor handle still does;
- revocation: after S's lane retires, after `close`, after a tree close,
  after a daemon restart, the credential is `invalid_handle` and the file is
  gone; the start sweep empties a directory left by a killed daemon;
- nesting: S delegates C with `delegation: true` at depth 2 under
  `max_depth` 3; C's server spawns under C only;
- bounds: S's `delegate` wider than S is `bound_exceeds_parent` naming S;
  wider than the ceiling, naming the root;
- keyed repeats: within one turn every keyed tool replays; in a later lane
  `delegate`, `send`, tree `cancel` and tree `close` are
  `idempotency_conflict` (§6.4);
- secrecy: Boolean scans of the Store, events, envelopes, `status`,
  tracing, evidence files and the fake vendor's recorded argv and
  environment find no credential bytes (the path is allowed in argv).

## M5. Claude injection

Scope (§8.2): Claude's `params.delegation` `native`; argv gains
`--mcp-config <json>` with the per-session server name and
`mcp__<server_name>__*` in `--allowedTools` only when the launch input asks;
the handshake readback tracks the injected server separately (under MCP
off, exactly its tools are allowed besides the expected set); the refusal
cache's recipe key includes injection presence; the `system/init` check for
`delegation_unavailable`; a pre-init exit under injection is
`submit_failed` with `vendor_exit_before_init`; the Claude packet's §4 text.
Before M5 ships: whether a backgrounded injected call (settings `env` can
set `CLAUDE_AUTO_BACKGROUND_TASKS=1` after launch, spec §5.4) breaks a
turn, and whether a vendor-supported control pins it off, with a
regression check if one exists; otherwise a documented limitation.

Tests: argv fixtures for every mode (default, restricted, MCP off) with and
without injection; a fake Claude reporting the injected tools under MCP
off passes the handshake, and one reporting an extra `mcp__` tool from
another server under MCP off fails it; a refusal recorded for an injecting
launch does not refuse a non-injecting one, and the reverse; a fake Claude
reporting the server failed in init gives `delegation_unavailable` and the
turn runs; a fake Claude exiting before init with the managed-policy
message fails the turn `submit_failed`; reserved `vendor_args` still refuse
`--mcp-config` and `--allowedTools`.

Live (coordinator-run): L-C1 and L-C2 (spec §12), including the server's
pid, pgid and survival after normal end, cancel and a killed vendor, and
peak `sockets.in_use`. A server seen outside the vendor's group is recorded
and its cleanup ownership decided before M5 merges.

## P-C. Codex probe (one live run, no code)

Answer P-C1–P-C4 (spec §8.3) on the qualified Codex version with a
throwaway VIA state directory, P-C2 for every bound Codex admits. Record the
evidence in the Codex packet. **Disposition:** all four pass → M6 proceeds;
any failure → Codex declares `params.delegation` `unsupported` with the
failing probe as reason, and M6 is not built (bound-sensitive support is a
revisit item, decision record §7).

## M6. Codex injection (only if P-C passed)

Scope (§8.3): the per-thread `config` entry on `thread/start` and
`thread/resume`, with the lane's credential path; `params.delegation`
`native`; the startup-status warning; Codex packet text.

Tests: request fixtures for start and resume with and without delegation;
a lane retires and reopens: the resume carries the new credential path and
the old credential is refused; two sessions on one shared server, one with
delegation, get exactly their own entries; a startup-status failure gives
`delegation_unavailable`; `config_hash` unchanged by delegation.

Live (coordinator-run): L-X1 (spec §12), including pgid and survival after
server retirement.

## Deferred

- OpenCode injection (spec §8.4): a documented per-session MCP mechanism on
  the qualified 2.x version.
- Pi injection (spec §8.5): an owner decision on a VIA-shipped extension.
- Codex bound-sensitive delegation (spec §8.3).
- MCP 2026-07-28 lifecycle; fair socket admission or multiplexing
  (decision record §7).
