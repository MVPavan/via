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
Part A                                  Part B
M1 server, reads ──▶ M2 mutations ──▶ M3 live A ──▶ M4 Core credential ──┬─▶ M5 Claude injection (+ live)
                                                                         └─▶ P-C Codex probe ──▶ M6 Codex injection (+ live)
Deferred: OpenCode and Pi injection (spec §8.4, §8.5)
```

- M4 starts only after M3 shows a real agent uses the tools as designed.
- P-C (one live run, no code) can run any time after M2; M6 needs P-C's
  answers and M4.

## M1. `via mcp` standalone: protocol, connection, read tools

Scope: the `via mcp` subcommand in `via-cli` (§2): stdio framing and its
limits, `initialize` with version negotiation, `server/discover` →
`-32601`, `tools/list`, `tools/call`, `ping`, `notifications/cancelled`,
progress (§5.2); standalone authority (`--node`, `--handle-file`,
`VIA_HANDLE`, §6.1); connect-per-call with `hello`, serialized calls,
pre-`hello` retry, auto-start as the CLI (§2.2); the standalone guard
(§2.2); the scope rule (§6.3); error mapping (§4); the long-call loop
(§5.1); tools `capabilities`, `status`, `children`, `wait`, `result`,
`events`, and `mailbox` including `ack_through`. Daemon: `daemon/status.sockets`
(§7). C1 and runtime §8 text for the counter; a user section for `via mcp`
configuration (Claude Code and Codex examples, the time-limit advice of
§5.4).

Tests:
- protocol: initialize with each supported version and an unsupported
  one; `server/discover`; a call before `initialize`; unknown tool and
  schema-invalid arguments are JSON-RPC errors; an over-long line gets
  `-32600` and the server keeps serving; stdin EOF exits 0;
- reads against a fake-vendor daemon with a root (`max_depth` 2), two
  children and one grandchild: each tool's result equals the C1 method's;
  `out_of_scope` for another root, another tree's session and (session
  node) a sibling and the parent;
- `wait` past 30 s: at least two C1 steps on two connections, progress
  notifications with increasing `progress` only when a token was sent,
  `timed_out` result at the bound; MCP cancellation mid-wait closes the
  connection and the daemon's waiter is released (no response sent);
- `mailbox` with `ack_through` acks then reads; a lower `ack_through`
  leaves the cursor;
- sockets: with 32 connections held by blocking reads, a server's call
  retries and succeeds when one is released, and gets `daemon_unreachable`
  (`no_socket`) when none is within the bound; `daemon/status.sockets`
  counts the refusals;
- guard: a standalone server started by a fake-vendor process that the
  daemon launched answers `not_authorized` (`under_via_agent`) on every
  call; started outside, it works;
- secrecy: a Boolean scan of stdout, stderr and every result for the
  handle's bytes finds none.

## M2. Mutating tools

Scope: `delegate` (generated key, derived child handle, §3.2), `send` with
`queue`, `steer` and `auto` and their derived keys (§3.3), `cancel` (plain
and tree, §3.8), `close` (plain and tree), `outcome_unknown` (§4.2) and the
self-target rule (§6.3). `delegate` accepts `delegation` and passes it
through (Core refuses it until M4: `invalid_params` naming `delegation`).

Tests:
- `delegate` under a root: the child is the root's; a repeat with the same
  `key` replays the receipt (same session id); without `key` a generated
  one is returned and replays too; `bound_exceeds_parent`, `tree_limit` and
  `tree_deadline_passed` pass through with their `data`;
- the derived handle authenticates nothing by itself beyond the child (the
  root handle does the work), and appears in no output;
- `send queue` then `send queue` with the same key replays; `send steer` on
  the fake vendor's steerable turn; `auto` on an idle session queues, on a
  running steerable turn steers, on a route refusing steer queues; a
  repeated `auto` replays both stored outcomes; an uncertain steer (fake
  vendor never acknowledges) is returned and nothing is queued;
- `close` of the node and `cancel` of the node's own turn are
  `out_of_scope`; tree `cancel` with the node works; `close` of a child
  with open children is `children_open`; tree `close` of a child works;
- a failpoint drops the daemon's reply to a `delegate`: the tool returns
  `outcome_unknown` with the key, and repeating with it returns the
  receipt.

## M3. Live check of part A (coordinator-run)

No code unless a defect is found. Checks L-A1 and L-A2 (spec §12): Claude
Code (`claude -p --mcp-config`, Haiku) and Codex (`codex exec` with
`-c mcp_servers.via…`, `gpt-6-luna`) as clients of a standalone server on a
fresh root delegate one Codex child each, wait for it past 60 s, read its
result, ack the notice and close it. Record: the MCP version each client
sends (or whether it probes `server/discover`), whether progress arrived,
the peak `sockets.in_use`, tool-description token cost (from the clients'
tool listing), and any call the model formed wrongly. L-A2: a VIA-spawned
Claude child whose user configuration lists a standalone `via mcp` gets
`not_authorized`.

Exit: the owner reviews the record before M4 starts (owner question Q1).

## M4. Core: delegation credential (part B core)

Scope (§6.2): `spawn.delegation` with its refusals, frozen in the session's
`params`, in the receipt's `effective` and in `status`;
`params.delegation` in every route's capabilities (`native` only on the
fake route in this slice); the registry, mint at lane open, the file
(`<runtime>/mcp/`, modes, contents), revocation at lane end and the start
sweep; the handle-check rule with the running-turn condition; the C2
launch input `delegation` (§8.1); `via mcp --credential-file` (injected
mode: no auto-start, no guard); `via spawn --delegation`. The fake adapter
injects the server, and a fake-agent scenario starts it and calls tools.

Tests:
- refusals: `delegation` outside a tree, at `max_depth`, on a route that
  declares it unsupported, on `resume`; accepted at depth 1 with
  `max_depth` 2;
- the authority matrix of §6.2, each row, through the injected server and
  directly over C1 with the credential: descendants yes; spawn under S,
  ack of S, tree cancel of S yes; S itself, its parent, a sibling, another
  tree no; everything no while S has no running turn;
- revocation: after S's turn ends and its lane retires, after `close`,
  after a tree close, after a daemon restart the credential is
  `invalid_handle`; the file is gone; the start sweep empties a directory
  left by a killed daemon;
- nesting: S delegates C with `delegation: true` at depth 2 under
  `max_depth` 3; C's server spawns under C only;
- bounds: S's `delegate` with a wider bound than S's is
  `bound_exceeds_parent` naming S; with the ceiling's, naming the root;
- secrecy: Boolean scans of the Store, events, envelopes, `status`,
  tracing output, evidence files and the fake vendor's recorded argv and
  environment find no credential bytes (the file path is allowed in argv);
- keyed retry across lanes is `idempotency_conflict` (§6.4).

## M5. Claude injection

Scope (§8.2): Claude's `params.delegation` `native`; argv gains
`--mcp-config <json>` and `mcp__via_session__*` in `--allowedTools` only
when the launch input asks; the `system/init` check for §8.1's warning;
argv fixture tests for every mode (default, restricted, MCP off); the
Claude packet's §4 text.

Tests: argv fixtures; a fake Claude that reports the server failed in its
init gives `delegation_unavailable` and the turn still runs; reserved
`vendor_args` still refuse `--mcp-config` and `--allowedTools`.

Live (coordinator-run): L-C1 and L-C2 (spec §12), with peak
`sockets.in_use` recorded.

## P-C. Codex probe (one live run, no code)

Answer P-C1–P-C4 (spec §8.3) on the qualified Codex version with a
throwaway VIA state directory: per-thread `config.mcp_servers` starts a
server for that thread only; the server reaches a Unix socket under
`read_only` and `workspace_write` with `network: false`; `approve` runs
calls under `approvalPolicy: "never"` with no approval request; the entry
is applied again at `thread/resume`. Record the evidence in the Codex
packet. If P-C1 or P-C3 fails, Codex stays `unsupported` with the reason;
if P-C2 fails, Codex declares delegation for `full` only.

## M6. Codex injection

Scope (§8.3) as P-C allows: the per-thread `config` entry on `thread/start`
and `thread/resume`; `params.delegation` per P-C; the startup-status
warning; Codex packet text.

Tests: request fixtures for start and resume with and without delegation;
two sessions on one shared server, one with delegation, get exactly their
own entries; `config_hash` unchanged by delegation.

Live (coordinator-run): L-X1 (spec §12).

## Deferred

- OpenCode injection (spec §8.4): revisit with a per-session MCP mechanism
  on a shared server.
- Pi injection (spec §8.5): revisit with an owner decision on a VIA-written
  extension.
- MCP 2026-07-28 lifecycle (decision record §7).
- Socket multiplexing or a larger slot count (decision record §3.5).
