# Docs index

Routing map: read a path only when its trigger applies.

| When | Read |
|---|---|
| Starting or resuming VIA implementation | `docs/workstreams/rust-foundation/session-handoff.md`; for S1, `docs/workstreams/rust-foundation/s1-plan.md` |
| First-release goal, finish criteria or parallel work graph | `docs/workstreams/rust-foundation/goal.md`, `docs/workstreams/rust-foundation/roadmap.md`; live state in Beads |
| Product framing or exploration provenance | `docs/workstreams/handoff.md`; relevant sections of `docs/brainstorms/README.md` |
| Checking what the owner has decided | `docs/brainstorms/README.md` §15–§16; summary in `.repo-context/invariants.md` |
| Public C1 VIA API contract | `docs/specs/via-api-v1.md` |
| Internal C2 adapter contract | `docs/specs/adapter-contract.md` |
| Parent/child ownership, mailbox, tree operations (proposed) | `docs/specs/ownership.md`; boundary in `docs/brainstorms/ownership-decision.md`; slices in `docs/workstreams/ownership/roadmap.md` |
| Worktrees for writers; whether VIA should provision them: deferred to the MCP checkpoint (accepted) | `docs/brainstorms/workspace-lease-decision.md` |
| Global or per-tree event feed, push/streaming, "subscription" (plan item 6; deferred to the MCP checkpoint, accepted) | `docs/brainstorms/subscription-decision.md` |
| Writing Rust code: coding standard | `.repo-context/coding-style.md` |
| Agent-facing MCP server `via mcp`, injection into children (accepted; part A first, part B behind B-AUTH) | `docs/specs/mcp.md`; decision `docs/brainstorms/mcp-decision.md`; slices `docs/workstreams/mcp/roadmap.md` |
| Choosing a route (CLI, SDK, RPC, ACP) for an adapter | `docs/brainstorms/access-methods.md` §1, §3, §6 |
| Defining the envelope, session/turn records or capabilities | `docs/specs/via-api-v1.md`, `docs/specs/adapter-contract.md`; historical rationale in `docs/brainstorms/access-methods.md` §5 |
| Judging whether a route fits the subscription/credential rule | `docs/brainstorms/access-methods.md` §7; `docs/brainstorms/README.md` §7 |
| Probing a route before enabling it | `docs/brainstorms/access-methods.md` §8 |
| Working on one harness's adapter | `docs/brainstorms/research/harnesses/<harness>.md` (multi-harness files group smaller ones) |
| Using or evaluating a vendor SDK | `docs/brainstorms/research/sdks/`; summary in `docs/brainstorms/README.md` §11 |
| ACP questions (verbs, extensions, coverage) | `docs/brainstorms/research/acp.md` |
| A2A or external façade questions | `docs/brainstorms/research/a2a.md` |
| Comparing VIA with neighbours (MCO, Conductor, tmux tools) | `docs/brainstorms/research/landscape.md`; `docs/brainstorms/README.md` §2–3 |
| Language or stack decision, prototype gates | `.repo-context/invariants.md`, `docs/brainstorms/README.md` §15; older rationale in §10, §13, §14 and the language/stack council records |
| Re-running or extending a research run | `docs/brainstorms/prompts/` |
| Review history of the access-methods doc | `docs/brainstorms/reviews/` |
| Domain terms | `.repo-context/CONTEXT.md` |
| Running Codex from another agent | `.repo-context/running-codex.md` |
| Checks before finishing | `.repo-context/verification.md` |
| Task lifecycle and session close | `.beads/beads.md` |
