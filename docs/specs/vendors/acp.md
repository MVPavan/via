# Generic ACP route (`acp`) contract

Status: **design candidate rev1, 2026-11-13, via-54v phase 1.** Design and
probe plan only: no route code, no live run. It goes to review before any
implementation. Route: one private ACP agent process per VIA turn over
stdio, on the private per-turn lifecycle that Claude Code and Pi already use
([Claude packet](claude-code.md), [Pi packet](pi.md)). This packet
references that lifecycle rather than restating it. It does not override C1,
C2 or the runtime contracts; the changes it needs are proposed in §14.

Authority: [C1](../via-api-v1.md), [C2](../adapter-contract.md),
[runtime contracts](../runtime-contracts.md),
[invariants](../../../.repo-context/invariants.md) (1 credentials, 3 never
fake a verb, 9 native ACP only with no bridges or acpx, 10 never ask, 13
thin wrapper), [routes decision](../../brainstorms/routes-decision.md) §4
items 2 and 4, [access methods](../../brainstorms/access-methods.md) §4.4
and §6 layer 2 (the route criteria). Research input:
[ACP research](../../brainstorms/research/acp.md) and the
[Gemini](../../brainstorms/research/harnesses/gemini.md),
[OpenCode](../../brainstorms/research/harnesses/opencode.md) and
[Cursor](../../brainstorms/research/harnesses/cursor.md) notes, re-verified
here against source.

Labels: **source** (the vendor's code at the version named), **schema**
(the ACP schema or protocol docs at the tag named), **docs** (vendor
documentation), **repo** (this repository's code or specs), **to probe**
(unverified; a script in `scratchpad/acp-probes/` covers it), **proposal**.
`E<n>` cites §13.

## 0. Decisions

| # | Decision | Basis |
|---|---|---|
| ACP-1 | Route `acp`: one shared transport with one qualified flavor per agent; harness strings `acp:gemini`, `acp:opencode` (C1 §4 already lists `acp:<agent>`); later `acp:cursor` | §10; E01 |
| ACP-2 | Topology: one private agent process per VIA turn (`ConnectionKind::PerTurn`), reopened each turn by `session/resume`, or by `session/load` where its replay is fenced | §2 |
| ACP-3 | No client duties: `initialize` advertises `fs` read/write false and `terminal` false; every agent-to-client request other than `session/request_permission` is answered JSON-RPC `-32601` and recorded as declined | §6.3; E04, E05, E20, E30 |
| ACP-4 | Never ask: each flavor launches in its vendor's no-prompt configuration and VIA verifies the echo; a permission request that still arrives is declined (A5: the `reject_once` option, else `reject_always`, else `cancelled`), recorded as `vendor.request_declined`, never as `action.denied` or as enforcement | §6.1; E06, E21, E31 |
| ACP-5 | Bound `full`, `network:true` only, for every flavor | §6.2 |
| ACP-6 | Cancel: `session/cancel`; `Acknowledged` only on a `session/prompt` response with `stopReason:"cancelled"` after VIA's cancel; cleanup from Host's group evidence | §7.1; E07 |
| ACP-7 | Steer `unsupported` on every first flavor (OpenCode's `_session/steering` fails the never-leak rule, §9.1) | E33 |
| ACP-8 | Recover `unsupported`: `Unknown`, `Dead` only with Host-confirmed death, no resend | §7.4 |
| ACP-9 | Frames: 1 MiB NDJSON line, runtime §8's staging and C2 A1's observation bounds, as the other private routes; one VIA reply outstanding; no unbounded queue | §8 |
| ACP-10 | Generation fencing by construction: each turn's process is its own connection; JSON-RPC IDs are VIA-minted per connection and paired by ID and method | §8.2 |
| ACP-11 | Prompts whose first non-whitespace character is `/` (both flavors) or `$` (Gemini) are refused before submission: the vendor would run them as commands | §3.4; E23, E34 |
| ACP-12 | No model-only routing to an `acp:*` harness; the caller names the harness | §14 |
| GEM-1 | Gemini runs on the owner's normal Gemini login and state (owner, 2026-11-13); VIA never calls `authenticate`, which rewrites the user's settings and can clear the cached credential | §10.2; E22 |
| GEM-2 | Gemini `resume` is `unsupported` until its `session/load` replay is fenced: 0.58.0 does not await the replay before answering | §3.2; E24 |
| OC-1 | OpenCode runs in a VIA-private HOME/XDG root with no login, the free anonymous catalog and the `opencode-serve` route's generated configuration | §10.3; E32 |
| OC-2 | OpenCode reopens with `session/resume` (no replay) and reads the model, effort and mode back (`SettingsMismatch` on a difference) | §3.2; E35 |

## 1. Inspected versions

| Item | Version and location |
|---|---|
| ACP | Spec tag `v1.17.0` of `agentclientprotocol/agent-client-protocol` (commit dated 2026-11-10), schema crate 1.31.0, wire `protocolVersion` 1. Paths: `schema/v1/schema.json`, `schema/v1/schema.unstable.json`, `schema/v1/meta.json`, `docs/protocol/v1/*.mdx`. The research note's "v1.23.0" is the schema crate line of September; the spec tags stop at v1.17.0 |
| Gemini CLI | `@google/gemini-cli` **0.58.0**, installed globally under the nvm Node prefix (Node v22.23.4). ACP code is in the bundle's `gemini-CKAAKWBN.js` (the chunk `bundle/gemini.js` imports): `packages/cli/src/acp/acpSessionManager.ts`, `acpRpcDispatcher.ts`, `acpStdioTransport.ts` and `Session` as bundled; docs `bundle/docs/cli/acp-mode.md` |
| OpenCode | `opencode` **2.2.7** (`opencode --version`), a compiled binary; source at upstream tag `v2.2.7` (commit `fedc6f20`), `packages/cli/src/acp/*.ts`, `packages/cli/src/commands/handlers/acp.ts`, `packages/cli/src/services/standalone.ts`. The binary's embedded bundle carries the same `initialize` body (`_meta:{steering:{supported:true}}`), so the tag matches the install |
| Cursor | Not installed (`agent`, `cursor-agent` absent from `PATH`); §10.4 |

The sources were read in a gitignored scratch copy; nothing of them is
committed. No vendor process was started for this revision except
`--version` and `--help`.

## 2. Topology (ACP-2)

ACP lets one agent process hold many sessions for as long as the client
keeps stdin open, and offers `session/new`, `session/load` (replays history
as `session/update` notifications), `session/resume` (no replay) and
`session/close`, the last three optional (E02). C1 needs continuity across
turns, cancel, deadlines, recovery as `unknown` and never resending. Three
shapes were weighed:

| Shape | For | Against |
|---|---|---|
| **A. One private process per VIA turn** (chosen) | Reuses the reviewed private lifecycle unchanged in kind: Host anchor and own-group cleanup, turn-envelope leftovers (C2 §4.2), the decode fence, R1 (Pi §7.4), `recover` unsupported. No harness-process slot is held between turns. Model, mode and environment are re-applied and re-verified per launch, as Claude and Pi do. A late message cannot cross turns: the process is the generation (§8.2). The `PrivateProtocol` trait already has every hook the ACP turn needs: a pre-start `handshake`, `admit` that may answer the vendor on the control lane, `interrupt`, `terminal`, `after_terminal` (repo `crates/via-routes/src/private/mod.rs`) | Startup cost per turn (Gemini is a Node program; OpenCode starts its own `opencode serve` child, E36). Continuity needs a working reopen on every later turn, not only after a restart |
| B. One long-lived process per VIA session | No reopen between turns while the process lives | Needs the persistent-connection machinery (`prepare`/readiness, idle retirement, connection generations), holds a harness-process slot while idle (default limit 8, against 32 idle lanes), and loses the per-turn leftover destination. It still needs reopen after every retirement and daemon restart, so the reopen path must be correct anyway and is then the rarely tested one |
| C. One process shared by many sessions | Fewest processes | One process death fails every session on it (research §4.4); Gemini fixes approval mode and model per process (argv); OpenCode starts one server per ACP process anyway; per-session cleanup evidence is lost |

Shape A meets every C1 need with existing parts. Its one hard requirement
is a reopen VIA can trust on every turn: `session/resume` where the agent
advertises it, else `session/load` only where the flavor's replay is
complete before the `session/load` response (§3.2). Revisit B only if
per-turn startup is measured to matter (E36 records it); revisit nothing
for C.

The C2 §6.2 Generic ACP column says "per-session agent process"; §14
replaces it.

## 3. Turn lifecycle

`open_session` is logical and does no vendor I/O. Each `run_turn`, after
Core reserved a slot:

### 3.1 Pre-launch and launch

1. Pre-launch checks with no vendor process, on a tracked blocking task as
   Pi §2.1 step 1: the flavor's private directories (OpenCode, §10.3), VIA's
   launch state, then R1 (§7.5). A stop, the daemon force, the wall or the
   session's cancellation ends the turn unlaunched.
2. Launch the flavor's argv with an explicit cwd (the session's frozen cwd)
   and an exact environment (§10). Nothing is written before the handshake.

### 3.2 Handshake (the `PrivateProtocol::handshake` hook)

VIA mints JSON-RPC IDs `via-<turn>-<n>`, unique per connection. Every
request below waits for its paired response under the turn's deadlines.

1. `initialize {protocolVersion:1, clientCapabilities:{fs:{readTextFile:false,
   writeTextFile:false}, terminal:false}, clientInfo:{name:"via",
   version:<via version>}}`. No `elicitation`, `auth`, `session` or `_meta`
   capabilities: OpenCode turns form elicitation, compaction updates and
   child-session updates on only when a client advertises them (E30).
   Checks, each a `handshake_refused` instance refusal (C2 §5, cached by
   program identity and recipe digest):
   - `protocolVersion` is 1;
   - `agentInfo.version` is a string of at most 64 bytes: it is the
     instance version (C2 §5); a missing one gives `vendor_version: null`,
     `untested`, never a refusal by itself;
   - the flavor's required capabilities are advertised (OpenCode
     `sessionCapabilities.resume`; Gemini `loadSession` only for the gated
     path of GEM-2).
2. **New vendor session** (no confirmed ID): `session/new {cwd,
   mcpServers:[]}`. The response's `sessionId` (at most 1 KiB) is held,
   unconfirmed, until acceptance (§3.3). The flavor then applies and
   verifies its settings (§10): Gemini by echo in the `session/new`
   response, OpenCode by `session/set_config_option` replies.
3. **Reopen** (confirmed ID): `session/resume {sessionId, cwd,
   mcpServers:[]}` when `sessionCapabilities.resume` is advertised.
   Otherwise `session/load` only for a flavor whose packet section shows
   the replay complete before the response; there, every `session/update`
   between the `session/load` request and its response is replay: activity
   only, never an observation. Gemini 0.58.0 starts its replay without
   awaiting it and answers at once (`session.streamHistory(...)` is not
   awaited in `loadSession`, E24), so replay can follow the response and
   would then be indistinguishable from the new turn's output. Hence GEM-2.
   OpenCode awaits its replay (`ACPReplay.history` before the response,
   E35), but resume is used there, so no replay happens at all.
   - A JSON-RPC error naming the session (OpenCode `-32602` with
     `data.sessionId`, Gemini "Session not found") is
     `Rejected{SessionGone}`; OpenCode's cwd mismatch (`data.cwd`: the
     vendor session no longer belongs to the session's frozen cwd) is
     `Rejected{Protocol}` with VIA-owned text. No route replaces a missing
     session with a new one (C2 §2 reopen).
   - The request carries the confirmed ID and the response names no other
     session, so a success is the reopen's identity evidence;
     `session.vendor_identity_confirmed` is emitted with acceptance, as for
     a new session.
4. Unsolicited notifications during the handshake
   (`available_commands_update`, `current_mode_update`,
   `config_option_update`, `session_info_update`) are activity. A
   `session/request_permission` before the prompt is protocol.

Any process exit before the handshake completes is `Rejected{Protocol}`
with the Host-confirmed exit and VIA-owned text, as Pi §2.1: the vendor's
words stay in `stderr.log`. A JSON-RPC error to `session/new` with code
`-32000` (ACP's "authentication required") is `Rejected{VendorError}`
with class hint `auth`; any other error to a handshake request is
`Rejected{VendorError}` with the code only (§5.3).

### 3.3 Submission and acceptance

1. Prompt checks with nothing sent: the flavor's prompt restriction
   (ACP-11, §3.4) and size limit (§10), each `Rejected{InvalidParam{prompt}}`
   → `failed(submit_failed)`, `data.field:"prompt"`.
2. Write one `session/prompt {sessionId, prompt:[{type:"text", text}]}`
   with ID `via-<turn>-prompt`. VIA never writes a second `session/prompt`
   on a connection: Gemini aborts a running prompt when another arrives
   (`this.pendingPrompt?.abort()`, E23) and OpenCode refuses one (E33).
3. **Acceptance.** ACP has no prompt receipt: the `session/prompt`
   response is the turn's end. Acceptance is the first of:
   - a turn-evidence `session/update` for the session after the prompt
     line was written: `agent_message_chunk`, `agent_thought_chunk`,
     `user_message_chunk`, `tool_call`, `tool_call_update` or `plan`;
   - a `session/request_permission` for the session;
   - the `session/prompt` success response itself.

   The driver then emits `session.vendor_identity_confirmed` (new or
   reopened ID) and `turn.accepted` with `vendor_turn_id` =
   `via-<turn>-prompt` (the process is the turn, as Pi). Other update kinds
   are session-level activity and never accept.
4. **Rejection.** A JSON-RPC error response to `session/prompt` before any
   acceptance evidence is a definite rejection: `Rejected{VendorError}`
   with the code only, `failed(submit_failed)`. The agent answered the
   request and reported no work. The same error after acceptance is a
   `Failed` terminal (§5.2).
5. **Lost response.** A process exit after the prompt line with no response
   fails `process_exited` with Host's exit report; a transport loss with the
   process unconfirmed is `unknown`. Nothing is resent.

### 3.4 Prompt restriction (ACP-11)

Gemini concatenates the prompt's text blocks, trims them, and runs text
starting with `/` or `$` as a CLI command; a handled command answers
`end_turn` with zero usage and no model call (E23). OpenCode runs `/name`
as a catalog command and returns at once without waiting for its events,
or `/compact`-style builtins as compaction (E34). Either way the caller's
text is not delivered as a prompt, and a command such as `/clear` would
change the vendor session silently. The route therefore refuses such a
prompt with nothing sent. It is a route restriction, stated in the
refusal's VIA-owned message, and judged on the caller's prompt only.

### 3.5 Turn end

The terminal is the `session/prompt` response (§5). After it, close stdin:
both flavors exit on stdin EOF (Gemini's connection closes and runs its
exit cleanup; OpenCode calls `process.exit`, its `opencode serve` child
ending on its lease pipe's EOF, E36). Then S1's close as Claude and Pi:
wait for the exit, Host's group cleanup, the leftover scan, `TurnEnd`. The
exit status is never evidence of success. Never close stdin before the
terminal: EOF ends the connection and, for OpenCode, the process at once,
with no terminal (E36).

## 4. Observations

| Incoming `session/update` | Normalized |
|---|---|
| `agent_message_chunk` (`content.type:"text"`) | `progress {model:true}`; its text appended to the turn's message buffer |
| `agent_message_chunk` other content | `progress {model:true}`; never final text |
| `agent_thought_chunk` | `progress {model:true}`; never final text |
| `tool_call` | `progress`, `tools_started (toolCallId, title or kind)`; a `tool_call` whose `status` is `completed` or `failed` also ends it |
| `tool_call_update` with `status` `completed` or `failed` | `progress`, `tools_ended (toolCallId)` |
| `tool_call_update` otherwise | activity |
| `plan` | `progress {model:true}` (VIA keeps no plan state) |
| `user_message_chunk` | activity (acceptance evidence only) |
| `usage_update` | activity; its `cost` is retained for §4.2 |
| `available_commands_update`, `current_mode_update`, `config_option_update`, `session_info_update` | activity |
| unknown `sessionUpdate` kind, or a `session/update` for another `sessionId` | activity; no observation (C2 rule 6); another session's update during a turn is protocol only for a flavor that must not emit one (none so far) |
| any other notification, `_`-prefixed included | activity |

IDs, titles and kinds are bounded to 1 KiB (C2 A1); a longer one is
truncated for the observation, never a protocol failure, because tool
titles are vendor text. Tool content (`diff`, `content`, `terminal`) is
never copied into observations.

### 4.1 Final text

ACP has no final-message marker. The final text is the text of the
`agent_message_chunk` updates received after the turn's last tool event
(`tool_call` or `tool_call_update`), in order, when the stop reason is
`end_turn`, `max_tokens` or `refusal`; with no tool event, all of the
turn's message text. It is sent as completed C2 `final_text` pieces after
the terminal response. Thought chunks and text before the last tool event
are never final text. Text from a cancelled, failed or `max_turn_requests`
turn is not final text. Gemini's `[MODE_UPDATE] <mode>` chunk, which it
emits as `agent_message_chunk` when the approval mode changes (E25),
cannot occur because VIA never changes the mode after launch; if one
arrives it is protocol.

The buffer is bounded by C1's final-text limit (64 MiB, in pieces), as
Claude and Pi.

### 4.2 Usage and cost

Per flavor, because stable ACP has no per-turn usage: stable `usage_update`
carries context occupancy and an optional cumulative session cost; the
`usage` member of the `session/prompt` response is **unstable** in schema
1.31.0 (E03).

| Flavor | Tokens | Cost |
|---|---|---|
| Gemini 0.58.0 | Turn aggregate from the response's vendor `_meta.quota.token_count` (`input_tokens`, `output_tokens`, summed per model call by Gemini, E26): C1 `input` = `input_tokens`; `output`, `cached_input`, `reasoning_output` and `total` `null` (Gemini's count is the API's `candidatesTokenCount`, which excludes thinking tokens, so `output` would undercount; E26 **to probe**). A response without `_meta.quota` (cancelled, error) is an all-`null` aggregate. Scope `turn` | Unavailable: Gemini sends no `usage_update` and no cost (E26) |
| OpenCode 2.2.7 | Turn aggregate from the response's unstable `usage` (`inputTokens`, `outputTokens`, `thoughtTokens`, `cachedReadTokens`, `cachedWriteTokens`, `totalTokens`), summed by OpenCode over the root session's steps; absent `thoughtTokens`/`cached*` mean 0 (source writes them only when positive, E27). Same mapping as `opencode-serve` §12. Child sessions and compaction are not counted (E27), as on `opencode-serve`. Missing `usage` → all-`null` | The last `usage_update.cost` with `currency:"USD"` before the response: scope `session_cumulative`, provenance `reported` (`info.cost` is the session total, E27). A value below the driver's previous one warns `cost_counter_reset` as Claude |

A route that lost delivery of the response gets no aggregate; the turn's
tokens are then `null`.

## 5. Terminal, stop reasons and failures

### 5.1 Stop reasons

| `stopReason` | Terminal |
|---|---|
| `end_turn` | `Completed`, `end_turn` |
| `max_tokens` | `Completed`, stop reason `budget`, vendor reason kept |
| `max_turn_requests` | `Failed`, class hint `budget_exceeded`, stop reason `max_steps`, vendor reason kept (Claude's `error_max_turns` precedent: a vendor limit VIA did not set). Gemini also reports a detected loop this way (E26) |
| `refusal` | `Completed`, stop reason `refusal` (C2 §6.2's existing ACP row) |
| `cancelled` | `Interrupted`, stop reason `interrupted`; acknowledgement per §7.1. Without VIA's cancel Core disposes it as a vendor terminal (C1 §7.6) |
| anything else | `Failed`, stop reason `other`, class hint `vendor_error`, `vendor_stop_reason` when a C2 §2 safe token, else `unknown` |

### 5.2 Error responses after acceptance

A JSON-RPC error response to `session/prompt` after acceptance is a
`Failed` terminal with `vendor_code` = the integer code (and OpenCode's
`data.errorName` when it is a C2 §2 safe token). Class hints, from codes
and names only:

| Evidence | Class hint |
|---|---|
| code `-32000` (ACP auth required); Gemini code 401 or 403; OpenCode `errorName` `provider.auth` | `auth` |
| Gemini code 429; OpenCode `provider.rate-limit` | `rate_limit` |
| OpenCode `provider.quota` and the 2.2.x usage limits (`opencode-serve` §12's table) | `budget_exceeded` |
| `-32602`, `-32600`, `-32601`, `-32700` | `protocol` (VIA sent something the agent could not take) |
| anything else | `vendor_error` |

Gemini passes the provider's HTTP status as the JSON-RPC code
(`RequestError(errData.status ?? 500, …)`, E26).

### 5.3 Failure text

C2 §2 (via-8w4) applies unchanged: no JSON-RPC `message`, `data` text,
stderr or chunk text enters `detail`, `vendor_code` or any failure text.
VIA keeps the integer code, OpenCode's `errorName` and `service` tokens
and Gemini's numeric status, inside its own wording, for example
`the ACP agent reported a failed prompt (code 429)`. Gemini's
`getAcpErrorMessage` and OpenCode's `safeMessage` are vendor text and may
quote provider bodies.

## 6. Never-ask, declines, client duties and bound

### 6.1 Permission requests (A5)

Each flavor launches in its vendor's no-prompt configuration (Gemini
`--approval-mode yolo`, verified by the `currentModeId` echo; OpenCode's
generated `"permission":{"*":"allow","question":"deny"}`). A
`session/request_permission` that still arrives is answered on the control
lane within A6's 5 s:

1. the first option with `kind:"reject_once"`; else the first with
   `kind:"reject_always"`; else `{outcome:{outcome:"cancelled"}}`;
2. after the reply is written, `vendor.request_declined
   {vendor_method:"session/request_permission", summary:<toolCall.title,
   ≤ 256 B>, blocking:true}`.

VIA never selects an `allow_*` option. A decline is never reported as an
`action.denied` and never counted as enforcement: the agent may retry the
action another way, and under `full` nothing was out of bound. Effects:
Gemini maps `reject_once` (`optionId:"cancel"`) to a tool error "canceled
by the user" and the turn continues (E21); OpenCode replies `reject` to
its server (E31). `reject_always` is chosen only when no `reject_once`
exists: it can persist a rule in the vendor's own policy, which is still
a denial.

A permission request arriving after VIA sent `session/cancel` is answered
`cancelled`, as the spec requires (E07).

### 6.2 Bound (ACP-5)

No first flavor offers a sandbox VIA can verify over ACP. Only
`{mode: full, network: true}` is claimable (`bounds:["full"]`,
`network_control:false`); limited modes and `network:false` are
`bound_unsupported` naming `acp`; nonempty `extra_write_dirs` is
`invalid_params`. All before vendor I/O (C1 §4.2's ACP row, unchanged).
Gemini's `plan` mode and `--sandbox`, and OpenCode's permission rules, are
not containment and are not offered.

VIA claims only: the no-prompt configuration was applied and echoed, the
requested model (and OpenCode effort and mode) was applied and read back,
no client duty was offered, and every agent request was answered. Never:
containment, tools staying in cwd, or network isolation.

### 6.3 Client duties and unknown requests (ACP-3)

| Agent-to-client request | VIA's answer |
|---|---|
| `session/request_permission` | §6.1 |
| `fs/read_text_file`, `fs/write_text_file`, `terminal/*`, `elicitation/create`, any `_`-prefixed or unknown method | JSON-RPC error `-32601` with the incoming ID within 5 s, then `vendor.request_declined {vendor_method, summary:"", blocking:true}` |
| a request whose `id` is missing or not a string or integer | protocol (it cannot be answered) |

With `fs` false and `terminal` false neither first flavor calls them
(source): Gemini's file service falls back to local disk per call when the
capability flag is false (`AcpFileSystemService.readTextFile` checks
`this.capabilities.readTextFile`, E20) and its shell tool never asks for
a client terminal; OpenCode reads only `elicitation`, `session.compaction`
and its `opencode/child-session-updates` meta from the client capabilities
(E30). Agents that need client fs or terminal duties (Devin) are excluded,
a stated restriction (REPORT §7.1).

Agent-to-client notifications: `session/update` (§4); `$/cancel_request`
for a request VIA already answered is activity; anything else is activity.

## 7. Cancel, deadlines, close, cleanup and recovery

### 7.1 Interrupt (ACP-6)

1. Write `{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":ID}}`
   on the control lane. It is a notification: no reply.
2. Answer every pending `session/request_permission` with `cancelled`
   (spec, E07).
3. `Acknowledged` needs the `session/prompt` response with
   `stopReason:"cancelled"` read after the cancel was written. A
   `cancelled` response before the cancel was written is a vendor
   terminal without a VIA cancel. An error response or `end_turn` after
   the cancel keeps its own terminal; the cancel's outcome is then
   `requested`.
   - Gemini aborts the prompt's signal; the loop returns `cancelled` at its
     next check, after the running tool returns (tools receive the abort
     signal) (E07, source). Cancel with no prompt running throws inside the
     notification handler and is ignored.
   - OpenCode interrupts its server session, waits up to 5 s for its event
     stream to drain (`CancelDrainTimeout`), marks open tool calls
     `Cancelled` and answers `cancelled` (E07, source).
4. Keep reading until the response or the active cutoff (the stop order's
   `force_at`, else the stall's, else the wall), then close stdin and run
   S1's close as Pi §7.1 step 3: with no response, no terminal is retained
   and the order decides the turn.
5. Cleanup: as every private per-turn route, `Quiescent` only with
   `GroupAbsent` for the agent's own group. Gemini's and OpenCode's tool
   processes may run in their own groups: escapees are leftovers (C2 §4.2),
   found through the inherited marker (E28, E37 **to probe**).

**Wall cleanup step:** a Host force close with no cancel, as Claude and
Pi (C2 §4.1).

**Stall.** `interrupts_on_stall`: the Adapter's stall before the terminal
sends `session/cancel` as an internal stop order (C2 A1), as Pi's abort.

### 7.2 Deadlines

Core owns wall and idle deadlines; every update in §4's table that yields
`progress` resets idle at its decode instant through the private decode
fence. Gemini's own `maxSessionTurns` setting and OpenCode's provider
retries can lengthen or end a turn; neither is VIA's deadline.

### 7.3 Close

Per turn: stdin EOF after the terminal, then S1's close. Between turns no
process is live, so C1 `close` of an idle session does no vendor I/O; VIA
never sends `session/close` or `session/delete`, so vendor history is never
deleted. Close of a running turn: §7.1, then EOF; Force: Host's verified
anchor own-group stop.

### 7.4 Recovery (ACP-8)

As Claude and Pi: owned stdio cannot be rejoined; `Unknown`, `Dead` only
with Host-confirmed death; no resend. Recovered turns carry
`leftovers: null`.

### 7.5 R1: no launch beside an unresolved predecessor

Pi's R1 (Pi §7.4) is reused unchanged: before launch, Host's
`session_predecessors_resolved` must prove every earlier launch of this VIA
session gone, else `Rejected{UncertainPredecessor}`. Both flavors write
their session store from the agent process (Gemini's chat file, OpenCode's
server database), and a surviving predecessor writing the same vendor
session beside a new one is the hazard R1 already covers. No new mechanism.

## 8. Bounds and fencing

### 8.1 Frames and queues (ACP-9)

| Resource | Bound | Full or exceeded |
|---|---|---|
| Inbound NDJSON line | 1 MiB including LF (runtime §8 default, `skip_oversize:false`) | The connection fails `overflow`, the first 64 KiB in `undecoded.bin`, as Claude and Pi. ACP tool updates can carry whole-file diffs (`tool_call.content[].diff.oldText/newText`, E21), so a large-file edit can exceed it; L1 measures line sizes before any change |
| Route staging | 1,024 messages, 4 MiB per connection | Fails the connection (runtime §8) |
| Hop read-ahead | the private lifecycle's `READ_AHEAD`, as Pi | Route stops reading; never grows |
| C2 observations | 1,024 items, 4 MiB per session; 256 KiB per payload; 1 KiB IDs and names | C2 A1 |
| Outbound | one VIA request in flight in the handshake; one `session/prompt`; at most one decline reply outstanding: `admit` writes a reply and waits for its write before reading the next message, so a request flood stalls reading rather than queueing | — |
| Pending agent requests | none held: each is answered before the next message is admitted | — |
| Control lane | Wire's 8 commands, 64 KiB: the cancel (≤ 1.2 KiB with a 1 KiB session ID) plus one reply (≤ 2.5 KiB with a 1 KiB request ID and option ID) | C2 §2 lanes |
| JSON structure | depth 64, 65,536 nodes per message (runtime §8) | protocol |
| Prompt line | per flavor (§10): the vendor's own input limit, or a limit keeping its echoes under 1 MiB | `invalid_params` naming `prompt` before receipt |

Unlike T3's ACP driver (unbounded request, output and event queues and line
buffer, REPORT §5), every lane here is the existing bounded private route.

### 8.2 Runtime-generation fencing (ACP-10)

T3 and AO fence late responses because their ACP hosts outlive turns. Here
the process is one turn's connection and dies with it, so no message of one
turn can reach another's. Within a connection, a response is paired by its
VIA-minted ID **and** the method VIA sent with it; an unknown ID, a second
response to one ID, or a response whose shape does not fit its method is
protocol. Session-level updates are attributed to the turn's one session;
an update naming another `sessionId` is activity (§4).

## 9. Capabilities

| Surface | `acp:gemini` (0.58.0) | `acp:opencode` (2.2.7) |
|---|---|---|
| spawn | native | native |
| resume | **unsupported**: "session/load replay is not fenced on this agent" (GEM-2) | native: `session/resume`, settings read back (**to probe** E35, E38) |
| steer | unsupported: "no native mid-turn input" | unsupported: "`_session/steering` can leave queued input for a later turn" (§9.1) |
| cancel | native (E07 **to probe**) | native (E07 **to probe**) |
| close | native | native |
| instructions | unsupported: "no per-session system prompt over ACP" (§10.2) | native: a per-session instruction file in the generated configuration (**to probe** E39) |
| output_schema | unsupported | unsupported |
| effort | unsupported: "no effort control over ACP" | native: the `effort` config option, judged against the model's variants in `run_turn` as `opencode-serve` (C2 AD18) |
| max_steps | unsupported | unsupported |
| bounds / network_control | `["full"]` / false | `["full"]` / false |
| recover | unsupported | unsupported |
| usage | tokens `turn` (input only, §4.2), cost unavailable | tokens `turn`, cost `session_cumulative` `reported` |
| models | bundled per flavor; checked at the handshake | bundled per flavor; checked at the handshake |

Unsupported verbs are refused by name (invariant 3). Non-null
`output_schema`, `max_steps`, Gemini `effort` and Gemini `instructions`
are refused before any receipt.

### 9.1 Why not OpenCode's steer

OpenCode advertises `_meta.steering.supported` and serves
`_session/steering {sessionId, prompt}`: it checks that the session is
active, else answers `promptRequired`, else submits the input with
`delivery:"steer", resume:false` and answers `injected` (E33). It cannot
start a turn, which is the property REPORT §7.2 asks for. It fails C2's
rule that input never reaches a successor: the source comment says a
session that went idle after the check "keeps the steer queued instead of
starting a turn", and `injected` is returned either way. The queued input
then enters whatever prompt runs next on that session, a later VIA turn.
`injected` is also not delivery evidence. Revisit with a delivery event
and a withdrawal for queued input; until then `unsupported`.

## 10. Flavors

### 10.1 Shared and per-flavor

| Shared transport (one implementation) | Per flavor (closed enum, compiled) |
|---|---|
| NDJSON JSON-RPC 2.0 framing, ID minting and pairing, typed messages; the private per-turn lifecycle; `initialize` with no duties; session new/resume/load selection; prompt submission and acceptance; §4 normalization and final text; §6 declines and `-32601`; §7 cancel, stall and close; §8 bounds; R1; failure-text rule | launch argv and environment; private state; version source; required capabilities; settings application and readback; reopen method; prompt limit and restriction; usage extension; error-code table; instructions; inherited configuration; reserved `vendor_args`; extension methods (Cursor) |

Code shape (proposal): `crates/via-routes/src/acp/` implements
`PrivateProtocol` once, parameterized by a small flavor profile (which
reopen, which settings checks, which extension notifications are
activity); `crates/via-adapters/src/acp/` holds `plan`, launch and
normalize per flavor, one `Adapter::Acp` variant per configured `acp:*`
harness. The route ID is `acp` for every flavor; each flavor has its own
`adapter_version` and `checked` set.

### 10.2 Gemini (`acp:gemini`)

| Aspect | Contract |
|---|---|
| Launch | `gemini --acp --approval-mode yolo -m <model>`, the resolved `gemini` script path as program (Node runs it through its shebang). Never `-y`, `--skip-trust`, `-r`, `--session-id`, `-p`, `-i` or `-d` |
| Environment | Empty, plus `HOME`, `PATH` (the daemon's, which must reach `node`), `LANG=C.UTF-8`, `GEMINI_CLI_NO_RELAUNCH=1` and Host's `VIA_PROCESS_MARKER`. Without `GEMINI_CLI_NO_RELAUNCH`, `bundle/gemini.js` re-spawns itself as a child with memory flags and the parent ignores SIGINT, SIGTERM and SIGHUP (E29), which slows Host's graceful stop. No `GEMINI_API_KEY`, `GOOGLE_*`, proxy or caller variables |
| State and auth | The owner's normal Gemini login and state under `~/.gemini`, as Claude and Codex use theirs (GEM-1). VIA never reads, copies or logs `~/.gemini` and never calls `authenticate`: Gemini's handler writes `security.auth.selectedType` into the user's settings and clears the cached credential file when the method differs (E22). `session/new` authenticates from the user's selected auth type itself; an error there is `-32000` → `Rejected{VendorError}`, class hint `auth`. Gemini records the session's chat under the owner's Gemini project directory, its normal behaviour |
| Terms | Gemini's research note found Google's terms unclear for a third-party client using personal OAuth through ACP. Recorded as this adapter's terms status (invariant 1: not a gate); the owner chose the normal login |
| Version | `initialize.agentInfo.version` (`getVersion()`; E04). `checked`: none until the probes pass; then 0.58.0 |
| Never-ask | `--approval-mode yolo`; the `session/new` response's `modes.currentModeId` must be `yolo`. Gemini forces `default` in an untrusted folder (`Approval mode overridden to "default" because the current folder is not trusted`) and refuses `yolo` under `security.disableYoloMode` or admin secure mode (E25). A mismatch is `Rejected` with `handshake_refused` and the VIA-owned message "Gemini did not apply approval mode yolo (is the workspace trusted?)", never cached (it depends on the cwd and the owner's settings). Folder trust is the owner's: VIA does not pass `--skip-trust` (Q2). `ask_user` is excluded in ACP mode (source) |
| Model | `-m <model>`; the `session/new` response's `models.currentModelId` must equal it, else `Rejected{InvalidParam{model}}`. `models.availableModels` is recorded as the live list. Whether an unknown `-m` value is refused there or only at the first model call is E40 **to probe**. Bundled catalog: the cheapest Flash-class model for live checks is `gemini-3.1-flash-lite` (`DEFAULT_GEMINI_FLASH_LITE_MODEL` in 0.58.0; availability to the owner's account E40) |
| Effort, schema, steps, instructions | Unsupported (§9). Gemini has no per-session system prompt over ACP and does not advertise the stable `sessionCapabilities.systemPrompt` (schema 1.30.0). Revisit when it does |
| Prompt | Restriction `/` and `$` (§3.4). Limit: JSON-encoded prompt ≤ 524,288 bytes, as Pi, so that Gemini's replay of the user message (when GEM-2 is lifted) stays under the 1 MiB line |
| Reopen | `session/load` exists and replays history without awaiting it (E24): GEM-2. Gemini advertises no `resume` or `close` (E04) |
| Usage | §4.2 |
| Inherited configuration | Gemini loads the user's and (in a trusted folder) the project's settings: hooks, MCP servers, extensions (plugins), skills, subagents and `GEMINI.md` files. No switch is applied and none is verified, so every category is `unknown` with `config_switch_unverified` until E41 records live evidence of the defaults; `off` cannot be applied (`-e`, `--allowed-mcp-server-names` are unverified) |
| Reserved `vendor_args` | `--acp`, `--experimental-acp`, `--approval-mode`, `-y`/`--yolo`, `-m`/`--model`, `-p`/`--prompt`, `-i`/`--prompt-interactive`, `-r`/`--resume`, `--session-id`, `--session-file`, `--list-sessions`, `--delete-session`, `-o`/`--output-format`, `-s`/`--sandbox`, `--skip-trust`, `--policy`, `--admin-policy`, `--allowed-tools`, `-e`/`--extensions`, `-l`/`--list-extensions`, `--allowed-mcp-server-names`, `--include-directories`, `-w`/`--worktree`, `-d`/`--debug`, `--raw-output`, `--accept-raw-output-risk`, `--screen-reader`, `-v`, `-h`, operands and `--` |
| Live model | The cheapest Flash-class model the owner's login lists (owner, 2026-11-13) |

### 10.3 OpenCode (`acp:opencode`)

| Aspect | Contract |
|---|---|
| Launch | `opencode acp` (the resolved binary). `opencode acp` starts its own `opencode serve --stdio --port 0` child with a lease pipe on its stdin, inheriting the environment, and connects to it over loopback HTTP with a generated password (E36). The server is expected in the turn's process group (it is not spawned detached in source; `p01` records the tree and process groups); it ends on the lease's EOF when `opencode acp` exits |
| Private state | `<vendor_state_dir>/acp-opencode/` with the seven private directories of `opencode-serve`'s namespace (`home`, `config`, `data`, `state`, `cache`, `runtime`, `tmp`), managed 0700 (runtime §6.1). A separate root from `opencode-serve`'s: that route's anchor holds an exclusive lock on its data root (C2 A8), and `opencode acp` would start a second server on it. One root shared by concurrent `acp:opencode` turns, as the vendor's own TUIs share one data directory; E42 **to probe** |
| Environment | `opencode-serve` §4.1 without `OPENCODE_PASSWORD` (the ACP process makes its own): empty, plus `PATH`, `LANG=C.UTF-8`, the seven private variables, `OPENCODE_CONFIG_CONTENT`, `OPENCODE_DISABLE_AUTOUPDATE=1` and Host's marker |
| Configuration | `opencode-serve` §4.2's generated document (`permission` `*: allow`, `question: deny`, `default_agent:"via"`, the `via` agent), plus `"instructions":[<path>]` naming the session's frozen instruction file when the session has instructions (E39 **to probe**) |
| Auth and model access | No login; the vendor's anonymous free catalog. Live model: a free one listed by the `model` config option, `opencode/mimo-v2.6-flash-free` on `opencode-serve`'s evidence (OC-1). A project's own provider configuration applies, as on `opencode-serve` |
| Version | `initialize.agentInfo.version` (`OPENCODE_VERSION`, E04). As `opencode-serve`, run only checked versions? Proposed **no**: unlike the shared server, an `acp:opencode` turn's process is private, so the general rule applies (`untested` with the warning); Q4 |
| Required capabilities | `loadSession` is not used; `sessionCapabilities.resume` required |
| Settings | New: after `session/new`, `session/set_config_option` for `model` (the value as advertised, `provider/id`), `effort` when requested (`default` when not), `mode` = `via`; each reply's `configOptions[].currentValue` must equal the value set, else `Rejected{InvalidParam{model|effort}}` or `Rejected{SettingsMismatch{Agent}}`. Reopen: `session/resume`'s `configOptions` must equal the frozen values, else `Rejected{SettingsMismatch{Model|Agent}}` with nothing sent. OpenCode's `-32602` with `data.modelId` or `data.effort` is `InvalidParam` |
| Effort | Model variants from the `effort` option's values (present only when the model has variants); validated in `run_turn` (C2 AD18). `default` and omitted are one value |
| Prompt | Restriction `/` (§3.4). Limit: `opencode-serve`'s, JSON-encoded prompt plus cwd ≤ 1,040,384 bytes, since the ACP process posts the prompt to its server. The ACP SDK's own incoming limit (32 MiB) is not binding |
| Reopen | `session/resume` (no replay). OpenCode checks the session's directory against `cwd` (`SessionDirectoryMismatchError`) |
| Usage | §4.2 |
| Inherited configuration | As `opencode-serve` §4.5: the private root removes user-level configuration; project configuration in the cwd applies; every category `unknown` with `config_switch_unverified`, except skills requested `off` (a deny rule in the generated document). Claimed only after E41 |
| Reserved `vendor_args` | Non-empty `vendor_args` refused, as `opencode` (C1 §4): `opencode acp` has only `--login`, `--log-level` and `--print-logs` |
| Prompt submission detail | OpenCode submits the prompt to its server with `delivery:"steer"` and waits for the execution's end (E34); unknown slash commands are plain text |

### 10.4 Cursor (`acp:cursor`), later

Cursor's CLI is not installed here, so nothing below is verified on a
binary. What is known (Cursor docs, AO's binding, REPORT §7.1):

| Aspect | Known | Waits for a live install |
|---|---|---|
| Launch | `agent acp` (docs), registry `cursor-agent acp`; NDJSON over stdio; AO adds `--auto-review` or `--force` as launch modes | Which launch mode gives never-ask without granting more than `full`; whether approval modes change only by restart |
| Version | Registry `2026.09.18`; AO's minimum tested `2026.08.11`; `--version` can stall | A version source: `agentInfo.version`, else the install path |
| Auth | `agent login` state, or `CURSOR_API_KEY`/`CURSOR_AUTH_TOKEN`; ACP auth method `cursor_login` | Whether `session/new` works from the login without `authenticate` |
| Sessions | `session/new`, `session/load`; no `session/close` | Whether `load` replay is fenced; whether `resume` exists |
| Extensions | `cursor/ask_question` and `cursor/create_plan` (and underscore aliases) are blocking agent requests | Their decline bodies: `-32601` may fail the turn; a flavor-specific "no answer" reply may be needed |
| Model and effort | AO uses `parameterizedModelPicker`, translating aliases and effort names | The config option or extension that carries them |
| Instructions | AO sends them as first-prompt text; the tested version ignored rules and embedded resources | — |
| Usage | Not promised over ACP | Whether `usage_update` or a response `usage` exists |
| Terms | Proprietary; the research note marks Cursor's terms the most doubtful | Owner terms status |

The Cursor flavor is a new section of this packet, with its own probes,
once the CLI is installed and logged in.

## 11. Required fixture tests (none run by this design)

A scripted stdio fake ACP agent shaped like the sanitized probe transcripts.
Selection: `cargo nextest run --locked --workspace -E 'test(/^acp_/)'`.

| Test | Decisive assertion |
|---|---|
| `acp_plan_pure` | `describe` starts nothing; per-flavor refusals before receipt (limited bounds, `network:false`, `extra_write_dirs`, `output_schema`, `max_steps`, Gemini `effort` and `instructions`, Gemini `resume`, steer); model-only routing never selects `acp:*` |
| `acp_handshake` | `protocolVersion` other than 1, a missing required capability → `handshake_refused`, cached; a missing `agentInfo.version` → `untested`; exit before the handshake → `Rejected{Protocol}`, stderr unread; `-32000` at `session/new` → `Rejected{VendorError}`, hint `auth` |
| `acp_never_ask_echo` | Gemini mode echo `default` → `handshake_refused`, not cached; OpenCode readback mismatch → `SettingsMismatch`, nothing sent |
| `acp_reopen` | Resume with the confirmed ID; a missing session → `SessionGone`, never a new session; a cwd mismatch → `Rejected{Protocol}`; an unconfirmed turn 1 lets turn 2 create |
| `acp_load_replay_fence` | For a flavor marked fenced, updates before the load response are activity only; an unfenced flavor never sends `session/load` |
| `acp_acceptance` | Each acceptance source; session-level updates never accept; an error before evidence → `Rejected{VendorError}`; after → `Failed`; exit after the prompt with no response → `process_exited`; no second `session/prompt` is ever written |
| `acp_prompt_restriction` | `/x`, `  /x`, `$x` (Gemini), `/x` (OpenCode) → `InvalidParam{prompt}`, nothing written |
| `acp_final_text` | Text after the last tool event only; thoughts never; a cancelled turn's text never; a `[MODE_UPDATE]` chunk → protocol |
| `acp_stop_reasons` | Every §5.1 row; error codes per §5.2; failure text holds no vendor text (a fixture message with a key-like fragment) |
| `acp_permission_decline` | `reject_once` chosen over `reject_always` over `cancelled`; never `allow_*`; reply within 5 s while observations are saturated; `vendor.request_declined` after the write; after VIA's cancel → `cancelled` |
| `acp_unknown_requests` | `fs/*`, `terminal/*`, `elicitation/create`, `_x`, unknown → `-32601` with the incoming ID; an ID-less request → protocol |
| `acp_cancel` | `cancelled` after VIA's cancel → `Acknowledged`; `cancelled` before it → vendor terminal; `end_turn` racing the cancel keeps `Completed`; no response by `force_at` → the order's row; the stall sends the cancel |
| `acp_bounds` | A 1 MiB + 1 line → `overflow`; a request flood is read only as fast as replies are written; an unknown or duplicate response ID → protocol |
| `acp_usage` | Gemini `_meta.quota` → input only, others `null`; missing → all `null`; OpenCode `usage` mapping, absent `thoughtTokens` = 0; cost from the last USD `usage_update`, scope `session_cumulative`; a lower cost warns `cost_counter_reset` |
| `acp_leftovers` | A fixture tool escaping with `setsid` is reported on the envelope; Host's group evidence decides cleanup |
| `acp_uncertain_predecessor` | Pi's R1 cases on an ACP session |

## 12. Live qualification (L-list)

Run by the coordinator with `scratchpad/acp-probes/` (§13 maps E-ids to
scripts), then through VIA once the route exists. Gemini on the cheapest
Flash-class model with the owner's login; OpenCode on a free model in a
private root.

| Item | Risk | Test |
|---|---|---|
| L1 line sizes | A whole-file diff in a tool update can pass 1 MiB (§8.1) | Record the largest line in every probe; one edit of a ~600 KiB file. Change the bound only on observed overflow |
| L2 startup | Per-turn startup cost (§2) | `p01` times `initialize` and `session/new`; revisit topology only if it matters |
| L3 cancel | Tool groups after `cancelled`; OpenCode's 5 s drain; Gemini's cancel during a permission wait | `p04` |
| L4 continuity | Resume restores history (OpenCode); Gemini replay ordering | `p05` |
| L5 auth expiry | An expired Gemini login could try a browser or block | Deadlines bound it; observe once when it happens, never forced |
| L6 concurrency | Two `opencode acp` servers on one private root | `p09` |
| L7 inheritance | Default categories load as declared | `p01` inventory, then E41 per category |
| L8 version drift | Behaviour on versions added to `checked` | Re-run the probes per version |

## 13. Evidence

Paths: Gemini `G:` = the installed bundle's `gemini-CKAAKWBN.js`; OpenCode
`O:` = upstream `v2.2.7` `packages/cli/src/`; ACP `S:` = spec tag
`v1.17.0`. Line numbers are omitted for the minified Gemini bundle;
function names are given instead.

| E-id | Claim | Status / source | Probe |
|---|---|---|---|
| E01 | C1 already names `acp:<agent>` harness strings; C2 §6.2 has a Generic ACP column and A5/B5 open | repo `docs/specs/via-api-v1.md` §4, `adapter-contract.md` §6.2, §8 | — |
| E02 | v1 methods: `session/new|load|resume|close|list|delete|prompt|cancel|set_mode|set_config_option`, `logout`; client methods `session/request_permission|update`, `fs/*`, `terminal/*`, `elicitation/*`; `$/cancel_request` | schema `S:schema/v1/meta.json` | — |
| E03 | `PromptResponse` stable has only `stopReason` and `_meta`; `usage` is unstable; `UsageUpdate {used, size, cost?}`, cost cumulative; `SystemPrompt` stable since schema 1.30.0 behind `sessionCapabilities.systemPrompt` | schema `S:schema/v1/schema.json`, `schema.unstable.json`, `CHANGELOG.md` | — |
| E04 | `initialize` responses: Gemini `{protocolVersion, authMethods[4], agentInfo{name:"gemini-cli", version}, agentCapabilities{loadSession:true, promptCapabilities, mcpCapabilities}}` (no `sessionCapabilities`); OpenCode `{protocolVersion:1, agentCapabilities{loadSession:true, sessionCapabilities{additionalDirectories, close, delete, fork, list, resume}, _meta{"opencode/child-session-updates":true}}, authMethods[1], _meta{steering{supported:true}}, agentInfo{name:"OpenCode", version}}` | source `G:GeminiAgent.initialize`; `O:acp/service.ts` `initialize` | **to probe** (shape on the wire): `p01` |
| E05 | Startup output: no non-JSON stdout before or after `initialize` (research §4.4 notes Gemini #22647) | to probe | `p01` |
| E06 | Permission option kinds: Gemini `proceed_always`/`proceed_always_*` (`allow_always`), `proceed_once` (`allow_once`), `cancel` (`reject_once`); OpenCode `once`, `always`, `reject` (`reject_once`) | source `G:toPermissionOptions`, `basicPermissionOptions`; `O:acp/permission.ts` | `p03` (wire) |
| E07 | Cancel: spec requires `cancelled` after `session/cancel` and `cancelled` replies to pending permissions; Gemini aborts and returns `cancelled`, throws if idle; OpenCode interrupts, drains ≤ 5 s, answers `cancelled` | schema `S:docs/protocol/v1/prompt-turn.mdx` "Cancellation"; source `G:Session.cancelPendingPrompt`, `Session.prompt`; `O:acp/turn.ts` `windDown`, `CancelDrainTimeout` | **to probe**: `p04` (mid-tool, timing, tool process after) |
| E20 | Gemini uses client fs only when the capability flag is true, per call; no client terminal use | source `G:AcpFileSystemService`, `AcpSessionManager.newSession` | `p06` (fs advertised true, answered `-32601`) |
| E21 | Gemini: a `reject_once` reply makes the tool fail "canceled by the user" and the turn continues; edit confirmations carry whole-file `diff` content | source `G:Session.runTool` | **to probe**: `p03` |
| E22 | Gemini `authenticate` writes `security.auth.selectedType` to user settings and clears the cached credential file when the method differs; `session/new` authenticates from the selected type; failure `-32000` | source `G:GeminiAgent.authenticate`, `AcpSessionManager.newSession` | `p01` (no `authenticate` sent; new session succeeds) |
| E23 | Gemini prompt: aborts a pending prompt on a new one; text starting with `/` or `$` goes to command handling, handled → `end_turn` with zero quota | source `G:Session.prompt`, `handleCommand` | **to probe**: `p07` |
| E24 | Gemini `loadSession` calls `session.streamHistory(...)` without `await` and returns the response; replay is `user_message_chunk`, `agent_thought_chunk`, `agent_message_chunk`, `tool_call` | source `G:AcpSessionManager.loadSession`, `Session.streamHistory` | **to probe**: `p05` (updates after the load response) |
| E25 | Gemini approval: `--approval-mode yolo`; forced `default` in an untrusted folder; refused under `disableYoloMode`/secure mode; mode changes emit `[MODE_UPDATE]` chunks; `ask_user` excluded in ACP mode | source `G:loadCliConfig` approval section, `Session.handleApprovalModeChanged` | **to probe**: `p01` (echo with and without trust) |
| E26 | Gemini usage: response `_meta.quota.token_count {input_tokens, output_tokens}` from `promptTokenCount`/`candidatesTokenCount` per call; no `usage_update`; stop reasons `end_turn`, `max_turn_requests` (also loop detection), `max_tokens` (context overflow), `cancelled`; errors `RequestError(status)`; 429 kept | source `G:Session.prompt` | **to probe**: `p02` (fields), thinking-token inclusion |
| E27 | OpenCode usage: response `usage` from summed root-session step tokens, optional fields only when positive; `usage_update {used, size, cost:{amount: session cost, currency:"USD"}}` before the response | source `O:acp/translate.ts` `response`, `recordStep`; `O:acp/turn.ts` `sendUsageUpdate`, `settle` | **to probe**: `p02` |
| E28 | Host's marker reaches Gemini's shell tool children | to probe | `p02` |
| E29 | Gemini re-spawns itself unless `GEMINI_CLI_NO_RELAUNCH` is set; the parent ignores SIGINT, SIGTERM, SIGHUP | source `bundle/gemini.js` `run` | **to probe**: `p01` (process tree with and without) |
| E30 | OpenCode reads only elicitation, compaction and child-update capabilities from the client; never calls fs or terminal | source `O:acp/capabilities.ts`, `O:acp/client.ts` | `p02` (no such request seen) |
| E31 | OpenCode decline: `reject` unless `once`/`always` selected; `cancelled` → `reject` | source `O:acp/permission.ts` `ask` | **to probe**: `p03` |
| E32 | `opencode-serve`'s private namespace, environment and configuration; free anonymous catalog | repo `docs/specs/vendors/opencode.md` §3–§4, `crates/via-adapters/src/opencode/launch.rs` | `p01`, `p02` (OpenCode runs) |
| E33 | OpenCode `_session/steering`: `promptRequired` when idle; else `delivery:"steer", resume:false` and `injected`, queued if the session went idle; a second `session/prompt` on an active session fails | source `O:acp/agent.ts`, `O:acp/turn.ts` `steer`, `prompt` | — (not used) |
| E34 | OpenCode prompt: `/name` → catalog command (returns at once) or builtin compaction; otherwise text with `delivery:"steer"` | source `O:acp/prompt.ts` `detectSlashCommand`, `O:acp/turn.ts` `submit`, `execute` | **to probe**: `p07` |
| E35 | OpenCode reopen: `session/resume` (no replay) and `session/load` (replay awaited before the response), both check cwd; selection read from the server session | source `O:acp/service.ts` `resumeSession`, `loadSession`, `getSession`; `O:acp/sessions.ts` `attach` | **to probe**: `p05` |
| E36 | `opencode acp` spawns `opencode serve --stdio --port 0` with a lease pipe and inherited env, exits on stdin EOF via `process.exit`; server exit ends the ACP process with code 1 | source `O:commands/handlers/acp.ts`, `O:services/standalone.ts` | **to probe**: `p01` (startup time, exit and group absence after EOF) |
| E37 | Tool processes after a cancelled turn: in or out of the agent's group | to probe | `p04` |
| E38 | Resume restores conversation history (a remembered word) | to probe | `p05` |
| E39 | An `instructions` file in `OPENCODE_CONFIG_CONTENT` reaches an ACP session's system prompt | to probe | `p02` (OpenCode, instruction file asks for a marker word) |
| E40 | Gemini model: `availableModels` lists a Flash-lite model; an unknown `-m` is refused at `session/new` or only at the first call | to probe | `p01`, `p07` |
| E41 | Default inheritance per category (Gemini: user and project; OpenCode: project only) | to probe | `p01` (`available_commands_update` names, recorded) — partial; per-category qualification follows |
| E42 | Two concurrent `opencode acp` processes on one private root both complete a turn | to probe | `p09` |
| E43 | Behaviour on an oversize inbound line (client → agent) and an unknown notification | to probe | `p08` |
| E44 | Unknown agent methods sent by VIA (`session/close` on Gemini) answer `-32601` | to probe | `p06` |

## 14. Shared-contract amendments (proposed diff; not applied)

```diff
--- docs/specs/adapter-contract.md
@@ Summary for review, decision table @@
-| A5 | ACP decline: choose a reject-kind option, else `cancelled`; never counted as enforcement | as written; shape unverified |
+| A5 | ACP decline: choose the first `reject_once` option, else `reject_always`, else `cancelled`; never an `allow_*`; recorded as `vendor.request_declined`, never `action.denied`; never counted as enforcement | as specified in `vendors/acp.md` §6.1; option kinds verified in source for Gemini 0.58.0 and OpenCode 2.2.7, live by probe |
@@ §2 Operations (Rust sketch) @@
-pub enum Adapter { Claude(claude::Adapter), Codex(codex::Adapter), OpenCode(opencode::Adapter), Pi(pi::Adapter), Fake(fake::Adapter) }
+pub enum Adapter { Claude(claude::Adapter), Codex(codex::Adapter), OpenCode(opencode::Adapter), Pi(pi::Adapter), Acp(acp::Adapter), Fake(fake::Adapter) }
@@ §2 Interrupt cleanup table @@
-| Private per-turn route (Claude, Pi, fake) | `GroupAbsent` for the agent's own group (runtime §5.2) |
+| Private per-turn route (Claude, Pi, ACP, fake) | `GroupAbsent` for the agent's own group (runtime §5.2) |
@@ §2 Submission boundary @@
-… Pi's paired `prompt` reply with
-`disposition:"started"`). Claude init and a
+… Pi's paired `prompt` reply with
+`disposition:"started"`; ACP's first turn-evidence `session/update` or
+`session/request_permission` after the `session/prompt` line, or that
+request's success response, `vendors/acp.md` §3.3). Claude init and a
@@ §4.1 When `run_turn` returns @@
-- **Private per-turn process routes** (Claude, Pi, fake): after the process exits
+- **Private per-turn process routes** (Claude, Pi, ACP, fake): after the process exits
@@ §4.2 Leftover report, Destinations @@
-(1) Per-turn routes (Claude, Pi, fake): the turn envelope;
+(1) Per-turn routes (Claude, Pi, ACP, fake): the turn envelope;
@@ §5 Version rule @@
-  (Claude init, Codex `initialize`, OpenCode `/api/info`; Pi, whose RPC
+  (Claude init, Codex `initialize`, OpenCode `/api/info`, ACP
+  `initialize.agentInfo.version`; Pi, whose RPC
@@ §6.1 Reserved vendor option keys @@
-| ACP | `cwd`, `mcpServers`, `sessionId`, mode/model config options that VIA sets |
+| ACP | Vendor-option allow-list empty. Reserve `cwd`, `additionalDirectories`, `mcpServers`, `sessionId`, `clientCapabilities`, `systemPrompt`, every config option and mode VIA sets (`model`, `effort`, `mode`), and each flavor's launch flags (`vendors/acp.md` §10); `acp:opencode` refuses non-empty `vendor_args` |
@@ §6.2 Operations, Generic ACP column @@
-| Process shape | … | per-session agent process over stdio |
+| Process shape | … | one private agent process per VIA turn over stdio (`vendors/acp.md` §2); per-flavor argv, environment and private state (§10) |
-| `describe` | … | agent version; cached `initialize` capabilities from the last probe |
+| `describe` | … | process-free: bundled per-flavor catalog; last `agentInfo.version` seen for the program path, else `null`/`untested` |
-| `open_session` … | … | `initialize {protocolVersion, clientCapabilities:{fs:{readTextFile:false,writeTextFile:false},terminal:false}}`; `session/new {cwd, mcpServers:[]}`; reopen `session/load` when `loadSession` (docs) |
+| `open_session` … | … | logical; each launch: `initialize` with no client duties and the required-capability check; `session/new {cwd, mcpServers:[]}`, or reopen by `session/resume` when advertised, else `session/load` only where the flavor's replay is fenced; per-flavor settings applied and read back; identity confirmed with acceptance (`vendors/acp.md` §3.2) |
-| `run_turn` submission | … | `session/prompt {sessionId, prompt:[{type:"text",text}]}` (docs) |
+| `run_turn` submission | … | one `session/prompt {sessionId, prompt:[{type:"text",text}]}`, never a second on the connection; prompts starting with `/` (and `$` on Gemini) refused before submission; acceptance per §2 Submission boundary |
-| Observations | … | `session/update` (`agent_message_chunk`, `tool_call`, `tool_call_update`, `usage_update`) (docs) |
+| Observations | … | `session/update` per `vendors/acp.md` §4; final text = message text after the turn's last tool event; the `session/prompt` response is the terminal |
-| `Steer` | … | `unsupported` (docs) |
+| `Steer` | … | `unsupported` on every first flavor (`vendors/acp.md` §9.1) |
-| `Interrupt` … | … | `session/cancel` notification; `stopReason: cancelled` → `Acknowledged` (docs); cleanup `Uncertain` |
+| `Interrupt` … | … | `session/cancel` notification, pending permissions answered `cancelled`; a `cancelled` response read after the cancel → `Acknowledged`; then stdin EOF and S1's close; cleanup by group evidence as the other private routes; stall sends the cancel |
-| `Close` | … | `session/close` if advertised, else detach; Force requests verified anchor cleanup for a private agent |
+| `Close` | … | per turn: stdin EOF after the terminal, then S1's close; never `session/close` or `session/delete`; Force: verified anchor own-group stop |
-| Auto-decline (D3) | … | session/request_permission → reject-kind option else cancelled (A5, unverified) |
+| Auto-decline (D3) | … | `session/request_permission` → A5; every other agent request → `-32601` with the incoming ID within A6's 5 s and `vendor.request_declined`; an ID-less request → protocol |
-| Usage, cost | … | `usage_update` context tokens; optional cumulative cost (docs) |
+| Usage, cost | … | per flavor (`vendors/acp.md` §4.2): Gemini input tokens from `_meta.quota`, cost unavailable; OpenCode turn tokens from the response's unstable `usage`, cost `session_cumulative` from `usage_update` |
-| Class hints | … | stopReason refusal → completed/refusal; max_tokens → completed/budget; transport error → protocol |
+| Class hints | … | stop reasons and codes per `vendors/acp.md` §5: `max_turn_requests` → failed/budget_exceeded with stop reason `max_steps`; `-32000`, 401, 403, `provider.auth` → auth; 429, `provider.rate-limit` → rate_limit; JSON-RPC structural codes → protocol |
-| Inherited configuration | … | — |
+| Inherited configuration | … | per flavor (`vendors/acp.md` §10.2, §10.3) |
-| `recover` | … | `Unknown`; `session/load` replays finished turns only |
+| `recover` | … | no live rejoin; `Unknown`, `Dead` only with confirmed death; no resend |
@@ §8 Open questions @@
-| B5 | ACP reject option kinds, `session/close`, `session/load` safety per agent | per-agent probe |
+| B5 | ACP per-agent qualification: reject option kinds (source-verified for Gemini 0.58.0 and OpenCode 2.2.7), `session/load` replay fencing (Gemini 0.58.0 unfenced), cancel acknowledgement | `vendors/acp.md` §12 probes; `session/close` is not used |

--- docs/specs/via-api-v1.md
@@ §4 Canonical parameters, harness row @@
-| `harness` | `claude`, `codex`, `opencode`, `pi`, `acp:<agent>`, `fake` | session | optional if `model` resolves; …
+| `harness` | `claude`, `codex`, `opencode`, `pi`, `acp:<agent>` (`acp:gemini`, `acp:opencode`), `fake` | session | optional if `model` resolves to a non-ACP harness; an `acp:<agent>` harness is never chosen by model alone; …
@@ §4 prompt row (and prompt_file) @@
+ … `acp:gemini`: the JSON-encoded prompt above 524,288 bytes; `acp:opencode`: as `opencode-serve`. On `acp:*`, a prompt whose first non-whitespace character is `/` (and `$` on `acp:gemini`) is `failed(submit_failed)` with `data.field:"prompt"`, nothing sent (`vendors/acp.md` §3.4).
@@ §7.4 Cancel outcomes @@
-… ACP `stopReason: cancelled`; …
+… ACP `stopReason: cancelled` in the `session/prompt` response read after VIA's `session/cancel`; …

--- docs/specs/runtime-contracts.md
@@ §8 Harness processes row @@
-A per-turn process (CLI route, Pi RPC) holds a slot for its turn;
+A per-turn process (CLI route, Pi RPC, ACP) holds a slot for its turn;

--- .repo-context/CONTEXT.md
@@ ACP route @@
-Zed's Agent Client Protocol: JSON-RPC over stdio to a native ACP agent subprocess. An extension concept; ACP bridges (`codex-acp` and similar) are not used.
+Zed's Agent Client Protocol: JSON-RPC over stdio to a native ACP agent subprocess, one private process per VIA turn. One shared transport with one qualified **flavor** per agent (`acp:gemini`, `acp:opencode`). ACP bridges (`codex-acp` and similar) are not used.
```

Invariant 12 (ACP is later scope, not a first-release gate) is unchanged:
this route is next-phase work under via-54v (owner, 2026-11-13).

## 15. Open questions for the owner

| # | Question | Recommendation |
|---|---|---|
| Q1 | Gemini continuity: 0.58.0's `session/load` replay is not awaited (GEM-2). Options: (a) Gemini sessions are single-turn (`resume` unsupported) until Gemini awaits the replay or advertises `session/resume`; (b) accept a heuristic fence (wait for quiet stdout after the load response); (c) a long-lived process per Gemini session, which still needs load after every restart | **(a)**. (b) is not proof; (c) adds the persistent machinery and still has the hazard on reopen. A single-turn Gemini session still serves one-task delegation. Re-check each new Gemini version's `loadSession` |
| Q2 | Gemini folder trust: in an untrusted folder Gemini forces approval mode `default`, VIA refuses the turn. Pass `--skip-trust` (trust for this session only; also loads project settings, hooks and MCP)? | **No**: trust stays the owner's decision in Gemini; VIA reports the refusal by name. Revisit if it blocks real use |
| Q3 | Slash and `$` prompts (ACP-11): refuse, or pass them to the vendor as commands? | **Refuse**: a vendor command is not the caller's prompt, and `/clear`-like commands change the session silently |
| Q4 | `acp:opencode` versions: run only `checked` versions, as `opencode-serve` does, or every version with `untested`? | **Every version** with the warning: the process is private to one turn, so the shared-server reason for the exception does not apply |
| Q5 | Gemini usage: report `output_tokens` (excludes thinking tokens) as C1 `output`, or `null`? | **`null`** until E26's probe shows whether thinking tokens are included for the live model; keep the raw counts in `vendor` |
| Q6 | Model-only routing (ACP-12): may a bare model select an `acp:*` harness? | **No**: `opencode/…` models exist on both `opencode` and `acp:opencode`; the caller names the harness |
