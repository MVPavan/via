# Generic ACP route (`acp`) contract

Status: **design candidate rev2, 2026-11-13, via-54v phase 1.** Rev2 folds
in the first probe run (§13; transcripts in `scratchpad/acp-probes/out/`).
No route code. It goes to review before any implementation. Route: one
private ACP agent process per VIA turn over stdio, on the private per-turn
lifecycle that Claude Code and Pi already use
([Claude packet](claude-code.md), [Pi packet](pi.md)). This packet
references that lifecycle rather than restating it. It does not override C1,
C2 or the runtime contracts; the changes it needs are proposed in §14.

**Flavors after the probes.** `acp:opencode` (OpenCode 2.2.7) is probed end
to end and is the only flavor this design specifies. `acp:gemini` is
**blocked for personal-login users**: Gemini CLI 0.58.0 completes
`initialize`, but Google's service refuses every `session/new` on the
owner's personal Google login (E45). The Gemini flavor is not offered, and
nothing in the route depends on it; §10.2 keeps only what was verified and
what would unblock it.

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
| ACP-1 | Route `acp`: one shared transport with one qualified flavor per agent. First flavor `acp:opencode` (C1 §4 already lists `acp:<agent>`); `acp:gemini` blocked (GEM-0); later `acp:cursor` | §10; E01, E45 |
| ACP-2 | Topology: one private agent process per VIA turn (`ConnectionKind::PerTurn`), reopened each turn by `session/resume` (a required capability). `session/load` is not implemented until a flavor needs it | §2; E35, E36 |
| ACP-3 | No client duties: `initialize` advertises `fs` read/write false and `terminal` false; every agent-to-client request other than `session/request_permission` is answered JSON-RPC `-32601` and recorded as declined | §6.3; E04, E05, E30, E44 |
| ACP-4 | Never ask: each flavor launches in its vendor's no-prompt configuration and VIA verifies the readback; a permission request that still arrives is declined (A5: the `reject_once` option, else `reject_always`, else `cancelled`), recorded as `vendor.request_declined`, never as `action.denied` or as enforcement. A turn the vendor then ends `cancelled` without VIA's cancel is `Completed`, stop reason `other` (`opencode-serve` parity) | §5.1, §6.1; E06, E31, E46, E48 |
| ACP-5 | Bound `full`, `network:true` only, for every flavor | §6.2 |
| ACP-6 | Cancel: `session/cancel`; `Acknowledged` only on a `session/prompt` response with `stopReason:"cancelled"` after VIA's cancel; cleanup from Host's group evidence plus the leftover scan | §7.1; E07, E37, E47, E49 |
| ACP-7 | Steer `unsupported` on every first flavor (OpenCode's `_session/steering` fails the never-leak rule, §9.1) | E33 |
| ACP-8 | Recover `unsupported`: `Unknown`, `Dead` only with Host-confirmed death, no resend | §7.4 |
| ACP-9 | Frames: 1 MiB NDJSON line, runtime §8's staging and C2 A1's observation bounds, as the other private routes; one VIA reply outstanding; no unbounded queue | §8; E43, L1 |
| ACP-10 | Generation fencing by construction: each turn's process is its own connection; JSON-RPC IDs are VIA-minted per connection and paired by ID and method | §8.2 |
| ACP-11 | Prompts whose first non-whitespace character is `/` are refused before submission: OpenCode runs a `/name` that matches its command catalog as a command | §3.4; E34 |
| ACP-12 | No model-only routing to an `acp:*` harness; the caller names the harness | §14 |
| GEM-0 | `acp:gemini` is not offered: Gemini 0.58.0's `session/new` fails `-32000` for a personal Google login ("no longer supported for Gemini Code Assist for individuals"). Unblocking needs a different Gemini auth type selected through Gemini itself (§10.2) | §10.2; E45 |
| OC-1 | OpenCode runs in a VIA-private HOME/XDG root with no login, the free anonymous catalog and the `opencode-serve` route's generated configuration | §10.3; E32, E42 |
| OC-2 | OpenCode reopens with `session/resume` (no replay) and reads the model, effort and mode back (`SettingsMismatch` on a difference) | §3.2; E35, E38 |

## 1. Inspected versions

| Item | Version and location |
|---|---|
| ACP | Spec tag `v1.17.0` of `agentclientprotocol/agent-client-protocol` (commit dated 2026-11-10), schema crate 1.31.0, wire `protocolVersion` 1. Paths: `schema/v1/schema.json`, `schema/v1/schema.unstable.json`, `schema/v1/meta.json`, `docs/protocol/v1/*.mdx`. The research note's "v1.23.0" is the schema crate line of September; the spec tags stop at v1.17.0 |
| Gemini CLI | `@google/gemini-cli` **0.58.0**, installed globally under the nvm Node prefix (Node v22.23.4). ACP code is in the bundle's `gemini-CKAAKWBN.js` (the chunk `bundle/gemini.js` imports): `packages/cli/src/acp/acpSessionManager.ts`, `acpRpcDispatcher.ts`, `acpStdioTransport.ts` and `Session` as bundled; docs `bundle/docs/cli/acp-mode.md` |
| OpenCode | `opencode` **2.2.7** (`opencode --version`), a compiled binary; source at upstream tag `v2.2.7` (commit `fedc6f20`), `packages/cli/src/acp/*.ts`, `packages/cli/src/commands/handlers/acp.ts`, `packages/cli/src/services/standalone.ts`. The binary's embedded bundle carries the same `initialize` body (`_meta:{steering:{supported:true}}`), so the tag matches the install |
| Cursor | Not installed (`agent`, `cursor-agent` absent from `PATH`); §10.4 |

The sources were read in a gitignored scratch copy; nothing of them is
committed. Rev1 started no vendor process except `--version` and `--help`.
Rev2's live evidence is the coordinator's run of `scratchpad/acp-probes/`
on 2026-11-13 (`run_all.sh both`): OpenCode on `opencode/mimo-v2.6-flash-free`
in a private root, Gemini on the owner's login (handshake only, E45).
Transcript references in §13 are `out/<probe>-<flavor>.jsonl` under that
directory.

## 2. Topology (ACP-2)

ACP lets one agent process hold many sessions for as long as the client
keeps stdin open, and offers `session/new`, `session/load` (replays history
as `session/update` notifications), `session/resume` (no replay) and
`session/close`, the last three optional (E02). C1 needs continuity across
turns, cancel, deadlines, recovery as `unknown` and never resending. Three
shapes were weighed:

| Shape | For | Against |
|---|---|---|
| **A. One private process per VIA turn** (chosen) | Reuses the reviewed private lifecycle unchanged in kind: Host anchor and own-group cleanup, turn-envelope leftovers (C2 §4.2), the decode fence, R1 (Pi §7.4), `recover` unsupported. No harness-process slot is held between turns. Model, mode and environment are re-applied and re-verified per launch, as Claude and Pi do. A late message cannot cross turns: the process is the generation (§8.2). The `PrivateProtocol` trait already has every hook the ACP turn needs: a pre-start `handshake`, `admit` that may answer the vendor on the control lane, `interrupt`, `terminal`, `after_terminal` (repo `crates/via-routes/src/private/mod.rs`) | Startup cost per turn: OpenCode answers `initialize` about 0.3 s after launch and `session/new` or `session/resume` about 0.6 s later (E36), against turns of 10 s or more in every probe. Continuity needs a working reopen on every later turn: OpenCode's `session/resume` restored the conversation in a new process (E38) |
| B. One long-lived process per VIA session | No reopen between turns while the process lives | Needs the persistent-connection machinery (`prepare`/readiness, idle retirement, connection generations), holds a harness-process slot while idle (default limit 8, against 32 idle lanes), and loses the per-turn leftover destination. It still needs reopen after every retirement and daemon restart, so the reopen path must be correct anyway and is then the rarely tested one |
| C. One process shared by many sessions | Fewest processes | One process death fails every session on it (research §4.4); OpenCode starts one server per ACP process anyway; per-session cleanup evidence is lost |

Shape A meets every C1 need with existing parts. Its one hard requirement
is a reopen VIA can trust on every turn: `session/resume`, required of
every flavor (§3.2). A flavor without it would need `session/load` with a
replay proven complete before the response; no flavor needs that now, so
it is not built. Revisit B only if per-turn startup is measured to matter
in VIA's own runs; revisit nothing for C.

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
   - `agentCapabilities.sessionCapabilities.resume` is present (OpenCode
     2.2.7 sends `{}` there, E04).
2. **New vendor session** (no confirmed ID): `session/new {cwd,
   mcpServers:[]}`. The response's `sessionId` (at most 1 KiB) is held,
   unconfirmed, until acceptance (§3.3). The flavor then applies and
   verifies its settings by `session/set_config_option` replies (§10.3).
3. **Reopen** (confirmed ID): `session/resume {sessionId, cwd,
   mcpServers:[]}`. OpenCode answers with the session's `configOptions` and
   sends no replay; its next notification is `available_commands_update`
   (E35). `session/load` is never sent.
   - Errors, OpenCode 2.2.7 (E35): `-32602` with `data.cwd` (the vendor
     session no longer belongs to the session's frozen cwd) is
     `Rejected{Protocol}` with VIA-owned text; otherwise `-32602` with
     `data.sessionId` is `Rejected{SessionGone}`. The cwd error also carries
     `data.sessionId`, so `data.cwd` is checked first. No route replaces a
     missing session with a new one (C2 §2 reopen).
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
words stay in `stderr.log`. A JSON-RPC error to `session/new` or
`session/resume` with code `-32000` (ACP's "authentication required") is
`Rejected{VendorError}` with class hint `auth`; any other error to a
handshake request not mapped in step 3 or §10.3's settings row is
`Rejected{VendorError}` with the code only (§5.3).
The hint is approximate: Gemini also used `-32000` for a quota error on
the same path (E45).

### 3.3 Submission and acceptance

1. Prompt checks with nothing sent: the flavor's prompt restriction
   (ACP-11, §3.4) and size limit (§10), each `Rejected{InvalidParam{prompt}}`
   → `failed(submit_failed)`, `data.field:"prompt"`.
2. Write one `session/prompt {sessionId, prompt:[{type:"text", text}]}`
   with ID `via-<turn>-prompt`. VIA never writes a second `session/prompt`
   on a connection: OpenCode refuses one on an active session (E33), and
   Gemini's source aborts the running prompt instead (§10.2).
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
   are session-level activity and never accept. Observed (OpenCode, free
   model, ten turns in `p02`–`p09`): the first evidence came 1.8–10.8 s
   after the prompt line, usually an `agent_thought_chunk`;
   `available_commands_update` and `usage_update` arrive around turns and
   never accepted.
4. **Rejection.** A JSON-RPC error response to `session/prompt` before any
   acceptance evidence is a definite rejection: `Rejected{VendorError}`
   with the code only, `failed(submit_failed)`. The agent answered the
   request and reported no work. The same error after acceptance is a
   `Failed` terminal (§5.2).
5. **Lost response.** A process exit after the prompt line with no response
   fails `process_exited` with Host's exit report; a transport loss with the
   process unconfirmed is `unknown`. Nothing is resent.

### 3.4 Prompt restriction (ACP-11)

OpenCode trims the prompt text and, when it starts with `/`, takes the
first word as a command name: a name in its command catalog runs as that
command and returns at once without waiting for its events, a builtin
such as `compact` starts compaction, and any other name is sent as plain
text (`detectSlashCommand`, E34). The catalog is the session's: 2.2.7
advertises `init`, `review`, `goal` and `compact` in a private root, and
project commands add to it. A matching prompt is not delivered as the
caller's prompt, and `/compact` or `/goal` changes the vendor session
silently. The route refuses every prompt whose first non-whitespace
character is `/`, with nothing sent. It is a route restriction, stated in
the refusal's VIA-owned message, and judged on the caller's prompt only.
It also refuses prompts that merely start with a path (`/etc/hosts …`),
which OpenCode would have sent as text (E34 live: an unknown `/name`
reached the model). Narrowing to the advertised names needs VIA to wait
for `available_commands_update` before every prompt; Q3.

### 3.5 Turn end

The terminal is the `session/prompt` response (§5). After it, close stdin:
OpenCode exits 0 within 7–16 ms of EOF in every probe, its process group
gone (E36). Its `opencode serve` child runs in **its own process group**
(pgid = its pid, not the turn's) and ends on its lease pipe's EOF; it
inherits the environment, Host's marker included, and no probe's leftover
scan found it after the turn's group was gone (E47). Then S1's close as
Claude and Pi: wait for the exit, Host's group cleanup, the leftover scan,
`TurnEnd`. The server is outside the group Host stops, so a server that
outlives the scan is a leftover, reported and stopped as any escapee
(C2 §4.2); L9 watches for it. The exit status is never evidence of
success. Never close stdin before the terminal: EOF ends the connection
and the process at once, with no terminal (E36).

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
(`tool_call` or `tool_call_update`), in order, when the turn is
`Completed` (§5.1, including the decline row); with no tool event, all of
the turn's message text. It is sent as completed C2 `final_text` pieces
after the terminal response. Thought chunks and text before the last tool
event are never final text. Text from an interrupted, failed or
`max_turn_requests` turn is not final text. Live (OpenCode): a tool turn
sent one `agent_message_chunk` after its last `tool_call_update`, which
was the whole answer (`out/p02-opencode.jsonl`); a turn ended
by a decline had no message text (E46).

The buffer is bounded by C1's final-text limit (64 MiB, in pieces), as
Claude and Pi.

### 4.2 Usage and cost

Per flavor, because stable ACP has no per-turn usage: stable `usage_update`
carries context occupancy and an optional cumulative session cost; the
`usage` member of the `session/prompt` response is **unstable** in schema
1.31.0 (E03).

| Flavor | Tokens | Cost |
|---|---|---|
| OpenCode 2.2.7 | Turn aggregate from the response's unstable `usage` (`inputTokens`, `outputTokens`, `thoughtTokens`, `cachedReadTokens`, `cachedWriteTokens`, `totalTokens`), summed by OpenCode over the root session's steps; an absent member means 0 (source writes the optional ones only when positive, E27). Same mapping as `opencode-serve` §12. Child sessions and compaction are not counted (E27), as on `opencode-serve`. Missing `usage` → all-`null`. Live: every response, `cancelled` ones included, carried `usage` with `inputTokens`, `outputTokens`, `totalTokens`, `thoughtTokens` and `cachedReadTokens`; the values were lost to the probe's sanitizer and are re-probed (E27) | The last `usage_update.cost` with `currency:"USD"` before the response: scope `session_cumulative`, provenance `reported` (`info.cost` is the session total, E27). A value below the driver's previous one warns `cost_counter_reset` as Claude. Live: exactly one `usage_update {used, size, cost:{amount, currency:"USD"}}` came immediately before every response, `cancelled` ones included; the free model's `amount` was 0 |

Gemini's source-read usage shape is kept in §10.2 for when the flavor is
unblocked.

A route that lost delivery of the response gets no aggregate; the turn's
tokens are then `null`.

## 5. Terminal, stop reasons and failures

### 5.1 Stop reasons

| `stopReason` | Terminal |
|---|---|
| `end_turn` | `Completed`, `end_turn` |
| `max_tokens` | `Completed`, stop reason `budget`, vendor reason kept |
| `max_turn_requests` | `Failed`, class hint `budget_exceeded`, stop reason `max_steps`, vendor reason kept (Claude's `error_max_turns` precedent: a vendor limit VIA did not set) |
| `refusal` | `Completed`, stop reason `refusal` (C2 §6.2's existing ACP row) |
| `cancelled` read after VIA's `session/cancel` | `Interrupted`, stop reason `interrupted`; acknowledgement per §7.1 (E07) |
| `cancelled` with no VIA cancel, after VIA declined a `session/request_permission` in this turn (§6.1) | `Completed`, stop reason `other`, the decline recorded: OpenCode ends the whole turn `cancelled` when a permission is rejected, by either reply (E46). Same disposition as `opencode-serve` §7.3's decline row (owner Q5 there) |
| `cancelled` with neither | `Failed`, class hint `vendor_error`, `vendor_stop_reason:"cancelled"`: the vendor stopped on its own, as `opencode-serve` §7.3's "any other `interrupted`" row |
| anything else | `Failed`, stop reason `other`, class hint `vendor_error`, `vendor_stop_reason` when a C2 §2 safe token, else `unknown` |

Live (OpenCode): `end_turn` on every completed turn; `cancelled` within
25 ms of VIA's cancel (E07) and immediately after a declined permission
(E46). `max_tokens`, `max_turn_requests` and `refusal` were not seen.

### 5.2 Error responses after acceptance

A JSON-RPC error response to `session/prompt` after acceptance is a
`Failed` terminal with `vendor_code` = the integer code (and OpenCode's
`data.errorName` when it is a C2 §2 safe token). Class hints, from codes
and names only:

| Evidence | Class hint |
|---|---|
| code `-32000` (ACP auth required); OpenCode `errorName` `provider.auth` | `auth` |
| OpenCode `provider.rate-limit` | `rate_limit` |
| OpenCode `provider.quota` and the 2.2.x usage limits (`opencode-serve` §12's table) | `budget_exceeded` |
| `-32602`, `-32600`, `-32601`, `-32700` | `protocol` (VIA sent something the agent could not take) |
| anything else | `vendor_error` |

Live (OpenCode 2.2.7): invalid parameters answer `-32602` with a
structured `data` (`sessionId`, `cwd`, `modelId`/`providerId`, `effort`,
`mode`); an unknown method answers `-32601` with `data.method` (E44). No
provider error was provoked; the `errorName` rows are from source.

### 5.3 Failure text

C2 §2 (via-8w4) applies unchanged: no JSON-RPC `message`, `data` text,
stderr or chunk text enters `detail`, `vendor_code` or any failure text.
VIA keeps the integer code and OpenCode's `errorName` and `service`
tokens, inside its own wording, for example
`the ACP agent reported a failed prompt (code -32603)`. OpenCode's
`safeMessage` is vendor text and may quote provider bodies; Gemini's
`-32000` message names a Google product and URL (E45).

## 6. Never-ask, declines, client duties and bound

### 6.1 Permission requests (A5)

Each flavor launches in its vendor's no-prompt configuration (OpenCode:
the generated `"permission":{"*":"allow","question":"deny"}` and mode
`via`, read back). Live, no permission request arrived in any of the seven
turns under that configuration, tool turns included (E48); the probes provoked
requests only by generating an asking configuration (`bash: ask`). A
project's own OpenCode configuration can still ask. A
`session/request_permission` that still arrives is answered on the control
lane within A6's 5 s:

1. the first option with `kind:"reject_once"`; else the first with
   `kind:"reject_always"`; else `{outcome:{outcome:"cancelled"}}`;
2. after the reply is written, `vendor.request_declined
   {vendor_method:"session/request_permission", summary:<toolCall.title,
   ≤ 256 B>, blocking:true}`.

VIA never selects an `allow_*` option. A decline is never reported as an
`action.denied` and never counted as enforcement: the agent may retry the
action another way, and under `full` nothing was out of bound.
`reject_always` is chosen only when no `reject_once` exists: it can
persist a rule in the vendor's own policy, which is still a denial.

Live (OpenCode 2.2.7, E06, E31, E46): the request carries `toolCall`
(`toolCallId`, `title` = the command, `kind:"execute"`, `rawInput`) and
options `once`/`allow_once`, `always`/`allow_always`, `reject`/
`reject_once`. VIA's reply `reject` and the reply `cancelled` had the same
effect: within 12 ms a `tool_call_update` `failed` ("The user declined
this tool call"), one `usage_update`, and the `session/prompt` response
`stopReason:"cancelled"`. The turn does not continue after a decline; the
file the command would have created did not exist. §5.1's decline row
maps that ending.

A permission request arriving after VIA sent `session/cancel` is answered
`cancelled`, as the spec requires (E07).

### 6.2 Bound (ACP-5)

No first flavor offers a sandbox VIA can verify over ACP. Only
`{mode: full, network: true}` is claimable (`bounds:["full"]`,
`network_control:false`); limited modes and `network:false` are
`bound_unsupported` naming `acp`; nonempty `extra_write_dirs` is
`invalid_params`. All before vendor I/O (C1 §4.2's ACP row, unchanged).
OpenCode's permission rules and `plan` mode are not containment and are
not offered.

VIA claims only: the no-prompt configuration was applied and read back, the
requested model (and OpenCode effort and mode) was applied and read back,
no client duty was offered, and every agent request was answered. Never:
containment, tools staying in cwd, or network isolation.

### 6.3 Client duties and unknown requests (ACP-3)

| Agent-to-client request | VIA's answer |
|---|---|
| `session/request_permission` | §6.1 |
| `fs/read_text_file`, `fs/write_text_file`, `terminal/*`, `elicitation/create`, any `_`-prefixed or unknown method | JSON-RPC error `-32601` with the incoming ID within 5 s, then `vendor.request_declined {vendor_method, summary:"", blocking:true}` |
| a request whose `id` is missing or not a string or integer | protocol (it cannot be answered) |

OpenCode reads only `elicitation`, `session.compaction` and its
`opencode/child-session-updates` meta from the client capabilities (E30).
Live, it sent no `fs/*` or `terminal/*` request in any turn, even with
`fs` read and write advertised **true**: it read the file itself (E30).
Agents that need client fs or terminal duties (Devin) are excluded, a
stated restriction (REPORT §7.1).

Agent-to-client notifications: `session/update` (§4); `$/cancel_request`
is activity. OpenCode sends `$/cancel_request {requestId}` for a pending
permission request 2 ms after VIA's `session/cancel` and answers the
prompt `cancelled` without waiting for the reply; a reply VIA writes
after that is harmless (E49). Since VIA answers every request as it is
admitted, none is pending in practice. Anything else is activity.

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
   - OpenCode interrupts its server session, waits up to 5 s for its event
     stream to drain (`CancelDrainTimeout`), marks open tool calls failed
     and answers `cancelled` (source). Live (E07): with a `sleep 40` tool
     running, `tool_call_update` `failed`, `usage_update` and the
     `cancelled` response came 12–25 ms after the cancel; with a permission
     request pending, `$/cancel_request` then `cancelled` 23 ms after it.
     A `session/cancel` with no prompt running was ignored, the process
     staying up (E44).
4. Keep reading until the response or the active cutoff (the stop order's
   `force_at`, else the stall's, else the wall), then close stdin and run
   S1's close as Pi §7.1 step 3: with no response, no terminal is retained
   and the order decides the turn.
5. Cleanup: as every private per-turn route, `Quiescent` only with
   `GroupAbsent` for the agent's own group. OpenCode's tools run under its
   `opencode serve` child, which has its own process group (E47); Host's
   marker reaches the tools (E28), so escapees, the server included, are
   leftovers (C2 §4.2). Live: the cancelled `sleep` was already dead when
   the `cancelled` response arrived, and no leftover was found after any
   OpenCode turn (E37).

**Wall cleanup step:** a Host force close with no cancel, as Claude and
Pi (C2 §4.1).

**Stall.** `interrupts_on_stall`: the Adapter's stall before the terminal
sends `session/cancel` as an internal stop order (C2 A1), as Pi's abort.

### 7.2 Deadlines

Core owns wall and idle deadlines; every update in §4's table that yields
`progress` resets idle at its decode instant through the private decode
fence. OpenCode's provider retries can lengthen a turn; they are not
VIA's deadline.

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
session gone, else `Rejected{UncertainPredecessor}`. A surviving
predecessor writing the same vendor session beside a new one is the
hazard R1 covers. For OpenCode the writer is the `opencode serve` child,
outside the group R1 proves absent (E47). Accepted without a new
mechanism: once the group is gone the server has had its lease EOF and
runs no prompt; OpenCode's store is built for concurrent servers on one
root (E42); and the predecessor's leftover scan stops a survivor. L9
records any server found by a scan.

## 8. Bounds and fencing

### 8.1 Frames and queues (ACP-9)

| Resource | Bound | Full or exceeded |
|---|---|---|
| Inbound NDJSON line | 1 MiB including LF (runtime §8 default, `skip_oversize:false`) | The connection fails `overflow`, the first 64 KiB in `undecoded.bin`, as Claude and Pi. ACP tool updates can carry whole-file diffs (`tool_call.content[].diff.oldText/newText`), so a large-file edit can exceed it. Largest line seen in the probes: 1,949 bytes (L1); the large-edit case is still open |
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

The other direction (E43): OpenCode's ACP SDK limits an incoming line to
32 MiB. A 1.5 MiB unknown notification left it running and answering; a
40 MiB one made `opencode acp` exit 1 ("incoming message exceeded the
32 MiB limit" on stderr). VIA's largest line is the prompt, limited to
1,040,384 bytes (§10.3), so the vendor limit is never reached.

### 8.2 Runtime-generation fencing (ACP-10)

T3 and AO fence late responses because their ACP hosts outlive turns. Here
the process is one turn's connection and dies with it, so no message of one
turn can reach another's. Within a connection, a response is paired by its
VIA-minted ID **and** the method VIA sent with it; an unknown ID, a second
response to one ID, or a response whose shape does not fit its method is
protocol. Session-level updates are attributed to the turn's one session;
an update naming another `sessionId` is activity (§4).

## 9. Capabilities

| Surface | `acp:opencode` (2.2.7) | Evidence |
|---|---|---|
| spawn | native | E04, E32 live |
| resume | native: `session/resume` in a new process, model and mode read back from its `configOptions` | E35, E38 live |
| steer | unsupported: "`_session/steering` can leave queued input for a later turn" (§9.1) | E33 (advertised live; not used) |
| cancel | native: `cancelled` 12–25 ms after `session/cancel`, mid-tool or with a permission pending | E07 live |
| close | native (process-local; no vendor call) | §7.3 |
| instructions | native: a per-session instruction file in the generated configuration | E39 live |
| output_schema | unsupported | — |
| effort | native: the `effort` config option, judged against the model's variants in `run_turn` as `opencode-serve` (C2 AD18). No free model has variants, so only the refusal path is live-checked | E40 live (refusal) |
| max_steps | unsupported | — |
| bounds / network_control | `["full"]` / false | §6.2 |
| recover | unsupported | §7.4 |
| usage | tokens `turn`, cost `session_cumulative` `reported` | E27 live (shape) |
| models | bundled; checked at the handshake against the `model` option's values | E40 live |

`acp:gemini` is not offered (GEM-0): a request naming it is refused before
any receipt as an unknown harness, the way any unconfigured `acp:<agent>`
is. Unsupported verbs are refused by name (invariant 3). Non-null
`output_schema` and `max_steps` are refused before any receipt.

### 9.1 Why not OpenCode's steer

OpenCode advertises `_meta.steering.supported:true` in its `initialize`
response (live, E04) and serves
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
| NDJSON JSON-RPC 2.0 framing, ID minting and pairing, typed messages; the private per-turn lifecycle; `initialize` with no duties; `session/new` and `session/resume`; prompt submission and acceptance; §4 normalization and final text; §6 declines and `-32601`; §7 cancel, stall and close; §8 bounds; R1; failure-text rule | launch argv and environment; private state; version source; required capabilities; settings application and readback; reopen method; prompt limit and restriction; usage extension; error-code table; instructions; inherited configuration; reserved `vendor_args`; extension methods (Cursor) |

Code shape (proposal): `crates/via-routes/src/acp/` implements
`PrivateProtocol` once, parameterized by a small flavor profile (which
reopen, which settings checks, which extension notifications are
activity); `crates/via-adapters/src/acp/` holds `plan`, launch and
normalize per flavor, one `Adapter::Acp` variant per configured `acp:*`
harness. The route ID is `acp` for every flavor; each flavor has its own
`adapter_version` and `checked` set.

### 10.2 Gemini (`acp:gemini`): blocked for personal-login users

**Status: not offered (GEM-0).** With the owner's personal Google login,
Gemini CLI 0.58.0 completes `initialize` and then fails every
`session/new`, so no Gemini turn ran and no Gemini behaviour beyond the
handshake is verified. The route depends on nothing below.

**Verified live** (2026-11-13, 0.58.0, the owner's login, `p01`–`p08`;
`out/p0N-gemini.jsonl`):

| Item | Observed | E-id |
|---|---|---|
| `initialize` | `protocolVersion` 1; `agentInfo {name:"gemini-cli", title:"Gemini CLI", version:"0.58.0"}`; `agentCapabilities {loadSession:true, promptCapabilities {image, audio, embeddedContext}, mcpCapabilities {http, sse}}`, no `sessionCapabilities` (no `resume`, no `close`); `authMethods` `oauth-personal`, `gemini-api-key`, `vertex-ai`, `gateway`. Answered 2.4–3.8 s after launch. Only JSON on stdout | E04, E05 |
| `session/new` | Every attempt `-32000`. The first three: "This client is no longer supported for Gemini Code Assist for individuals. To continue using Gemini, please migrate to the Antigravity suite of products"; stderr names `IneligibleTierError`, `reasonCode: UNSUPPORTED_CLIENT`, `tierId: free-tier`. The next ten, over the following 20 seconds (`p02`–`p08`): `-32000` "Resource has been exhausted (e.g. check quota)". VIA sent no `authenticate` | E45 |
| Folder trust | In an untrusted scratch folder stderr says `Approval mode overridden to "default" because the current folder is not trusted`, `Skipping project agents due to untrusted folder` and `Project hooks disabled because the folder is not trusted`; with `--skip-trust` only the yolo line. The `currentModeId` echo was never seen (no session) | E25, E41 (partial) |
| Relaunch | Without `GEMINI_CLI_NO_RELAUNCH` a child `node` runs in the same process group; with it, none. Exit 0 within 32–114 ms of stdin EOF, group absent | E29 |
| Oversize input | A 1.5 MiB and a 40 MiB unknown `_via/pad` notification: the process stayed up and logged `-32601` on stderr | E43 |

**Read in source only** (0.58.0, §13), to be probed if the flavor is
unblocked; recorded because each would shape the flavor:

- `authenticate` writes `security.auth.selectedType` into the user's
  settings and clears the cached credential file when the method differs
  (E22): VIA must never send it.
- `session/new` authenticates with the merged settings'
  `security.auth.selectedType`, else the Gemini API key (or the gateway
  when a base URL is set) (`AcpSessionManager.newSession`).
- `session/load` starts its replay without awaiting it (E24) and there is
  no `session/resume`: continuity would be unsupported until that changes,
  since ACP-2 requires `session/resume`.
- Text starting with `/` or `$` runs as a CLI command, and a new prompt
  aborts the running one (E23).
- Usage is the response's `_meta.quota.token_count`, with no
  `usage_update` and no cost; its output count excludes thinking tokens
  (E26).
- The reject option is `cancel` (`reject_once`): the tool fails and the
  turn continues (E06, E21). Its file service falls back to local disk
  when the client's fs capability is false (E20).
- Never-ask would be `--approval-mode yolo` with the `currentModeId` echo
  checked; folder trust stays the owner's (an untrusted folder forces
  `default`).

**What would unblock it.** Each is the owner's step, through Gemini's own
tool and configuration; VIA reads, copies and passes no credential
(invariant 1), and VIA's Gemini environment carries no `GEMINI_*` or
`GOOGLE_*` variable:

1. **A Gemini API key.** Select the `gemini-api-key` auth type in Gemini
   itself (its interactive auth dialog), or leave the type unset:
   `session/new` then defaults to the API key. Gemini reads
   `GEMINI_API_KEY` from its own `.env` lookup: a `.gemini/.env` or `.env`
   from the cwd upward, then `~/.gemini/.env` (in trusted folders) and
   `~/.env` (source `findEnvFile`; Gemini's authentication docs). Gemini's
   docs recommend an API key or Vertex AI for headless use.
2. **Vertex AI.** Select `vertex-ai` in Gemini, with the Google Cloud
   project, location and credentials its authentication docs name
   (`GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, and Application
   Default Credentials or `GOOGLE_API_KEY`), through the same `.env`
   mechanism.
3. **A paid or organization login.** The refusal names the free
   individual tier (`tierId: free-tier`). Whether a Google AI Pro/Ultra or
   organization (Code Assist Standard/Enterprise) login passes the same
   check is unknown.
4. **Google's Antigravity.** The error points individual users to it.
   Nothing here shows that Antigravity offers a native ACP agent over
   stdio: no source or documentation of one was found, and it was not
   probed. An `agy` executable is on this machine's `PATH`; it was neither
   run nor inspected. It could become a flavor only if it speaks native
   ACP (invariant 9), as a new section with its own probes.

After any of 1–3: re-run `run_all.sh gemini`, then write this section as
a contract (launch, environment, never-ask echo, model, prompt limit and
restriction, usage, inherited configuration, reserved `vendor_args`) from
the evidence.

### 10.3 OpenCode (`acp:opencode`)

| Aspect | Contract |
|---|---|
| Launch | `opencode acp` (the resolved binary). `opencode acp` starts its own `opencode serve --stdio --port 0` child with a lease pipe on its stdin, inheriting the environment (`extendEnv`), and connects to it over loopback HTTP with a generated password (E36). Live: the server child runs in **its own process group** (pgid = its pid), not the turn's; it ends on the lease's EOF when `opencode acp` exits, and no scan found it afterwards (E47; §3.5, §7.5) |
| Private state | `<vendor_state_dir>/acp-opencode/` with the seven private directories of `opencode-serve`'s namespace (`home`, `config`, `data`, `state`, `cache`, `runtime`, `tmp`), managed 0700 (runtime §6.1). A separate root from `opencode-serve`'s: that route's anchor holds an exclusive lock on its data root (C2 A8), and `opencode acp` would start a second server on it. One root shared by concurrent `acp:opencode` turns: live, two `opencode acp` processes on one root ran a turn each at the same time, both `end_turn` with the right answer (E42). `session/list` on that root lists every cwd's sessions; VIA never calls it |
| Environment | `opencode-serve` §4.1 without `OPENCODE_PASSWORD` (the ACP process makes its own): empty, plus `PATH`, `LANG=C.UTF-8`, the seven private variables, `OPENCODE_CONFIG_CONTENT`, `OPENCODE_DISABLE_AUTOUPDATE=1` and Host's marker |
| Configuration | `opencode-serve` §4.2's generated document (`permission` `*: allow`, `question: deny`, `default_agent:"via"`, the `via` agent), plus `"instructions":[<path>]` naming the session's frozen instruction file when the session has instructions. Live: an instruction file asking for a marker word put the word in the reply of the first turn and of the resumed turn in a new process (E39) |
| Auth and model access | No login; the vendor's anonymous free catalog. Live: the `model` option listed 12 `opencode/*` free models, defaulted to `opencode/big-pickle`, and accepted `opencode/mimo-v2.6-flash-free` (OC-1, E32). A project's own provider configuration applies, as on `opencode-serve` |
| Version | `initialize.agentInfo.version` (`OPENCODE_VERSION`, E04). As `opencode-serve`, run only checked versions? Proposed **no**: unlike the shared server, an `acp:opencode` turn's process is private, so the general rule applies (`untested` with the warning); Q4 |
| Required capabilities | `loadSession` is not used; `sessionCapabilities.resume` required |
| Settings | New: after `session/new`, `session/set_config_option` for `model` (the value as advertised, `provider/id`), `effort` only when requested and not `default`, `mode` = `via`; each reply's `configOptions[].currentValue` must equal the value set, else `Rejected{InvalidParam{model|effort}}` or `Rejected{SettingsMismatch{Agent}}`. Reopen: `session/resume`'s `configOptions` must equal the frozen values, else `Rejected{SettingsMismatch{Model|Agent}}` with nothing sent. OpenCode's `-32602` with `data.modelId` or `data.effort` is `InvalidParam`. Live: `session/new` returns only `sessionId` and `configOptions` (`model`, `mode` with values `via`, `build`, `plan`; no stable `modes`/`models` fields); every `set_config_option` reply carried the full `configOptions` with the value set; `session/resume`'s reply carried the session's model and mode; an unknown model answered `-32602` with `data.providerId`/`data.modelId`, an unknown effort `-32602` with `data.effort` (E35, E40) |
| Effort | Model variants from the `effort` option's values (present only when the model has variants); validated in `run_turn` (C2 AD18). `default` and omitted are one value. None of the 12 free models showed an `effort` option, so a positive effort switch is not live-checked |
| Prompt | Restriction `/` (§3.4). Limit: `opencode-serve`'s, JSON-encoded prompt plus cwd ≤ 1,040,384 bytes, since the ACP process posts the prompt to its server. The ACP SDK's own incoming limit (32 MiB) is not binding |
| Reopen | `session/resume` (no replay). OpenCode checks the session's directory against `cwd` (`SessionDirectoryMismatchError`) |
| Usage | §4.2 |
| Inherited configuration | As `opencode-serve` §4.5: the private root removes user-level configuration; project configuration in the cwd applies; every category `unknown` with `config_switch_unverified`, except skills requested `off` (a deny rule in the generated document). Claimed only after E41 |
| Reserved `vendor_args` | Non-empty `vendor_args` refused, as `opencode` (C1 §4): `opencode acp` has only `--login`, `--log-level` and `--print-logs` |
| Prompt submission detail | OpenCode submits the prompt to its server with `delivery:"steer"` and waits for the execution's end (E34); an unknown `/name` is plain text (live: `/via-no-such-command reply with one word: OK` answered `OK`) |
| Commands advertised | `available_commands_update` right after `session/new` or `session/resume`: `init`, `review`, `goal`, `compact` in a private root (E41 partial) |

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
| `acp_plan_pure` | `describe` starts nothing; refusals before receipt (limited bounds, `network:false`, `extra_write_dirs`, `output_schema`, `max_steps`, steer, `acp:gemini` as an unknown harness); model-only routing never selects `acp:*` |
| `acp_handshake` | `protocolVersion` other than 1, a missing `sessionCapabilities.resume` → `handshake_refused`, cached; a missing `agentInfo.version` → `untested`; exit before the handshake → `Rejected{Protocol}`, stderr unread; `-32000` at `session/new` (the E45 transcript's shape) → `Rejected{VendorError}`, hint `auth`, no vendor text in the failure |
| `acp_settings_readback` | A `set_config_option` or `session/resume` readback that differs → `SettingsMismatch`, nothing sent; `-32602` with `data.modelId` or `data.effort` → `InvalidParam` |
| `acp_reopen` | Resume with the confirmed ID; `-32602` with `data.sessionId` only → `SessionGone`, never a new session; with `data.cwd` (and `data.sessionId`) → `Rejected{Protocol}`; an unconfirmed turn 1 lets turn 2 create; `session/load` is never written |
| `acp_acceptance` | Each acceptance source; `usage_update` and `available_commands_update` never accept; an error before evidence → `Rejected{VendorError}`; after → `Failed`; exit after the prompt with no response → `process_exited`; no second `session/prompt` is ever written |
| `acp_prompt_restriction` | `/x`, `  /x`, `/etc/hosts …` → `InvalidParam{prompt}`, nothing written |
| `acp_final_text` | Text after the last tool event only; thoughts never; an interrupted turn's text never; a decline-ended turn's text per §4.1 |
| `acp_stop_reasons` | Every §5.1 row, including `cancelled` after a decline → `Completed`/`other` and `cancelled` with neither cancel nor decline → `Failed`; error codes per §5.2; failure text holds no vendor text (a fixture message with a key-like fragment) |
| `acp_permission_decline` | `reject_once` chosen over `reject_always` over `cancelled`; never `allow_*`; reply within 5 s while observations are saturated; `vendor.request_declined` after the write; after VIA's cancel → `cancelled` |
| `acp_unknown_requests` | `fs/*`, `terminal/*`, `elicitation/create`, `_x`, unknown → `-32601` with the incoming ID; an ID-less request → protocol; `$/cancel_request` → activity |
| `acp_cancel` | `cancelled` after VIA's cancel → `Acknowledged`; `$/cancel_request` then `cancelled` with a permission pending (the E49 transcript's order) → `Acknowledged`; `end_turn` racing the cancel keeps `Completed`; no response by `force_at` → the order's row; the stall sends the cancel |
| `acp_bounds` | A 1 MiB + 1 line → `overflow`; a request flood is read only as fast as replies are written; an unknown or duplicate response ID → protocol |
| `acp_usage` | OpenCode `usage` mapping, an absent member = 0; missing `usage` → all `null`; cost from the last USD `usage_update`, scope `session_cumulative`; a lower cost warns `cost_counter_reset` |
| `acp_leftovers` | A fixture server child in its own group that outlives the agent (as E47's `opencode serve` could) and a tool escaping with `setsid` are reported on the envelope; Host's group evidence decides cleanup |
| `acp_uncertain_predecessor` | Pi's R1 cases on an ACP session |

## 12. Live qualification (L-list)

Run by the coordinator with `scratchpad/acp-probes/` (§13 maps E-ids to
scripts), then through VIA once the route exists, on a free OpenCode model
in a private root. Status after the 2026-11-13 run in brackets.

| Item | Risk | Test |
|---|---|---|
| L1 line sizes | A whole-file diff in a tool update can pass 1 MiB (§8.1) | [Largest line 1,949 bytes over all probes.] Open: one edit of a ~600 KiB file. Change the bound only on observed overflow |
| L2 startup | Per-turn startup cost (§2) | [`initialize` ~0.3 s, `session/new` or `session/resume` ~0.6 s.] Revisit topology only if VIA's own runs show it matters |
| L3 cancel | Tool processes after `cancelled`; OpenCode's 5 s drain | [Done: `cancelled` in 12–25 ms; the tool was gone.] |
| L4 continuity | Resume restores history | [Done: E38.] |
| L6 concurrency | Two `opencode acp` servers on one private root | [Done: E42.] |
| L7 inheritance | Default categories load as declared | [Command inventory only.] Open: E41 per category |
| L8 version drift | Behaviour on versions added to `checked` | Re-run the probes per version |
| L9 server leftover | The `opencode serve` child is outside the turn's group (E47) and could outlive the scan | [None in 15 OpenCode launches.] Count server leftovers in VIA's live runs, forced stops included; add a bounded wait only if they occur |
| L10 usage values | The probe sanitizer redacted the token counts (E27) | Re-run `p02_turn_tool.py opencode` with the fixed sanitizer |

## 13. Evidence

Paths: Gemini `G:` = the installed bundle's `gemini-CKAAKWBN.js`; OpenCode
`O:` = upstream `v2.2.7` `packages/cli/src/`; ACP `S:` = spec tag
`v1.17.0`. Line numbers are omitted for the minified Gemini bundle;
function names are given instead. Live transcripts: `out/<probe>-<flavor>.jsonl`
(and `.summary.json`) under `scratchpad/acp-probes/`, from the
coordinator's run of 2026-11-13 (OpenCode 2.2.7 on
`opencode/mimo-v2.6-flash-free` in a private root; Gemini 0.58.0 on the
owner's login). The run's index is `out/SUMMARY.md`.

Status: **confirmed** (live matches the claim), **contradicted** (live
differs; the packet now follows the live result), **partial**, **open**
(to probe), **blocked** (the probe could not reach it), or a source/repo
citation with no probe needed.

| E-id | Claim | Status and evidence | Probe |
|---|---|---|---|
| E01 | C1 already names `acp:<agent>` harness strings; C2 §6.2 has a Generic ACP column and A5/B5 open | repo `docs/specs/via-api-v1.md` §4, `adapter-contract.md` §6.2, §8 | — |
| E02 | v1 methods: `session/new|load|resume|close|list|delete|prompt|cancel|set_mode|set_config_option`, `logout`; client methods `session/request_permission|update`, `fs/*`, `terminal/*`, `elicitation/*`; `$/cancel_request` | schema `S:schema/v1/meta.json` | — |
| E03 | `PromptResponse` stable has only `stopReason` and `_meta`; `usage` is unstable; `UsageUpdate {used, size, cost?}`, cost cumulative; `SystemPrompt` stable since schema 1.30.0 behind `sessionCapabilities.systemPrompt` | schema `S:schema/v1/schema.json`, `schema.unstable.json`, `CHANGELOG.md` | — |
| E04 | `initialize` responses: Gemini `{protocolVersion, authMethods[4], agentInfo{name:"gemini-cli", version}, agentCapabilities{loadSession:true, promptCapabilities, mcpCapabilities}}` (no `sessionCapabilities`); OpenCode `{protocolVersion:1, agentCapabilities{loadSession:true, sessionCapabilities{additionalDirectories, close, delete, fork, list, resume}, _meta{"opencode/child-session-updates":true}}, authMethods[1], _meta{steering{supported:true}}, agentInfo{name:"OpenCode", version}}` | **confirmed**, both flavors, field for field (Gemini adds `agentInfo.title`, `audio` and `sse:true`). `out/p01-opencode.jsonl`, `out/p01-gemini.jsonl`; source `G:GeminiAgent.initialize`, `O:acp/service.ts` | `p01` |
| E05 | Startup output: no non-JSON stdout before or after `initialize` | **confirmed**, both: no non-JSON stdout line in any transcript | `p01`–`p09` |
| E06 | Permission option kinds: Gemini `proceed_always*` (`allow_always`), `proceed_once` (`allow_once`), `cancel` (`reject_once`); OpenCode `once`, `always`, `reject` (`reject_once`) | OpenCode **confirmed** (`out/p03-opencode.jsonl`); Gemini **blocked** (E45); source `G:toPermissionOptions`, `O:acp/permission.ts` | `p03` |
| E07 | Cancel: spec requires `cancelled` after `session/cancel` and `cancelled` replies to pending permissions; OpenCode interrupts, drains ≤ 5 s, answers `cancelled`; Gemini aborts and returns `cancelled` | OpenCode **confirmed**: mid-tool `cancelled` 25 ms after the cancel, with a permission pending 23 ms (`out/p04-opencode.jsonl`); Gemini **blocked**. Schema `S:docs/protocol/v1/prompt-turn.mdx`; source `O:acp/turn.ts` `windDown`, `G:Session.cancelPendingPrompt` | `p04` |
| E20 | Gemini uses client fs only when the capability flag is true, per call; no client terminal use | **blocked** (E45); source `G:AcpFileSystemService` | `p06` |
| E21 | Gemini: a `reject_once` reply makes the tool fail "canceled by the user" and the turn continues; edit confirmations carry whole-file `diff` content | **blocked** (E45); source `G:Session.runTool` | `p03` |
| E22 | Gemini `authenticate` writes `security.auth.selectedType` to user settings and clears the cached credential file when the method differs; `session/new` authenticates from the selected type, else the API key; failure `-32000` | source `G:GeminiAgent.authenticate`, `AcpSessionManager.newSession`. Live **partial**: no `authenticate` sent, `session/new` failed `-32000` (E45) | `p01` |
| E23 | Gemini prompt: aborts a pending prompt on a new one; text starting with `/` or `$` goes to command handling | **blocked** (E45); source `G:Session.prompt`, `handleCommand` | `p07` |
| E24 | Gemini `loadSession` calls `session.streamHistory(...)` without `await` | **blocked** (no session to reopen, `out/p05-gemini.summary.json`); source `G:AcpSessionManager.loadSession` | `p05` |
| E25 | Gemini approval: `--approval-mode yolo`; forced `default` in an untrusted folder; mode changes emit `[MODE_UPDATE]` chunks | **partial**: stderr "Approval mode overridden to "default" because the current folder is not trusted" without `--skip-trust`, absent with it (`out/p01-gemini.summary.json`, stderr tails); the `currentModeId` echo is **blocked** | `p01` |
| E26 | Gemini usage: response `_meta.quota.token_count`; no `usage_update`; stop reasons; `RequestError(status)` | **blocked** (E45); source `G:Session.prompt` | `p02` |
| E27 | OpenCode usage: response `usage` from summed root-session step tokens, optional fields only when positive; `usage_update {used, size, cost:{amount, currency:"USD"}}` before the response | **partial**: shape confirmed on every response, `cancelled` included (`inputTokens`, `outputTokens`, `totalTokens`, `thoughtTokens`, `cachedReadTokens`; one `usage_update` just before it, cost 0 USD on the free model). The token values were redacted by the probe sanitizer (fixed since): **open** (L10). Source `O:acp/translate.ts`, `O:acp/turn.ts` | `p02` |
| E28 | Host's marker reaches the flavor's shell tool children | OpenCode **confirmed**: the tool printed the marker's length, through the `opencode serve` child (`out/p02-opencode.jsonl`); Gemini **blocked** | `p02` |
| E29 | Gemini re-spawns itself unless `GEMINI_CLI_NO_RELAUNCH` is set; the parent ignores SIGINT, SIGTERM, SIGHUP | **confirmed** for the re-spawn: a child `node` in the same group without the variable, none with it (`out/p01-gemini.jsonl`); the signal behaviour **open** | `p01` |
| E30 | OpenCode reads only elicitation, compaction and child-update capabilities from the client; never calls fs or terminal | **confirmed**: no `fs/*` or `terminal/*` request in any turn, even with fs advertised true; the file was read locally (`out/p06-opencode.jsonl`) | `p06` |
| E31 | OpenCode decline: `reject` unless `once`/`always` selected; `cancelled` → `reject` | **confirmed**: both replies gave the same `failed` tool update; the file was not created (`out/p03-opencode.jsonl`). The turn's ending is E46 | `p03` |
| E32 | `opencode-serve`'s private namespace, environment and configuration; free anonymous catalog | **confirmed**: every OpenCode probe ran with no login in the private root; 12 free models listed | `p01`–`p09` |
| E33 | OpenCode `_session/steering`: `promptRequired` when idle; else `injected`, queued if the session went idle; a second `session/prompt` on an active session fails | source `O:acp/agent.ts`, `O:acp/turn.ts`; `_meta.steering.supported:true` **confirmed** live (E04); steering not exercised (not used) | — |
| E34 | OpenCode prompt: `/name` → catalog command or builtin compaction; otherwise text | **partial**: an unknown `/name` reached the model as text (`out/p07-opencode.jsonl`); catalog `init`, `review`, `goal`, `compact` advertised (`out/p01-opencode.jsonl`); a catalog command was not run. Source `O:acp/prompt.ts` `detectSlashCommand` | `p07` |
| E35 | OpenCode reopen: `session/resume` (no replay) and `session/load` (replay awaited before the response), both check cwd; selection read from the server session | **confirmed**: resume in a new process sent no update before its response and returned `configOptions` with the session's model and mode; load sent the whole replay before its response and, in the 3 s after, only `available_commands_update`; unknown session `-32602` `data.sessionId`; other cwd `-32602` `data.cwd` + `data.sessionId` (`out/p05-opencode.jsonl`) | `p05` |
| E36 | `opencode acp` spawns `opencode serve --stdio --port 0` with a lease pipe and inherited env, exits on stdin EOF; server exit ends the ACP process with code 1 | **partial**: one server child; `initialize` in ~0.3 s; exit 0 within 7–16 ms of EOF, group absent (every OpenCode probe). Server-exit behaviour **open**. Source `O:commands/handlers/acp.ts`, `O:services/standalone.ts` | `p01` |
| E37 | Tool processes after a cancelled turn | OpenCode **confirmed**: the `sleep` was already dead when the `cancelled` response arrived; no leftover after close (`out/p04-opencode.jsonl`) | `p04` |
| E38 | Resume restores conversation history (a remembered word) | **confirmed**: the resumed turn, in a new process, recalled the word from the first turn (`out/p05-opencode.jsonl`) | `p05` |
| E39 | An `instructions` file in `OPENCODE_CONFIG_CONTENT` reaches an ACP session's system prompt | **confirmed**: the instruction's marker word ended both replies (`out/p02-opencode.jsonl`, `out/p05-opencode.jsonl`) | `p02` |
| E40 | Model and effort validation: OpenCode refuses an unknown model or effort at `set_config_option`; Gemini lists a Flash-lite model and refuses an unknown `-m` at `session/new` or later | OpenCode **confirmed**: `-32602` with `data.modelId`, and with `data.effort` (`out/p07-opencode.jsonl`); Gemini **blocked** | `p01`, `p07` |
| E41 | Default inheritance per category | **partial**: OpenCode command inventory; Gemini stderr shows project agents and hooks skipped in an untrusted folder. Per-category qualification **open** | `p01` |
| E42 | Two concurrent `opencode acp` processes on one private root both complete a turn | **confirmed** (`out/p09-opencode.jsonl`) | `p09` |
| E43 | Behaviour on an oversize inbound line (client → agent) and an unknown notification | **confirmed**: OpenCode up and answering after 1.5 MiB, exit 1 after 40 MiB ("incoming message exceeded the 32 MiB limit"); Gemini up after both (`out/p08-*.jsonl`) | `p08` |
| E44 | Unknown and optional methods sent by VIA | OpenCode **confirmed**: `_via/probe` `-32601` with `data.method`; `session/close` `{}`; `session/resume` after it works; `session/list` lists every session in the root; invalid mode `-32602`; prompt on an unknown session `-32602`; an unknown notification and an idle `session/cancel` ignored, process up (`out/p06-opencode.jsonl`). Gemini **blocked** | `p06` |
| E45 | Gemini 0.58.0 on a personal Google login cannot open a session over ACP | **new, live**: every `session/new` `-32000`: "no longer supported for Gemini Code Assist for individuals … migrate to the Antigravity suite of products" (stderr `IneligibleTierError`, `UNSUPPORTED_CLIENT`, `free-tier`), then "Resource has been exhausted (e.g. check quota)" (`out/p01-gemini.jsonl`, `out/p02-gemini.jsonl`) | `p01`–`p08` |
| E46 | OpenCode ends the whole turn `cancelled` after a declined permission | **new, live**: after `reject` or `cancelled`, a `failed` tool update, `usage_update` and `stopReason:"cancelled"` within 25 ms; no further model step (`out/p03-opencode.jsonl`). **Contradicts** rev1's unstated assumption that a decline leaves the turn running; §5.1 now maps it | `p03` |
| E47 | The `opencode serve` child's process group | **new, live**: pgid = its own pid, not the `opencode acp` group (`out/p01-opencode.jsonl` process tree). **Contradicts** rev1's "expected in the turn's process group". It inherits the marker (E28) and was gone at every post-exit scan | `p01` |
| E48 | No permission request under the generated never-ask configuration | **new, live**: none in the seven OpenCode turns run with it (`p02`, `p04` part 1, `p05`, `p06` part 2, `p07`, `p09` ×2) | — |
| E49 | `$/cancel_request` for a pending permission after `session/cancel` | **new, live**: OpenCode sent `$/cancel_request {requestId}` 2 ms after the cancel and answered `cancelled` without the reply; VIA's reply 500 ms later was harmless (`out/p04-opencode.jsonl`) | `p04` |
| L1 | Largest inbound line | 1,949 bytes (`out/SUMMARY.md`) | all |

## 14. Shared-contract amendments (proposed diff; not applied)

```diff
--- docs/specs/adapter-contract.md
@@ Summary for review, decision table @@
-| A5 | ACP decline: choose a reject-kind option, else `cancelled`; never counted as enforcement | as written; shape unverified |
+| A5 | ACP decline: choose the first `reject_once` option, else `reject_always`, else `cancelled`; never an `allow_*`; recorded as `vendor.request_declined`, never `action.denied`; never counted as enforcement | as specified in `vendors/acp.md` §6.1, §5.1; option kinds and decline effect verified live on OpenCode 2.2.7 (a decline ends the turn `cancelled`: `Completed`/`other`, as `opencode-serve`) |
@@ §2 Operations (Rust sketch) @@
-pub enum Adapter { Claude(claude::Adapter), Codex(codex::Adapter), OpenCode(opencode::Adapter), Pi(pi::Adapter), Fake(fake::Adapter) }
+pub enum Adapter { Claude(claude::Adapter), Codex(codex::Adapter), OpenCode(opencode::Adapter), Pi(pi::Adapter), Acp(acp::Adapter), Fake(fake::Adapter) }
@@ §2 Interrupt cleanup table @@
-| Private per-turn route (Claude, Pi, fake) | `GroupAbsent` for the agent's own group (runtime §5.2) |
+| Private per-turn route (Claude, Pi, ACP, fake) | `GroupAbsent` for the agent's own group (runtime §5.2); ACP: a vendor child in its own group (OpenCode's server) is found by the leftover scan |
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
+| `open_session` … | … | logical; each launch: `initialize` with no client duties and the required-capability check (`sessionCapabilities.resume`); `session/new {cwd, mcpServers:[]}`, or reopen by `session/resume`; `session/load` never sent; per-flavor settings applied and read back; identity confirmed with acceptance (`vendors/acp.md` §3.2) |
-| `run_turn` submission | … | `session/prompt {sessionId, prompt:[{type:"text",text}]}` (docs) |
+| `run_turn` submission | … | one `session/prompt {sessionId, prompt:[{type:"text",text}]}`, never a second on the connection; prompts starting with `/` refused before submission; acceptance per §2 Submission boundary |
-| Observations | … | `session/update` (`agent_message_chunk`, `tool_call`, `tool_call_update`, `usage_update`) (docs) |
+| Observations | … | `session/update` per `vendors/acp.md` §4; final text = message text after the turn's last tool event; the `session/prompt` response is the terminal |
-| `Steer` | … | `unsupported` (docs) |
+| `Steer` | … | `unsupported` on every first flavor (`vendors/acp.md` §9.1) |
-| `Interrupt` … | … | `session/cancel` notification; `stopReason: cancelled` → `Acknowledged` (docs); cleanup `Uncertain` |
+| `Interrupt` … | … | `session/cancel` notification, pending permissions answered `cancelled`; a `cancelled` response read after the cancel → `Acknowledged`; then stdin EOF and S1's close; cleanup by group evidence and the leftover scan as the other private routes; stall sends the cancel |
-| `Close` | … | `session/close` if advertised, else detach; Force requests verified anchor cleanup for a private agent |
+| `Close` | … | per turn: stdin EOF after the terminal, then S1's close; never `session/close` or `session/delete`; Force: verified anchor own-group stop |
-| Auto-decline (D3) | … | session/request_permission → reject-kind option else cancelled (A5, unverified) |
+| Auto-decline (D3) | … | `session/request_permission` → A5; every other agent request → `-32601` with the incoming ID within A6's 5 s and `vendor.request_declined`; an ID-less request → protocol |
-| Usage, cost | … | `usage_update` context tokens; optional cumulative cost (docs) |
+| Usage, cost | … | per flavor (`vendors/acp.md` §4.2): OpenCode turn tokens from the response's unstable `usage`, cost `session_cumulative` from the `usage_update` sent before the response |
-| Class hints | … | stopReason refusal → completed/refusal; max_tokens → completed/budget; transport error → protocol |
+| Class hints | … | stop reasons and codes per `vendors/acp.md` §5: `max_turn_requests` → failed/budget_exceeded with stop reason `max_steps`; `cancelled` after a VIA decline → completed/other; `cancelled` with neither cancel nor decline → failed/vendor_error; `-32000`, `provider.auth` → auth; `provider.rate-limit` → rate_limit; JSON-RPC structural codes → protocol |
-| Inherited configuration | … | — |
+| Inherited configuration | … | per flavor (`vendors/acp.md` §10.3) |
-| `recover` | … | `Unknown`; `session/load` replays finished turns only |
+| `recover` | … | no live rejoin; `Unknown`, `Dead` only with confirmed death; no resend |
@@ §8 Open questions @@
-| B5 | ACP reject option kinds, `session/close`, `session/load` safety per agent | per-agent probe |
+| B5 | ACP per-agent qualification: reject option kinds and decline effect, `session/resume` and settings readback, cancel acknowledgement. Qualified live for OpenCode 2.2.7; Gemini 0.58.0 blocked on personal logins | `vendors/acp.md` §12–§13 probes; `session/close` and `session/load` are not used |

--- docs/specs/via-api-v1.md
@@ §4 Canonical parameters, harness row @@
-| `harness` | `claude`, `codex`, `opencode`, `pi`, `acp:<agent>`, `fake` | session | optional if `model` resolves; …
+| `harness` | `claude`, `codex`, `opencode`, `pi`, `acp:<agent>` (first: `acp:opencode`), `fake` | session | optional if `model` resolves to a non-ACP harness; an `acp:<agent>` harness is never chosen by model alone; …
@@ §4 prompt row (and prompt_file) @@
+ … `acp:opencode`: as `opencode-serve`. On `acp:*`, a prompt whose first non-whitespace character is `/` is `failed(submit_failed)` with `data.field:"prompt"`, nothing sent (`vendors/acp.md` §3.4).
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
+Zed's Agent Client Protocol: JSON-RPC over stdio to a native ACP agent subprocess, one private process per VIA turn. One shared transport with one qualified **flavor** per agent (first: `acp:opencode`). ACP bridges (`codex-acp` and similar) are not used.
```

Invariant 12 (ACP is later scope, not a first-release gate) is unchanged:
this route is next-phase work under via-54v (owner, 2026-11-13).

## 15. Open questions for the owner

Rev1's Q1 (Gemini continuity), Q2 (`--skip-trust`) and Q5 (Gemini output
tokens) are moot while Gemini is blocked (GEM-0); their analysis is kept
in §10.2's source list and returns if the flavor is unblocked.

| # | Question | Recommendation |
|---|---|---|
| Q3 | Prompts starting with `/` (ACP-11): refuse all, or only those whose first word OpenCode advertises as a command? | **Refuse all**, as specified. Only advertised names run as commands (live: an unknown `/name` reached the model), so refusing all also refuses prompts that start with a path. Narrowing means waiting for `available_commands_update` before each prompt; revisit if callers hit the refusal |
| Q4 | `acp:opencode` versions: run only `checked` versions, as `opencode-serve` does, or every version with `untested`? | **Every version** with the warning: the process is private to one turn, so the shared-server reason for the exception does not apply |
| Q6 | Model-only routing (ACP-12): may a bare model select an `acp:*` harness? | **No**: `opencode/…` models exist on both `opencode` and `acp:opencode`; the caller names the harness |
| Q7 | **New.** Is the ACP route worth building while OpenCode is its only working flavor? `acp:opencode` reaches the same agent that `opencode-serve` already serves natively and adds no capability that route lacks | **Park the implementation** until a second flavor is available: Gemini unblocked (Q8) or Cursor installed and logged in (§10.4). The design and probes are ready; OpenCode stays the reference flavor that tests the shared transport when the work starts. Build now only if an ACP transport is wanted for its own sake |
| Q8 | **New.** Unblock Gemini: will the owner provide a Gemini API key or Vertex AI setup through Gemini's own configuration (§10.2)? | **Owner's call.** With an API key in Gemini's own `.env` and the `gemini-api-key` auth type, re-run `run_all.sh gemini`; VIA itself never handles the key. Without it, `acp:gemini` stays unoffered |
| Q9 | **New.** A decline-ended OpenCode turn (`cancelled` with no VIA cancel, E46): `Completed`/`other`, as `opencode-serve`'s owner-approved decline row, or `Failed`? | **`Completed`/`other`**, for parity: the same agent on the other route already reports it that way, and the decline is recorded. It arises only when a project's own configuration asks (E48) |
