# Claude Code adapter: pinned CLI contract

Status: **design for independent Sol-high review**, 2026-09-26; `via-p98.2.1`.
This is a design, not implementation or release-conformance evidence. Authority:
[C1](../via-api-v1.md), [C2](../adapter-contract.md),
[runtime contracts](../runtime-contracts.md), and the approved
[release goal](../../workstreams/rust-foundation/goal.md).
Shared-contract changes in §10 are proposals for the coordinator to integrate
after review; this document does not silently override those contracts.
Amended 2026-09-30 by the adapter design's VC1–VC12
([adapter design](../../workstreams/rust-foundation/adapters/design.md) §3.6,
revision 9, from the live re-probe of Claude Code 2.1.285).

## 1. Evidence and decisions

The inspected binary reported **2.1.283** on 2026-09-26; the re-probe of
2026-09-30 observed **2.1.285** after an automatic update. There is no exact
version set: the version rule is C2 §5 (owner OD1), and each launch reports
its own version in init `claude_code_version` (§3).
The private evidence packet is
`scratchpad/execution/rust-foundation-release/claude-evidence/evidence.md`,
`conformance-report.md`, and `conformance.json` in that directory. Case IDs
below resolve through the manifest's `runs` entries to raw bytes and process
observations. Never commit those private transcripts, session IDs or local paths.
The steer probe (coordinator, 2026-11-07, **2.1.319**, Haiku) is
`scratchpad/evidence/claude-steer-probe/` (`SUMMARY.md`, one timeline per
case); its case IDs are `sp-none`, `sp-next`, `sp-now`, `sp-text`,
`sp-textnext` and `sp-late`.
Steer was qualified on **2.1.319** (Haiku; 2026-11-07; runner
`scripts/qualify/claude.py` at commit 74b59897, `--cases steer`, 29/29
checks; private evidence `scratchpad/qualify-steer-20261107-122352/`). That
run shows a merged steer as a `queued_command` attachment plus a
`queue-operation` remove with `reason:"absorbed_mid_turn"` and
`commandUuid` equal to VIA's steer `uuid`, and, after a cancel, the queued
steer dequeued as a prompt of its own with no assistant output before VIA's
stop. It is steer evidence for that version only: the `checked` versions
(§3) were not qualified for steer, and it does not add 2.1.319 to them.

Primary documentation inspected on this date: [CLI reference](https://code.claude.com/docs/en/cli-reference),
[headless execution](https://code.claude.com/docs/en/headless),
[permissions](https://code.claude.com/docs/en/permissions), and
[Bash sandbox](https://code.claude.com/docs/en/sandboxing). These are moving
documentation, not proof that every described feature works on the pinned binary.
For this contract, an observed field wins over a shorthand in earlier research.

| Decision | Resolution | Evidence / remaining gate |
|---|---|---|
| A2 / P13 | Version rule (owner OD1, C2 §5): every version is supported; `untested` warns until the maintainers' live check; only a failed handshake check refuses; `allow_untested` has no effect | C0; re-probe D1 (2.1.283 → 2.1.285); §3 |
| A3 / Q6 | `steer` partial `queued_after_current_tool` (accepted only while a tool runs; a mid-turn user message, delivered on its replay before the result, §5); `cancel` partial `aborts_tools_then_result`, requiring `interrupt_receipt_v1` | C3 busy input merged into one result; sp-none/sp-next replay before the one result, sp-text/sp-late a new vendor turn; C7 receipt plus abort terminal |
| A6 | Auto-decline deadline 5 s on independent control path; fail closed if a safe reply cannot be encoded | C4 proves one permission-denial path, not every request family |
| B8 | One private process per VIA turn, persistent vendor UUID; apply effective schema/steps/effort/bound on every launch | C1/C2 fresh-process continuity, schema replace/clear; C3 step reset |
| B7 | Environment allow-list `HOME`, `PATH`, `LANG`, plus Host-owned process marker; additions need qualification | C8 tool-free and Read succeeded with those three names |
| B1 | General `read_only`, `workspace_write`, and `network:false` are not qualified; named refusal until §8 closes | Restricted file-tool successes are partial evidence; strict Bash sandbox failed closed for missing `socat` |

Steer is taken only while a tool call runs (§5). Named exception (owner,
2026-11-13): a steer that misses the turn can make Claude start a turn of
its own, which VIA stops on reading the result; the steer is
`not_delivered`, and its text may stay in the session history for the next
resume. Refusing an unqualified bound
is necessary runtime behavior but **does not complete B1's required validation**.
The broader bound qualification gate remains open in the release graph. No
assumption that a refusal or this specification satisfies the release goal.

## 2. Ownership, methods and process lifetime

Adapter owns Claude semantics; Route owns typed stream-json parsing, input
messages and control correlation; Wire owns message splitting/raw bytes; Host owns executable,
environment, anchored private process and cleanup. Core owns receipt/intent,
FIFO, deadlines, retries, state and final envelope. No new crate or SDK route.

| C1 surface | Mapping / owner |
|---|---|
| `hello`, `daemon/status`, `daemon/stop` | Existing Core/daemon behavior; force/drain reaches Claude through C2 controls |
| `describe` | Pure adapter plan, no vendor process or file write; bundled catalog; the last version seen from an init for this program path, else `null`/`untested` (§3) |
| `models` | Bundled versioned catalog with `source: bundled`; explicit Claude model identifiers pass as vendor identifiers, never claim account entitlement |
| `spawn` | Core durable receipt then submission intent; allocate expected UUID; launch private Claude and send one prompt |
| `resume` | Core FIFO; next process uses exact stored UUID with `--resume`; never `--continue`, name search, fork, or replacement session |
| `steer` | While a tool call runs, one user message on the running turn's stdin (§5); delivered on its replay before the result; otherwise `not_steerable`, nothing written |
| `cancel` | Queued cancellation is Core-local; running cancellation follows §7 |
| `close` | Core closes admission; graceful drains permitted work and closes stdin; force requests anchor-owned cleanup |
| `status`, `wait`, `result`, `list`, `events`, `logs` | Core/Store APIs; no vendor readback, polling or transcript scraping |

Use one process for **one** VIA turn, even when effective parameters are unchanged.
This reduces process reuse states and makes process-start options apply at every
turn boundary. Session persistence remains enabled. Never use
`--no-session-persistence` for production sessions. Probe-only uses of that flag
do not qualify conversation continuity.

The session driver may be idle with no vendor process. `open_session` logically
allocates or retains the expected vendor UUID; it must not wait indefinitely for
`system/init` before input. Captured runs send the user message before observing
init, so pre-input identity verification is not established. Start launches with
the effective TurnSpec after Core has durably recorded submission intent. Every
init/result UUID must equal the expected UUID. First init proves identity, not
prompt acceptance; a prompt-associated assistant/tool event or terminal proves
acceptance. UUID mismatch yields `resume_mismatch` and cleanup, with no resend.
See §10 for the necessary C2 identity-status amendment.

The expected UUID is internal submission metadata, not a confirmed vendor ID.
Before first confirmation, C1 `status.vendor_session_id` is null and
`status.vendor_identity_verified` is false. On each later process launch reset
the verification flag to false; a previously confirmed ID may remain visible as
historical session identity, but does not prove the new process resumed it.
The durable receipt establishes the VIA session independently of vendor opening.
Only a matching init or a matching non-rejection result can confirm this launch.
Core persists that evidence, the confirmed ID and `vendor_identity_verified:true`
with exactly one `session.opened` event on first confirmation, or
`session.reopened` on subsequent process confirmation, before committing any
acceptance derived from the same message. The confirmation observation carries
connection identity so old/late messages cannot verify a later launch. A pre-init
startup/resume rejection never confirms identity or emits either event, even if
its error result echoes the expected UUID. Logical open must still return to
permit the first `run_turn`; these delayed events do not delay the original VIA receipt.

The process remains open during the turn so interrupt messages can be sent. After
its terminal, close stdin, await exit and settle group cleanup before another
process for this session starts. Core's cleanup gate is unchanged. Do not create
a child until a runtime harness-process slot is reserved. Close/restart failures must
not cause a new UUID. Invalid resume in C0 returned an error without fresh init;
map a definite missing-session rejection to `SessionGone`/`submit_failed`, retaining
the same VIA session. A same-ID terminal rejection before init is allowed only
as rejection evidence, never proof that resume succeeded.

## 3. Capabilities, version and preflight

Candidate capability snapshot (observed on 2.1.283 and 2.1.285; capabilities belong to the adapter version), subject to implementation/live gates:

| Surface | Declaration | Qualification |
|---|---|---|
| spawn, resume, close | native | C0–C2 support route behavior; final launch recipe still needs end-to-end qualification |
| steer | partial: `queued_after_current_tool` | Accepted only while a tool call runs; delivered when that tool finishes (sp-none/sp-next: merged at the step boundary after the tool, which is not cancelled). Input written with no tool running misses the turn (sp-text: Claude starts a new turn for it), so it is refused `not_steerable`. No init signal advertises this. Qualified on 2.1.319 only (§1); the `checked` versions predate it and were not qualified for steer; VIA relies on the qualification `steer` case (§9) per version |
| cancel | partial: `aborts_tools_then_result` | Requires live init capability and matching receipt plus abort terminal |
| instructions | native | Append frozen session instructions through the system-prompt option; exact recipe test required |
| output_schema | native | C2 replace and clear succeeded; Core still validates actual output |
| effort | native | Direct `--effort` mapping; VIA validates against `{low, medium, high, xhigh, max}` before launch (§4); effort is not observable |
| max_steps | partial: `agentic_turn_limit` | `--max-turns N`, not tool-call count; C3 observed `num_turns:2` when limit was 1 |
| bounds | `full` only while B1 remains open | Never-ask is separate from sandboxing; §4's exact full recipe must be qualified |
| network_control | false | `network:false` always `bound_unsupported` |
| recover | unsupported | Existing stdio cannot be rejoined; conversation resume is a new user turn, not recovery |
| usage | tokens `turn`; cost `reported_cumulative` | C1a–c1c resumed-process raw results corroborate decreasing turn output tokens and increasing cumulative cost |

`--require cancel` fails; `--require cancel:partial` passes the candidate plan.
Recheck `interrupt_receipt_v1` in every init; its absence invalidates the expected
protocol profile. Never silently upgrade or downgrade a persisted session's
capabilities. Since this check may follow submission, fail/clean up conservatively
and retain possible-submission facts; a failed handshake is not safe retry proof.
No prompt is sent a second time to obtain capabilities.

Version (C2 §5; owner OD1). Every Claude Code version is supported by
default. Check init `claude_code_version` on every launch, parsing the
complete version including any prerelease/build qualifier, never guessed from
an executable filename. A version in the adapter's `checked` set (versions the
maintainers' cheap live check passed: 2.1.285; and from the live round of
2026-10-05, 2.1.289; and from qualification run 7 of
`scripts/qualify/claude.py` as hardened after its critical review, 2.1.290;
§4, §9, bead via-kr9) is `tested`. Any version outside
the set is `untested`, with warning `vendor_version_untested`, and proceeds. Only a failed handshake
check on something VIA relies on (`interrupt_receipt_v1`, the permission-mode
echo, the tool list) refuses the instance. Init follows the prompt line, so
the turn fails `protocol` with no resend, and the refusal is cached per C2 §5.
`allow_untested` is accepted and stored but has no effect. There is no frozen
executable identity: a binary changed between turns is not refused, and each
launch reports its own version.

`describe` starts nothing: it reports the last version seen from an init for
this program path, or `vendor_version:null` and `version_status:untested`.
There is no HostProbe `--version` discovery; the bundled catalog is kept.

## 4. Launch and canonical parameters

Use argv arrays and an explicit cwd, never a shell command string. The proposed
full-bound baseline is:

```text
claude -p --input-format stream-json --output-format stream-json --verbose
  --replay-user-messages --model MODEL --session-id UUID
  [--restricted] [--strict-mcp-config]
  --permission-mode dontAsk --permission-prompts none
  --tools Read,Write,Edit,Glob,Grep,Bash
  --allowedTools Read,Write,Edit,Glob,Grep,Bash
```

For turn 2 onward replace `--session-id UUID` with `--resume UUID`.
`--restricted` is passed only when `daemon.json` sets
`harnesses.claude.restricted: true` (owner, 2026-10-05; the default is
`false`). Without it (the default), Claude loads what the user's normal
Claude loads: user, project and local settings files, instruction files
(CLAUDE.md and the files they import), the user's hooks, plugins, skills and
agents, and auto-memory. With it, Claude ignores the user, project and local
settings files and loads built-ins only (help 2.1.289; states in the
inherited-configuration table below). `--strict-mcp-config` is passed, in
either mode, only when MCP servers are requested off; Claude's default
request loads them (owner, 2026-10-05). The qualification runner's run 6
and run 7 (2026-10-06, below) saw this exact recipe on 2.1.290: every
launch's argv carried it, in both modes, and with `--strict-mcp-config` in
the unrestricted mode. Run 7 qualifies the `full` bound's recipe, not any
narrower bound (§8). Explicit Bash enables general command
execution in the `full` bound in both modes; Bash wrote outside the
workspace in both (round 1, restricted; round-2 probe u1, unrestricted).
The file tools differ by mode:
- **unrestricted (default):** not confined. Write created a file outside
  the workspace (round-2 probe u1). The user's own settings files load, so
  their permission rules apply too.
- **restricted:** Write is confined to the working directory: an outside
  path or a symlink escape is denied with a structured denial, reported in
  `denied_actions` (round 1; live probe sB again for an outside Write).
  Edit, hard links and directories added with `--add-dir` were not tested
  (round 1), so whether the confinement covers them is unverified (the
  vendor's denial text says `--restricted` confines the file tools to the
  working directory).
Neither mode is a containment bound: VIA does not promise every possible
action is allowed by `full`, only that no narrower containment is
advertised. Managed policy can deny actions. Denials are reported; restrictions are never bypassed.
No ambient tool expansion. Raw arguments reach Claude only through the
session's `vendor_args`, under the rules at the end of this section. VIA adds no MCP server;
the user's own MCP servers load unless requested off (inherited-configuration
table below), and their tools are not in VIA's `--allowedTools`.
Qualification must verify that managed configuration cannot add an
unexpected execution surface without detection (§8).

| Canonical field | Mapping |
|---|---|
| model | Frozen `--model`; init `model` is a resolved identity only for aliases (a full model name is echoed unresolved); catalog aliases retain their provenance |
| instructions | Frozen text via `--append-system-prompt`, never reread from a mutable caller file on resume. In S1, values that do not fit the conservative Configure bound below are refused `invalid_params` before receipt; a Host-managed private file with `--append-system-prompt-file` is deferred (via-ljn) |
| effort | Optional `--effort VALUE`. Claude ignores an unknown effort with only a stderr warning, so VIA validates against `{low, medium, high, xhigh, max}` (help 2.1.285) before launch and refuses others `invalid_params`; never rounded or silently omitted. Effort is not observable |
| output_schema | Non-null validated object serialized into `--json-schema`; null omits flag; C2 proves schema replacement and removal on the same UUID |
| max_steps | Positive N maps one-to-one to `--max-turns N`; null omits it. C1's effective receipt retains N and capability semantics `agentic_turn_limit` |
| bound | Validate every turn; only `full, network:true` presently eligible. No temporary escalation or fallback on failure |
| extra_write_dirs | Validated existing absolute directories passed through `--add-dir`; no broader bound implied; workspace semantics remain §8-gated |
| deadlines | Core absolute Instants forwarded; never implement wall/idle with `--max-turns` |

Resolve CLI model support from the bundled catalog plus vendor rejection;
documentation lists model-dependent effort levels, which is not evidence every
model accepts all levels. Instructions/effort with model families absent from
the small live packet remain mandatory qualification cases, not unsupported
features silently removed from the goal.

Reject oversize combined argv before writing any prompt using platform Host
argument-budget checks; the request's schema limit is not proof that a 256 KiB
`--json-schema` argument fits the OS. Named `admission_refused` is preferable to
truncation or changing input format. Test exact boundary on each target.
The binding bound in S1 is conservative: Host's 64 KiB Configure frame,
which carries the launch's encoded argv with worst-case stand-ins (JSON
escaping included, and the `--append-system-prompt` flag whenever
instructions are present, even when empty). The frame encodes each argv
byte as a JSON decimal of up to three digits plus a separator, so
instructions and a schema together get about 16 KB. The OS's 131,071-byte per-argument limit
is checked too, but it cannot be reached independently.

Environment: clear inheritance, add only configured nonsecret `HOME`, `PATH`,
`LANG` and the Host-owned marker required by runtime contracts. C8 establishes
those three names locally, not every login/platform. Do not forward
`ANTHROPIC_API_KEY`, OAuth token variables, proxy credentials, shell startup
variables, `CLAUDE_CODE_SIMPLE`, plugin paths or caller-supplied environment.
Claude itself reads its existing login. Do not inspect auth files. Optional
`CLAUDE_CONFIG_DIR`/platform additions require explicit configuration, dedicated
auth/continuity tests and a recorded environment-name list; never copy config or
credentials into a new HOME to make tests pass. `--bare` is not the default
because its auth behavior differs from this evidenced login route.

Inherited configuration (C2 §6.2; owner OD2; via-umz), per mode, from the
live rounds of 2026-10-05 (2.1.289, Haiku unless named; "verified" means
seen live). An unrestricted `on` means VIA passes no switch and live
evidence shows this version loads the user's own configuration for that
category; the user's own configuration turning something off is still that
configuration applying (owner, 2026-10-06). The evidence: round-2 probe u1
(direct, the default recipe without `--restricted`, with
`--strict-mcp-config`), round-2 turn v1 (a VIA turn in the default mode,
which completed and reported these states), round-3 probes m1 (direct, the
default recipe without `--strict-mcp-config`) and sA (the same on Sonnet,
in permission mode `auto`). Only MCP servers have a per-category switch;
`--restricted` turns every other category off together, and without it
every one of them loads. A
session's mode is frozen at spawn with its effective states: a later launch
reads the mode back from them (hooks are `on` only without `--restricted`),
whatever the configuration says now; a session frozen before modes existed
(hooks `unknown`) keeps `--restricted`.

| Category | Default request (Claude) | Unrestricted (default mode) | Restricted |
|---|---|---|---|
| hooks | on | `on`: no switch; the user's SessionStart hooks ran (`hook_started` events, u1); v1 ran the same flags | `off`: no hook events (round 1); settings files are ignored |
| MCP servers | on | `on`: no switch; init `mcp_servers` listed the user's (plugin-provided) server (m1, sA; status `needs-auth`: the server was discovered on that launch, not shown connected or its tools callable). `off`: `--strict-mcp-config`, verified (`mcp_servers:0`) | `on` passes no switch and is `unknown`: what loads varied. The user's plugin-provided server is dropped with the plugin; one launch listed no server (init `mcp_servers: []`, round-3 probe m2, Haiku), another listed five claude.ai connector servers (source `claudeai`, status `pending`) that no unrestricted launch listed (probe sB, Sonnet). `off`: `--strict-mcp-config`, verified |
| plugins | on | `on`: no switch; init listed the user's plugin besides the built-in ones (u1) | `off`: no user or project plugins; init may still list managed or built-in ones |
| skills | on | `on`: no switch; init listed 81 skills, the user's among them (u1) | `off`: built-in skills only (init inventory) |
| agents | on | `on`: no switch; init listed the user's agents besides the five built-in ones (u1) | `off`: built-in agents only (init inventory) |
| instruction files | on | `on`: no switch; the workspace CLAUDE.md reached the model (u1 named its codeword); auto-memory is on too (init `memory_paths`) | `off`: no CLAUDE.md, no auto-memory (round 1) |

Claude's default request is every category on: what the default mode
delivers, so the default never warns (owner, 2026-10-05: hooks and MCP
servers on, unlike OD2's default, to match what the user's normal Claude
loads). Any other request the mode cannot deliver keeps the effective state
above and warns `config_switch_unverified` (C1 §3.7, C2 §6.2): for example
the restricted mode with the default request lists every category, MCP
servers as `unknown` and the rest `off`. MCP tools are not in VIA's
`--allowedTools`, so under `dontAsk` a call to one is denied unless the
user's own permission rules, which the default mode loads, allow it
(inference from the flags; not probed). Auto-memory is not a C1 category;
it follows instruction files. Init lists the tools, model, plugins, skills,
agents, slash commands, MCP servers and permission mode (verified). VIA's
handshake check (§3) reads the capabilities, the permission mode and the
tools, not the MCP inventory; VIA does not record the inventory in the
turn's evidence folder (amended 2026-10-05, bead via-7c6):
the Claude route has no evidence-file writer, and adding one means a new evidence
file through Wire or Store and the C1 `logs` listing, more than that fix.
The categories above were verified from the probes' own init captures.
Revisit when per-turn inventory evidence is needed (a qualification run or a
user question about what loaded). The qualification runner does not wait
for it: it reads Claude's own MCP debug lines instead (owner, 2026-10-06;
§4's runner result).

No free-form vendor options in this first recipe. Reject unknown Claude vendor
keys with `invalid_params`; recognized reserved keys use
`vendor_option_conflict`, including flag aliases and normalized spelling.
In addition to C2 §6.1 reserve settings/settings-sources, restricted/safe-mode,
agents, agent, tools and permission variants, MCP/plugin flags, persistence,
input/output/stream flags, session fork/continue/resume, effort/schema/limits,
model/system-prompt variants, cwd/worktree, environment and config-directory
overrides. This prevents hidden route changes through passthrough.

**Vendor argument passthrough (owner, 2026-10-06; C2 §6.3).** The session's
frozen `vendor_args` are appended unchanged after the last recipe argument
above (after `--max-turns` when set) on every launch, turn 1 and every
resume, after a daemon restart too. They are part of the handshake-refusal
recipe key (§3), so a refusal they cause (for example an init whose tools
differ because an argument added one) is cached for sessions with that list
only. The launch-request check above counts them: a launch that would not
fit is `invalid_params` naming the largest of `instructions`,
`output_schema` and `vendor_args`.

Reserved set for 2.1.290 (checked 2026-10-06), matched under C2 §6.3.
Matching follows this table on a best-effort basis; it is not a security
boundary (C2 §6.3 **Trust**).

How the table was extracted, to repeat for each CHECKED version:
1. Read the installed binary only, as bytes. Make no model call and run no
   launch.
2. Find the root command's Commander chain: it starts at
   `.name("claude").description("Claude Code - starts…")` and runs to
   `.action(`. Then find the options the same function adds to the program
   after `.version(…, "-v, --version")`, up to its first `.command(`.
3. Collect every `.option("…")` and `new <Option>("…")` flag string,
   hidden (`.hideHelp()`) ones included. For 2.1.290 that is 124 options
   plus `-h, --help` and `-v, --version`: 126 options with 129 long names.
4. Find the entry point's raw-argv checks that run before Commander parses
   (`argv.includes`/`indexOf`/`some` on flag literals). Only those that
   look anywhere in argv can see appended arguments; checks on `argv[0]`
   or on the whole argv cannot.

A unit test lists all 129 long names and asserts that each is reserved
except the 15 left to the caller:
- `--debug`, `--debug-to-stderr`, `--debug-file`
- `--thinking`, `--thinking-display`, `--max-thinking-tokens`
- `--max-budget-usd`, `--task-budget`, `--workload`, `--autocompact`
- `--exclude-dynamic-system-prompt-sections`
- `--betas`, `--name`, `--file`
- `--ax-screen-reader`

An option is reserved when it reaches a control VIA owns:
- the working directory (`--deep-link-cwd-b64`, `--worktree`, `--tmux`);
- configuration and settings sources (`--settings`, `--setting-sources`,
  `--managed-settings`, `--client-data-url`, `--project-config-root`,
  `--bare`, `--safe-mode`, plugins, MCP, agents, `--forward-home-settings`);
- hooks (`--init`, `--init-only`, `--maintenance`);
- permission and tool policy (permission modes, including
  `--inherit-permission-mode`, `--enable-auto-mode` and `--plan-mode-*`;
  tool lists; `--ide`, `--chrome`, `--no-chrome`, `--brief`, `--advisor`,
  `--channels`);
- the prompt and instructions (system prompts, including
  `--append-subagent-system-prompt*`; `--prefill*`; `--watch-artifact*`;
  `--messaging-socket-path`);
- session identity and persistence (resume, continue, fork, session ID,
  `--rewind-files`, `--reply-on-resume`, `--parent-session-id`,
  `--no-session-persistence`);
- the I/O format VIA reads (`--print`, input and output formats,
  `--verbose`, `--include-*`, `--replay-user-messages`, `--session-mirror`,
  `--await-claim`, `--await-initialize`, `--enable-auth-status`,
  `--prompt-suggestions`, `--sdk-url`);
- remote or background execution (`--remote-control` and its hidden alias
  `--rc`, `--remote` (a hidden alias of `--cloud`), `--cloud`,
  `--environment` and its hidden alias `--pool`, `--teleport`,
  `--attach-serve`, `--correlation-id`, `--ref`, `--on-branch`, `--bg`,
  `--background`, `--desktop`, `--team*`/`--teammate-mode`, `--agent-*`);
- help and version.

| Kind | Reserved |
|---|---|
| Long names, exact (normalized) | the names `vendor` keys reserve (`tool(s)`, `session-id`, `continue`, `fork-session`, `model`, `fallback-model`, `effort`, `json-schema`, `input-format`, `output-format`, `print`, `verbose`, `bare`, `restricted`, `safe-mode`, `strict-mcp-config`, `(no-)session-persistence`, `worktree`, `config-dir`, `environment`, the environment and C1 names), plus `help`, `version`, `bg`, `background`, `cloud`, `teleport`, `desktop`, `from-pr`, `include-hook-events`, `forward-subagent-text`, `sdk-url`, `maintenance`, `session-mirror`, `await-claim`, `await-initialize`, `enable-auth-status`, `prompt-suggestions`, `inherit-permission-mode`, `reply-on-resume`, `rewind-files`, `client-data-url`, `managed-settings`, `project-config-root`, `ide`, `chrome`, `no-chrome`, `tmux`, `advisor`, `enable-auto-mode`, `proactivity`, `messaging-socket-path`, `brief`, `parent-session-id`, `forward-home-settings`, `attach-serve`, `pool`, `correlation-id`, `ref`, `on-branch`, `rc`, and the entry point's `handle-uri` |
| Long-name prefixes (normalized) | the families `vendor` keys reserve (`permission*`, `dangerously*`, `allow-dangerously*`, `allowed-tool*`, `disallowed-tool*`, `add-dir*`, `system-prompt*`, `append-system-prompt*`, `max-turn*`, `include-partial*`, `replay-user*`, `setting*`, `agent*`, `mcp*`, `plugin*`, `disable-slash-command*`, `claude-config*`, `anthropic*`, `claude-code*`), plus `resume*`, `remote*`, `deep-link*`, `prefill*`, `watch-artifact*`, `plan-mode*`, `team*`, `channel*`, `init*`, `append-subagent-system-prompt*` and the entry point's `routine*` |
| Short letters | `-p`, `-r`, `-c`, `-w`, `-h`, `-v` |
| Operands | every one (Claude's prompt and subcommands) and `--` |

Value-option table (unreserved options that take a value, C2 §6.3 rule 2):
- `--betas` and `--file` are variadic: only `--betas=VALUE` and
  `--file=VALUE` are accepted.
- `-d`/`--debug` takes an optional value.
- `--debug-file`, `--max-budget-usd`, `-n`/`--name`, `--autocompact`,
  `--thinking`, `--thinking-display`, `--max-thinking-tokens`,
  `--task-budget` and `--workload` each take a value.

Given without `=`, each of these takes exactly the next element, which
must not start with `-`; an optional-value option given last takes none.
The switches `--debug-to-stderr` (`-d2e`), `--ax-screen-reader` and
`--exclude-dynamic-system-prompt-sections` pass too. All of these pass
unverified, with C1's `vendor_passthrough` warning. An option this table
does not declare is unknown to 2.1.290's Commander, which then refuses the
launch.

Live through VIA on 2.1.290 (run 4, 2026-10-06, Haiku, bead via-jne; fresh
VIA state directory, gitignored evidence in
`scratchpad/execution/claude-live/run-4/`). This is partial live evidence,
not qualification: it does not meet §9's bar. 2.1.290 was qualified by
run 7 of the qualification runner (below; bead via-kr9):
- Default mode: a spawn and its resume both completed, the resume returned
  `alpha` (also readable from turn 1's file, so continuity is unproved),
  and the files the turns left were mode 0644. The
  session's inherited states were all `on`, as the table above gives for
  the unrestricted mode.
- Restricted mode: one turn completed, with MCP servers `unknown`, every
  other category `off`, and one `config_switch_unverified` warning listing
  all six categories.
- Passthrough, run in the restricted mode: a spawn with
  `-- --max-budget-usd=0.05` launched Claude with that argument as the last
  argv element, after the recipe. Its resume launched with
  `--resume <uuid>` and the same final argument. Both turns completed, and
  `vendor_passthrough` was on each receipt and envelope and on `status`.
- Reserved flag: a spawn with `-- --permission-mode=default` was refused
  `invalid_params`, kind2 `vendor_option_conflict`, `data.field`
  `vendor_args`, before any launch. No session was created.
- Cancel (restricted mode, fresh state directory, evidence in `cancel/`):
  a turn ran one long foreground Bash tool, a python sleep that was its own
  process-group leader (as in c7, §7). `via cancel --wait` was issued while
  the tool ran. The turn ended `cancelled`, `stop_reason: interrupted`,
  cancel outcome `acknowledged`, cleanup `quiescent`, settled 1.2 s after
  the request. `quiescent` proves only Claude's own process group gone;
  `leftovers` was `null`, which means no scan ran (the route ran none
  before via-daz, 2026-11-13; it now reports Host's scan on every turn,
  §7), not that nothing survived. A by-name check after the cancel found
  neither the vendor process nor the sleep, but no snapshot of it was
  kept, so the sleep's absence is unretained evidence. A resume of the
  same session then completed. This matches §3's `cancel: partial:
  aborts_tools_then_result` and §7.

Qualification runner on 2.1.290 (run 7, 2026-10-06, Haiku, bead via-kr9;
`scripts/qualify/claude.py` as merged after its critical review, gitignored
evidence, reported cost 0.199 USD of a 0.75 USD cap). Run 7 puts 2.1.290 in
the checked set (§3): its `summary.json` result is `pass`, with every case
`pass`, version check `pass` (every envelope reported 2.1.290, as `claude
--version` did), every daemon verified stopped, no accounting failure and
no interruption. The detail below was recorded from run 6 (2026-10-06,
0.089 USD), which predates the runner's hardening and so did not qualify
on its own; run 7 checked the same cases under the stricter rules. In run
6 every case passed, every envelope reported 2.1.290 as `claude --version` did, and
every daemon stopped. Every launch's argv carried the full §4 recipe for
its turn, and every completed turn reported a positive cost above the
session's previous one:
- `recipe_continuity` (restricted mode, one session, four launches). Argv
  went from `--session-id` to `--resume` with the same identity. The
  instruction file was changed after spawn, and every launch still carried
  the frozen text (by digest). Effort was `low`, then `medium`, then
  `medium` inherited twice. Schema A, then B (by digest), then none. The
  Write tool made a 0644 file, and the structured outputs matched A and B.
  `--max-steps 1` ended `failed`, `budget_exceeded`, `max_steps`, vendor
  code `error_max_turns`. The last turn recalled a nonce given only in turn
  1's prompt, in one step with `--max-turns 1`, with the frozen
  instructions' marker and not the changed one. VIA records no tool events
  (C1 §6.1), so tool calls come from the vendor transcript of the session:
  no tool input held the nonce in any turn, and the last turn made none.
- `interrupt`. A foreground Bash tool (a python sleep in its own process
  group) was seen in `status` `running_tools` and in `/proc`, with VIA's
  process-marker key in its environment. `via cancel --wait` gave
  `cancelled`, `interrupted`, `acknowledged` and `quiescent`, with
  `cancel.requested`, `cancel.settled` and `turn.ended` in that order. As
  the cancel returned, the tool's pid and start time were gone. The same
  session's next turn completed.
- `never_ask`. A Write outside the workspace under `--restricted` settled
  in seconds, `completed`, with exactly one denial: envelope total, entry
  and `action.denied` event, a `file_write` of that path. No request was
  declined and no file was written.
- `usage`. Each envelope's tokens (`scope: turn`) equal the sum of the
  vendor transcript's model calls after that turn's prompt, not the
  session's cumulative sum. VIA keeps no raw `result`, so the vendor's own
  session transcript is the reference (usage numbers only).
- `private_profile_auth`. With the daemon's `HOME` an empty directory, so
  no credentials were copied and the login was left alone, the turn failed
  `auth`, vendor code `authentication_failed`.
- `mcp_switches`. `status` and warnings matched the table above in every
  mode: restricted, unrestricted on a spawn and its `--resume`, and MCP
  off. Argv carried `--restricted` and `--strict-mcp-config` exactly where
  expected. VIA records no init inventory (see the notes above), so the
  evidence is Claude's own MCP debug lines (owner, 2026-10-06), written by
  `--debug=mcp --debug-file=<file>` to a file of the runner's. The runner
  parses each server's connection message apart from its name, keeps only
  names and statuses and deletes the raw file; since review round 2 it
  stores no names, only per-server status keyed by a SHA-256 name prefix,
  plus counts. The same one server (a
  claude.ai connector) connected on the unrestricted spawn and on its
  resume, none with MCP off, and that server under `--restricted` too,
  which agrees with `unknown` there. With no server connected on the
  unrestricted spawn the case is `not_observable`, never a pass.
- `claude_live_bounds` is excluded: CLAUDE-BOUND-1 (§8) is open
  (via-p98.3.4).

Earlier runs the same day are superseded. Run 4 recorded `mcp_switches`
as `not_observable` because it still required the init inventory; run 5
passed before the review hardened the runner.

## 5. Typed stream and normalizer

Start writes exactly one line:

```json
{"type":"user","message":{"role":"user","content":[{"type":"text","text":"PROMPT"}]}}
```

Correlate by private connection generation and one submitted VIA turn, not vendor
`uuid`, `request_id`, `result_index` or `queued_turn_count` alone. Store one
AcceptanceToken for reply/observation deduplication. Init is connection identity;
`msg_lifecycle_v1` advertisement alone is not a receipt. The existing packet
does not exercise a separately correlated lifecycle-receipt path: use the first
prompt-associated assistant/tool message or terminal as acceptance evidence.
Do not use generic system noise, thinking-token estimates or a successful pipe
write as acceptance. A sole terminal can establish acceptance and then terminal
in one ordered observation batch; a post-init result for the prompt line is
acceptance evidence. Pre-init startup rejection remains rejection. A
vendor-synthetic API-error message (`is_api_error_message:true`,
`model:"<synthetic>"`) is never acceptance, progress or final text.

| Incoming traffic | Normalized behavior |
|---|---|
| `system/init` | Validate UUID, actual version, permission mode and expected capabilities/tool surface; record bounded metadata; never count as model progress |
| `assistant.message.content` text | `progress` with `model`; final text comes from `result`, sent as completed C2 `final_text` pieces of at most 256 KiB encoded before the terminal |
| assistant `tool_use` | `progress` with `model` and `tools_started (id, name)`; retain the open-item set |
| user `tool_result` | `progress` with `tools_ended (tool ID)`; error/refusal remains error; unmatched IDs are protocol evidence |
| `message.usage` | not reported: assistant snapshots are partial (c9a output 6 vs 177; c1a 3 vs 156); usage comes from the `result.usage` turn aggregate |
| `system/permission_denied` | `action.denied`, its `reason` naming the vendor's `decision_reason_type` and, when a string, `decision_reason` (e.g. `classifier`, `[Data Exfiltration]`; live probe sC), cut to 1 KiB; deduplicate matching terminal `permission_denials` by tool-use ID; an entry caused by VIA's decline is suppressed (§6) |
| `result` | Validate session, normalize terminal only once, report text/denials before the turn ends; the terminal (structured output, usage aggregate, cost, vendor data) is retained in the turn's end result (C2 §4.1) |
| unknown notification | no observation; moves the turn's activity time; cannot advance lifecycle or the idle timer |
| malformed known message / contradictory duplicate result | Protocol health failure; never invent a second terminal |
| user message with `isReplay:true` | Never content or progress. The replay of a steer's `uuid` before the result is that steer's delivery; any other replay is ignored |
| stderr | written by the operating system to the turn's evidence folder; never read, parsed or used to reset idle |

Steer (sp-none, sp-next, sp-now, sp-text, sp-late on 2.1.319). Claude reads
queued input only at the step boundary after a tool call: input written while
a tool runs joins the running turn there (Claude must call the model again
after a tool result); input written at any other time (the model streaming
or thinking, the final answer, after the result) is not merged, and Claude
starts a new turn for it (sp-text, sp-late). So VIA takes a steer only while
it has read a `tool_use` of this turn whose `tool_result` it has not read
(any tool, parallel calls included), before the result, with no interrupt
sent and no stall; otherwise the steer is `steer_failed` `not_steerable`
(`delivery:"none"`), nothing written. A steer naming a vendor turn is
`turn_mismatch`: this route has no vendor turn ID. A taken steer is one line
on the running turn's stdin, with a fresh v4 `uuid` and no `priority`:

```json
{"type":"user","parent_tool_use_id":null,"uuid":"FRESH_UUID","message":{"role":"user","content":"TEXT"}}
```

`priority:"now"` is never sent: it cuts the turn and starts a second one
(sp-now). With `--replay-user-messages` Claude echoes the line back as a user
message with `isReplay:true` and the same `uuid`. That replay arriving before
the turn's `result` is the delivery acknowledgement: Claude took the message
at the boundary after the running tool and the same turn ends with one
result. VIA then emits `steer.delivered` and answers the steer. A write alone
is not delivery.

The steer line is a withdrawable write (Wire `StartBy`, C2 §2): until its
first byte it can be taken back, and a started line is finished whole.
VIA withdraws an unstarted steer line when the turn ends by any path:
- at the interrupt;
- when the result is read;
- when the turn fails (the daemon force, a deadline, a lost connection);
- when the turn's `run_turn` is dropped, through a fence the turn owns, at
  once, whatever Route is doing.

A withdrawn steer reaches Claude with no byte at all; it is
`no_active_turn`. A write answered with nothing written is
`no_active_turn` too. One that may have reached Claude in part is
`steer_failed` `not_delivered` (delivery uncertain).

**Named exception: a steer that misses the turn (owner decision,
2026-11-13).** Claude steer ships with this window; VIA does not close it.
A steer can miss the turn it was taken for, and Claude can then start a turn
of its own for it. Two ways:
- VIA's view that a tool runs lags the tool's real end by the time it takes
  VIA to read the `tool_result`;
- a turn can end after a tool without another model call (its step limit,
  `error_max_turns`).

A steer written in that window misses the turn: the `result` comes with it
unreplayed, and Claude may at once start a vendor turn of its own for the
steer's text. Probe timings:
- sp-text: the next `system/init` 16 ms after the result, the late turn's
  first assistant message 1.7 s after its init;
- sp-late: the init about 29 ms after the result, the first assistant
  message 3.4 s after it.

VIA does not prevent that turn. It stops it: on reading the result, VIA
discards what the process writes after it (never this turn's), stops the
process at once with no exit grace, and answers the steer `steer_failed`
`not_delivered` (delivery uncertain). The late turn can do work until VIA
reads the result. The steer's text may stay in Claude's session history,
and the next explicit `resume` of the session then sees it. The window is
the `tool_result` read latency, plus the step-limit case; in sp-none and
sp-next the replay followed the `tool_result` by 11–15 ms.

Steer has no init capability; if a version replayed at enqueue time rather
than at the step boundary, a steer that missed the turn would read as
delivered, which the qualification `steer` case's merged run would not show
but its vendor-turn count would (§9).

VIA does not report file changes. Preserve unknown
metadata in bounded vendor data, not invented portable fields. Late messages
retain their original connection/turn correlation and cannot leak to a later
process for the same session.

Terminal mapping: `success/is_error:false` → Completed; Core independently
validates any requested structured output: output present but invalid yields
`structured_output_invalid`; a requested schema with no output keeps the
`completed` result and adds warning `structured_output_missing` (C1 §5). `error_max_turns` with `max_turns` →
Failed, class hint `budget_exceeded`, stop reason `max_steps`; the raw vendor code
is retained. This is not a normal successful max-steps stop. After VIA interrupt,
the qualified receipt plus `error_during_execution/aborted_tools` → Interrupted.
Classify on `is_error`, `terminal_reason`, `api_error_status` and the
synthetic `error` code, never on `subtype` (a `success` subtype can carry
`is_error:true`): `authentication_failed` or HTTP 401/403 → Failed `auth`;
synthetic `rate_limit` or HTTP 429 → Failed `rate_limit` (an account usage
limit, live 2.1.296); `model_not_found` → Failed `vendor_error` with that
`vendor_code`. An
explicit model refusal (`is_error:true` with `stop_reason:"refusal"`, after
`system/model_refusal_no_fallback` and a synthetic message with
`stop_details.type:"refusal"`; live probe sC, 2.1.289) → Failed
`vendor_error` with the synthetic code (`invalid_request`) as `vendor_code`
and canonical stop reason `refusal`; the synthetic message's
`stop_details.category` (at most 1 KiB, e.g. `cyber`) goes to bounded
`vendor` data as `refusal_category`. A vendor
failure after acceptance and before model output is a Failed terminal with
vendor code, class hint and `detail`, never `submit_failed` (C2 §2). On
`is_error:true` the result text and `errors` are neither `detail` nor final
text: they are vendor text and can echo a secret (C2 §2 failure text,
via-8w4). `detail` is VIA's `Claude reported a failed turn`, and a
pre-init rejection's text `Claude rejected the turn before accepting it`,
each with `api_error_status` and the vendor code when it is a safe token
(for example `Claude reported a failed turn (status 401, code
authentication_failed)`); a code that is no token is dropped. A failed
result's `stop_reason` reaches `vendor_stop_reason` only as a safe token
(else `unknown`), and its unread members never reach `vendor` data; only
the typed metadata above does. This text arrives on stdout, which VIA
parses and does not keep: it stays in Claude's own session transcript
(the `transcript` hint). VIA keeps the vendor's stderr in the turn's
private `stderr.log`, which holds error text only when Claude also writes
it there. The synthetic
assistant message stays excluded from final text and progress. Other
errors → Failed `vendor_error`, except exact fixture-backed auth/rate-limit/
context/budget codes; never infer classes from free-text substrings. Host exit
without terminal and uncertain transport loss follow C1 §7.6, not fabricated
Claude result messages.

Canonical stop reason for a successful result with vendor `end_turn` is
`end_turn`; a successful schema-tool result with vendor `tool_use` is `other`,
retaining `vendor_stop_reason:tool_use`. Do not label it interrupted or failed.
Qualified cancellation maps `interrupted`, max-turn failure maps `max_steps`,
a vendor `refusal` maps `refusal` (a successful result too), other vendor
failure maps `error`; unknown success reasons map `other` with the verbatim
vendor reason. Core owns deadline override. Raw message tool calls do
not override the terminal result's success flag.

`result.usage` is the turn aggregate (C2 §5 usage) and supersedes any
assistant snapshot; preserve input/output/cache categories separately, with no
double-counted totals. C1 mapping: `input_tokens` = `input_tokens` +
`cache_creation_input_tokens` + `cache_read_input_tokens` (all input
processed, as on Codex); `cached_input_tokens` = `cache_read_input_tokens`;
the cache-creation count also goes to bounded `vendor` data. `total_cost_usd` → `cost {scope: session_cumulative}`;
raw C1a/C1b/C1c values increased across resumed processes while output-token
counts were 159, 162, 44. No subtraction into a per-turn billing claim.
`fallback_credit` and `modelUsage.costBasis` go to `vendor`. Missing values stay
unavailable, not zero. Unexpected counter resets produce a warning and retain
the reported value; do not invent monotonic corrections or estimates.

## 6. Never-ask and bounded execution

Core keeps every queued prompt. A second prompt is never written to a running
Claude process; a steer (§5) is the only mid-turn input. C3 observed both prompt markers in one result and
`queued_turn_count:0`; that field is opaque diagnostics, not VIA queue length,
acceptance evidence, steer or permission to dispatch.

The unattended flag pair handles tested permission prompts. An unexpected
`control_request` is routed outside the normal observation queue. The proposed
pinned error response for a request carrying a request ID is:

```json
{"type":"control_response","response":{"subtype":"error","request_id":"REQUEST_ID","error":"VIA declines unsupported control request"}}
```

This error reply was live-verified on 2.1.285 with
`--permission-prompt-tool stdio` (re-probe c11b), but that recipe is unused:
never-ask stays on `--permission-prompts none` (K6), where Claude reports
denials in `permission_denials` and no control request was observed. An
action denied because VIA declined a request produces only
`vendor.request_declined`; the matching `permission_denials` entry,
correlated by `tool_use_id`, is suppressed (C2 §7 item 9). The decline code
remains for unknown control requests. Do not send
an invented permission-allow response. When no safe encoding exists, fail the
connection and request private cleanup within the same 5 s deadline, reporting
the unanswered request and protocol failure; do not claim a delivered decline.
`vendor.request_declined` is emitted only for an actually written refusal;
a partial write is uncertain. Failed response/cleanup cannot hang
the session or be counted as a passing auto-decline test.

Field derivations (x.3.2 Q9):

| Observation | Field | Derivation |
|---|---|---|
| `action.denied` (live `system/permission_denied`, terminal `permission_denials[]`) | `kind` | Write, Edit, MultiEdit, NotebookEdit → `file_write`; Bash → `command`; WebFetch, WebSearch → `network`; any other tool → `other` |
| | `target` | from the tool input: `file_path`, `notebook_path`, `command`, `url`, `query` or `pattern`, else the tool name; only that member is read, cut to 1 KiB at a character boundary; a live denial uses the open or completed call's input, a terminal entry its `tool_input` |
| | `reason` | `denied by the vendor's permission policy`, with the live `decision_reason_type` in parentheses when present |
| | deduplication | one per `tool_use_id` across the live and terminal forms; none for an ID whose decline VIA wrote |
| `vendor.request_declined` (a `control_request` other than an interrupt receipt) | `vendor_method` | the request's `subtype`, for example `can_use_tool` |
| | `summary` | `<tool_name> <target>` cut to 256 bytes, or `an unsupported control request` without a tool |
| | `blocking` | `true` |
| | timing | emitted, and the denial suppressed, only after the whole decline is written |

Tracking of call, denial and decline IDs is bounded (4,096 per set and
256 KiB in all); the first ID that cannot be tracked fails the turn
`overflow`, keeping a terminal already read beside the failure.

Carry runtime §8 ceilings unchanged: 1 MiB inbound vendor message; 1,024 messages/4 MiB route
data; 1024 observations/4 MiB; 256 KiB known observation (final text in pieces);
one data command and eight controls
(64 KiB total); 1 MiB envelope. Controls and sticky health bypass blocked normal
observations. At 10 s stalled observations the adapter closes the route hop and
the route fails the connection `overflow`, which interrupts;
staging saturation fails the connection. No
silent drops, unbounded result collection or hidden vendor-process queue.

## 7. Interrupt, close and recovery

Cancel sends the interrupt (on the wall, this private route instead
force-closes through Host with no interrupt, C2 §4.1) through
the independent control lane, then closes stdin, then follows S1's close:
graceful, then the hard stop (the anchor's own-group stop) at the stop
order's bound. The interrupt stops what is still in Claude's parent tree;
stdin EOF alone does not stop an active tool, so EOF never replaces the
interrupt. VIA sends nothing else for the cancel, and once the interrupt is
sent a steer is `not_steerable` (§5).

```json
{"type":"control_request","request_id":"UNIQUE_ID","request":{"subtype":"interrupt"}}
```

C7's actual response is nested:

```json
{"type":"control_response","response":{"subtype":"success","request_id":"UNIQUE_ID","response":{"still_queued":[]}}}
```

Pair by `response.request_id`. Receipt alone reports requested/pending, never
acknowledged cancellation. A matching success receipt and subsequent result
`subtype:error_during_execution`, `terminal_reason:aborted_tools`, after VIA's
interrupt establish `Acknowledged`. No matching receipt, wrong ID, receipt
without terminal, or ordinary completion racing cancel yields no acknowledged
cancellation. `still_queued` is retained diagnostically and never triggers replay. It may
list only steers not yet replayed (a steer waiting at cancel answers
`not_delivered`); more entries than that are a protocol contradiction.

Cleanup is independent and keeps its meaning (C2 §2 Interrupt): Quiescent
only with Host's `GroupAbsent` proof for Claude's own group; `Pending` only
until the S1 process bound. A tool that ended never shortens the wait. The
re-probe (c7) found Bash as its own session leader and `sleep` as its own
group leader, reachable only by a parent-pid walk: such descendants are
outside the group, are the agent's responsibility, and are reported as
leftovers (C2 §4.2), never part of cleanup: Host's report-only scan runs once
per turn after Claude's process closed, within the close's bound, and its
report is on every envelope of a turn whose connection opened. It reads
nothing unless Host confirmed the vendor's exit or proved its group absent;
otherwise the report is `incomplete` and empty. `null` means no scan ran:
nothing launched, or Wire's acquisition failed, possibly after the vendor
started, and dropped the anchor control a scan needs. A SIGKILL of Claude leaves every
tool running; those are leftovers too. A terminal result alone never proves
child absence. Group escape limitations remain public.
Do not dispatch the next turn until Core permits it under the cleanup gate.

Close is per turn: stdin EOF after the result, then S1's close. Early EOF
with no active tool completes the turn (c10), and EOF does not stop an active
tool, so a running turn is interrupted first. Graceful close closes stdin only
on this private connection and waits for the exit at most 5 s after the
result (never past the wall). A background task (`Bash` with
`run_in_background`) keeps Claude alive after its result and stdin EOF; once
the task ends, Claude starts a follow-up turn of its own with a new init of
the same session (observed on 2.1.295). The VIA turn ends at its result: past
the 5 s, or at that init, Host force-closes the group and the turn keeps its
result; nothing of the follow-up is read. The next turn's resumed process
first runs a turn of its own for the task's pending notification (no model
call on 2.1.296) and emits its `result`, marked `origin.kind:
"task-notification"`, before the prompt's turn: Route drops such a result,
which is never the VIA turn's terminal, and reads on to the prompt's result. A running turn first follows the appropriate Core
drain/cancel policy; close does not manufacture a cancel acknowledgement. At the
deadline request cleanup through Route/Wire/Host's verified anchor. `Forced`
requires Host evidence that the anchor issued force; quiescence and reaping are
separate. SIGTERM/process exit 143 is not graceful cancellation. Close never
deletes the vendor transcript; a closed VIA session cannot accept resume.

Recovery never invokes `--resume` and never sends a user message. Challenge the
persisted anchor and request owned cleanup if verified. `Dead` is allowed only
with confirmed process death, not merely because the stdio cannot be rejoined;
otherwise `Unknown`. Same-boot/namespace positive absence can settle cleanup,
but an intended/accepted in-flight turn remains `unknown`, and Core cancels its
queued successors without resend. A later explicitly authorized conversation
turn is distinct from resending the unknown turn and obeys C1 admission.

## 8. B1 followup gate: qualification, not scope reduction

Open gate **CLAUDE-BOUND-1** is post-release (owner, 2026-10-06; bead
via-mv5): the first release supports Claude's `full` bound only and refuses
the limited bounds by name. Existing C5/C6 findings support
candidate restricted file-tool policies only. They do not establish general
read-only/workspace confinement, network control, or a sandbox for every tool.
Claude's documented OS sandbox concerns Bash/children; other surfaces and
vendor state writes require separate analysis.

Required followup, using the approved probe workflow and required installation
authority rather than silently installing dependencies:

1. Provide `socat` and the documented sandbox dependencies on Linux, plus an
   actual macOS runner. Record binary versions and effective managed settings
   without credentials. Repeat strict startup with
   `sandbox.enabled:true`, `failIfUnavailable:true`,
   `allowUnsandboxedCommands:false`; prove missing/disabled sandbox fails closed.
2. Review a complete per-bound execution-surface policy, covering explicit
   built-in tools, Bash and children, hooks, MCP, subagents, alternate interpreters,
   symlinks, hard links, rename/path traversal, temp directories and added roots.
   Separate Claude's transcript/auth bookkeeping from model-directed effects.
   Never declare OS-wide read-only if vendor bookkeeping writes are excluded.
3. For each candidate `read_only` and `workspace_write` recipe, prove permitted
   reads/writes and denied writes to outside sentinels, including Bash, child
   processes and escapes. Remove ambient hooks/MCP or prove effective exclusion;
   inspect init and managed-policy behavior. Permission denials must settle
   within A6's bound. An unavailable tool alone is insufficient evidence for a
   supported general coding route unless that limitation is explicitly accepted.
4. Repeat each recipe after same-ID resume and bound changes, with schema/step
   changes; verify no stale permissions and no new conversation. Test network
   denial separately across every executable surface before enabling it.
5. Independent Sol review decides whether the measured policy fulfills C1's
   requested bound. If native vendor composition cannot satisfy it, return a
   concrete external-containment proposal for owner discussion; do not introduce
   that new route/prototype here or mark the gate passed through refusal.

Candidate file-only recipes are `--restricted --tools Read,Glob,Grep` with
`dontAsk`, and `--restricted --tools Read,Write,Edit` with `acceptEdits` plus
explicit `--add-dir`. These are inputs to the qualification, not currently
advertised C1 bounds. Temporary limitations and the exact revisit conditions
must appear in user-facing describe/help and the release report.

## 9. Exact implementation and qualification tests

These are **required future tests**, none run by this documentation task. Build
sanitized minimal fixtures from protocol structure, not copied private sessions.
Use the real daemon and Store where lifecycle assertions require them. Every
fixture case emits the coding-standard summary, event references, consistent
Store backup, hashes and report. The live rows run in the qualification runner
`scripts/qualify/claude.py`. Its evidence package is `summary.json` plus the
per-case directories (owner, 2026-10-06). Missing infrastructure leaves a live
case incomplete. Threat model: a maintainer runs the runner on their own
Linux machine, the Claude VIA starts runs only the runner's prompts, the
evidence stays private, local and uncommitted (committed docs cite only
`summary.json` facts), and bearer handles never touch disk. A checked
version means what the runner checks: argv against the §4 recipe and VIA's
declared category states (§4 table), not that Claude honours `--restricted`
for each category, nor the child's environment names or HOME; the cap is
checked between turns, with the overshoot bounded to one turn.

| Test name | Original failure / decisive assertion |
|---|---|
| `claude_preflight_pure_version` | describe creates no process/file; no version seen gives `null`/`untested`; a version outside `checked` warns and proceeds; a failed permission-mode echo or missing `interrupt_receipt_v1` fails `protocol` with no resend and is cached for that recipe digest only; `allow_untested` has no effect |
| `claude_reserved_options` | Every normalized alias for owned flags/settings/env is refused before vendor I/O; no arbitrary argv |
| `claude_lazy_init_acceptance` | Logical open returns with internal expected UUID, public ID null/verified false and no opened event; init emitted only after input cannot deadlock; matching init confirms identity/opened but is not acceptance; sole successful terminal confirms before one acceptance token; pre-init rejection echoes UUID without confirming or opening |
| `claude_identity_resume` | Same UUID across three children; historical confirmed ID remains visible with verified false during reopening; matching init/non-rejection result commits one reopened event and verified true; late prior-generation message cannot confirm; mismatch/missing-session rejection never reopens or creates fresh; no duplicate input after loss |
| `claude_steer_*` (via-cli `claude_daemon`) | Admission: a steer outside a tool call (model answering, after the tool's result as VIA's status shows it, after the result, while cancelling) is `not_steerable` with nothing written; a repeated `tool_use` of a completed call, a synthetic assistant `tool_use` and a replayed `tool_result` change nothing (route `ToolCalls` unit tests add parallel closure and the 1,024-call cap, past which admission is refused for the turn); parallel calls keep admission open until the last result (delivered, then `not_steerable`); delivered mid-turn on its replay (state running, one `steer.delivered`); replay just before the result delivers; two identical-text steers get their own outcomes by `uuid` (the replayed one delivered, the other `not_delivered`); result before replay is `not_delivered` and the fake's late vendor turn is stopped before its delayed-work/output boundary; replay then cancel and cancel then replay both deliver with the cancel acknowledged; a receipt listing the waiting steer acknowledges and the steer is `not_delivered`; exit with no result, forced close, the wall (`deadline_wall`) and Wire overflow before the replay give `not_delivered`; Wire overflow after the replay keeps the delivery; a stale steer never reaches the queued successor on its resumed launch, and `expect_turn` of the ended turn is `turn_mismatch`; keyed retries replay a delivery, a refusal and an uncertain outcome. Under observation backpressure (the Adapter's delivery held, Route's 4 MiB read-ahead full of bytes, the result read with no room), a result before the replay still stops the process at once, before the fake's gate 1.5 s on and far inside the stall bound (`claude_steer_lost_under_backpressure_stops_at_once`, failpoints). Observation-channel overflow of the delivery report itself is not driven through the daemon: the session channel bounds both slots (1,024) and bytes (4 MiB), and it refuses the report only when, as the report is sent, no slot is free or the byte room left is less than the report's cost. In the scripted floods tried, one of the flood's own items stalled first (an observation stall, which ended the turn before the replay was read), so the report was never the refused item. Its shared path is `core_steer_report_overflow_is_not_recorded` (via-core `conformance_core`) and `an_unrecorded_steer_report_is_not_recorded`. Daemon shutdown and restart are the shared paths of `a_dropped_turn_answers_its_written_steer`, `a_forced_turn_answers_its_acknowledged_steer` (via-core `conformance_driver`) and `a_keyed_steer_intent_left_open_by_a_restart_is_never_sent` (via-core engine). Withdrawal (route unit tests over Wire's test pipes): `run_turn` dropped before the steer's write was first polled withdraws it, the caller seeing nothing written (`no_active_turn`) and no byte reaching stdin (`a_dropped_run_turn_withdraws_an_unpolled_steer`); the failure path's withdrawal, as on the daemon force before the first poll, answers `no_active_turn` with no byte written (`a_failed_turn_withdraws_an_unpolled_steer`); a steer reaching Route after the fence closed is never queued (`a_closed_fence_refuses_registration`); a write answered `NotWritten` is `no_active_turn`, an `Indeterminate` or failed one `not_delivered` (`an_unwritten_steer_is_not_active_a_cut_one_uncertain`); the control, a polled write, reaches stdin whole (`a_polled_steer_is_written_whole`) |
| `claude_live_steer` | `scripts/qualify/claude.py` case `steer` (`--cases steer` runs it alone; a subset pass qualifies steer on that version, never the version for `CHECKED`). The transcript scan counts unreadable, non-object, untyped and message-less user/assistant records as incomplete (`not_observable`), and the ending message must match the envelope. s1: a steer during a running Bash call is delivered before the result, the final text carries it, Claude's `queue-operation` remove `absorbed_mid_turn` holds it, one vendor turn and no assistant activity after its `end_turn`; s2: a steer during a tool-free answer is `not_steerable`, nothing written, one vendor turn, none after it, the steer nowhere; s3: a steer queued during a Bash call, then cancel: the cancel is acknowledged (so the receipt passed VIA's `still_queued` check) and the steer is `not_delivered`; no assistant output follows the steer in the transcript |
| `claude_fifo_busy_input` | Queue two VIA turns while fake tool runs; first process receives exactly one user message; second starts only after terminal/cleanup; vendor queue count has no authority |
| `claude_schema_replace_clear` | Disjoint schemas A/B and null across same UUID; actual structured output validated by Core; present-but-invalid output fails `structured_output_invalid`; missing output keeps `completed` with warning `structured_output_missing`; launch rejection never recreates session |
| `claude_agentic_step_limit` | N=1 terminal error_max_turns maps failed/budget_exceeded/max_steps even with num_turns=2; N=2 on resume succeeds; null clears flag; N counts agentic iterations, not tool calls |
| `claude_instructions_effort` | Frozen instruction bytes reapplied after source file changes; explicit model-supported effort preserved on resume; invalid effort refused; large argv budget error before prompt |
| `claude_never_ask` | Denied action settles; live permission_denied and terminal denials deduplicated (c4: one denial); a decline-caused denial is suppressed (c11b: one decline, zero denials); unknown request refusal or fail-closed action completes within 5 s while normal observations are full |
| `claude_interrupt_pairing` | Correct nested receipt then abort terminal acknowledges; wrong IDs, missing terminal, late response, natural-success race and duplicate cancel never falsely acknowledge |
| `claude_cleanup_not_ack` | Cleanup is group-based: a receipt or terminal is not cleanup, and verified group absence settles it even with a tool still open; child surviving leader exit not quiescent; anchor force not acknowledgement; group absence provenance required |
| `claude_leftovers_reported` | A cancel during Bash: a clean turn's `leftovers` is an empty scan; a child leading its own group outlives the cancel and is reported while the vendor's group is still proved absent (also through the daemon, `claude_leftovers_on_the_envelope_through_daemon`) |
| `claude_recovery_no_submit` | Crash after intent/before acceptance, accepted crash and survivor: zero replay messages; verified anchor cleanup only; unverified anchor never signalled; recovered turn unknown |
| `claude_normalizer_accounting` | Repeated assistant block not doubled; the `result.usage` aggregate supersedes partial assistant snapshots; denial dedup; synthetic API-error message never progress; unknown/malformed/duplicate terminal and cross-generation late traffic; turn token vs session cumulative cost, `fallback_credit` in vendor, absent fields and counter reset |
| `claude_stream_limits` | Oversize stdout, stderr flood, stalled normalizer, large final payload: bounded memory, final text in a file; cancel/close still serviceable; no false successful truncated envelope |
| `claude_live_recipe_continuity` | Exact §4 recipe, existing login, four launches, nonce recall, schemas replace/clear, instructions/effort/steps and Write and Bash tool operation; emit versions/env names only |
| `claude_live_interrupt` | Observe a real long-running tool, receipt, abort terminal, tool completion and verified cleanup; then same-ID next turn. The SIGTERM-only negative is not a live case (owner, 2026-10-06): that a signal death is never an acknowledged cancel is normalizer behaviour, covered by `claude_cleanup_not_ack` (variant `claude_cleanup_not_ack_forced`) |
| `claude_live_mcp_resume` | Unrestricted MCP discovery on resume launches: MCP servers requested on, a `--resume` launch loads the user's servers as the session's first launch did (m1 and sA covered new sessions only); status stays `on`. While VIA records no init inventory (via-7c6), Claude's own MCP debug lines are the evidence (owner, 2026-10-06): connected servers by name, at least one on the spawn and the same on the resume, none with MCP off; none connected on the spawn is `not_observable` |
| `claude_live_bounds` | CLAUDE-BOUND-1 matrix on Linux/macOS including missing dependency fail-closed and resume-bound changes; infrastructure failure never passes |

Run the repository verification gate when code lands. Focused default test
selection: `cargo nextest run --locked --workspace -E 'test(/^claude_/)'`;
failpoint selection additionally enables `--features via-cli/test-failpoints`.
Live tests require an explicit live feature/ignored-test runner selected by the
implementation and a recorded nonzero test count; do not let a regex selecting
zero tests serve as acceptance. Keep network and credentials out of default CI.

## 10. Exact shared-contract amendments proposed for integration

1. **Superseded** (owner OD1, 2026-09-30): `allow_untested` stays in C1 as
   immutable session policy and idempotency identity, but has no effect
   (C1 §4, C2 §5).
2. **Superseded** (owner OD1, 2026-09-30): C1 P13 and C2 A2/§5 now carry the
   version rule; there is no exact version set.
3. **Superseded** (adapter design VC10): `describe` reports the last version
   seen from an init; there is no HostProbe `--version` discovery.
4. **C2 open_session/SessionDriver; C1 §3.7 status and §6.1 session events:** add
   internal `VendorIdentity { expected_id, confirmed_id: Option<VendorSessionId>,
   verified: bool }`, scoped to the current connection generation, and persist
   through Core. “A CLI whose init follows input may open logically with an
   internal expected ID and `verified:false`, returning the driver before input.
   `status.vendor_session_id` is nullable and contains only the last confirmed
   ID; `status.vendor_identity_verified` is false until this launch is confirmed.
   Reopening retains a historical confirmed ID but resets the flag to false.
   A matching init or non-rejection result produces the internal observation
   `session.vendor_identity_confirmed {vendor_session_id, connection_id}`.
   Core verifies that connection is current and atomically persists confirmed
   identity, verified true, and `session.opened` on first confirmation or
   `session.reopened` on later confirmations. Emit once per connection, before
   any acceptance derived from the same message. No opened/reopened event is
   emitted for a pre-init startup/resume rejection, even with an echoed expected
   UUID. The VIA receipt/session exists independently of vendor confirmation.
   Every init/result ID is checked; mismatch fails `resume_mismatch` without
   replacement or resend. No pre-input identity-verification guarantee is made.”
   Acceptance still requires prompt-associated evidence, not init. (Adapter
   design AD3 since made `open_session` logical on every route: identity is
   confirmed in the first `run_turn`, never during open; C2 §2.)
5. **C2 §6.2 Claude process/start rows:** replace per-session reuse/restart-on-change
   with “one private process per VIA turn; persistent same vendor UUID; apply
   effective parameters at every launch; Core retains all queued inputs”.
6. **C2 A3/A6 and C1 Q6:** resolve A3 as partial interrupt with the nested
   receipt/terminal rules in §7; steer partial `queued_after_current_tool`
   (§5; amended by the steer probe, 2026-11-07). Resolve A6 deadline as 5 s
   on the control path, retaining the unknown-request encoding qualification
   gate and fail-closed behavior; a fabricated/dropped refusal is not success.
7. **C2 capabilities semantics:** add `max_steps: partial, semantics:
   agentic_turn_limit`; annotate Claude error_max_turns as a vendor failure with
   class hint budget_exceeded and stop reason max_steps, distinct from C1's
   normal completed max-steps stop. Do not reinterpret num_turns as tool count.
8. **C1 §4.2 and C2 bound/recovery rows:** Claude's limited bounds `read_only`,
   `workspace_write`, and `network:false` remain unqualified/refused pending
   CLAUDE-BOUND-1. `full, network:true` is the separate eligible candidate and
   becomes qualified only after the exact §4 recipe passes
   `claude_live_recipe_continuity`; its pending qualification is not a claim
   that CLAUDE-BOUND-1 refuses full. C1's table and describe must distinguish
   these temporary refusals and qualification states precisely. Distinguish
   tool permissions from Bash OS sandbox and all-tool containment. Replace
   “un-rejoinable survivor → Dead”
   with “un-rejoinable survivor → Unknown; Dead only with confirmed death”.
   No live rejoin and no replay; inability to rejoin is not death evidence.

Reviewer must resolve §§3/4/6/8 qualification gates and these amendments before
dependent implementation is accepted. Code may implement the reviewed refusal
and failure paths while external qualification is pending, but the corresponding
release gates remain open.
