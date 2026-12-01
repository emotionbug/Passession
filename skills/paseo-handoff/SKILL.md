---
name: paseo-handoff
description: Hand off the current task to another agent with full context. Use when the user says "handoff", "hand off", "hand this to", or wants to pass work to another agent.
user-invocable: true
---

# Handoff Skill

Transfer the current task — context, decisions, failed attempts, constraints — to another worker. A fresh worker starts with **zero context**, so the handoff prompt must be a self-contained briefing.

**User's arguments:** $ARGUMENTS

## Prerequisites

Read the **paseo** skill. Use provider-native subagent tools for local work and the remote tools for a connected destination the user has selected. Don't use the CLI or human/unbound tools to create a local handoff.

## Parsing arguments

1. **Agent settings** — use the requested provider-native settings for a local handoff. For a remote handoff, choose the model from `list_remote_models` on the destination. The injected tools cannot resolve a saved profile by name; use its settings only if supplied or already known and supported. Say when the requested selection isn't available.
2. **Directory** — use the requested existing directory. Local placement follows the provider's rules; remote creation requires an explicit destination `cwd`. An externally managed Git worktree can be used if it already exists.
3. **Task description** — anything else the user said.

## The handoff prompt

Do not assume the receiving worker has your context. Include:

```
## Task
[Imperative description.]

## Context
[Why this task exists, required context.]

## Relevant files
- `path/to/file.ts` — [what it is and why it matters]

## Current state
[What's done, what works, what doesn't.]

## What was tried
- [Approach] — [why it failed or was abandoned]

## Decisions
- [Decision — rationale]

## Acceptance criteria
- [ ] [Criterion]

## Constraints
- [Must-not / must-preserve]
```

**Preserve task semantics.** Investigate-only → "DO NOT edit files." Fix → "implement the fix." Refactor → "refactor, not rewrite." Carry the user's exact intent.

## Launch

For a local handoff, give the briefing to a fresh provider-native child and report how the user can inspect its work. Don't represent a native child as an independent Paseo session. If the user needs a separate local conversation, give them the briefing to start it in the app.

For a new remote handoff, call `create_remote_agent` with the explicit destination `serverId`, an existing destination `cwd`, the chosen `providerModel` as `provider`, a `[Handoff] <task>` title, and the briefing as `initialPrompt`. Report the qualified `{serverId, agentId}` and directory. This managed child remains in the parent's Subagents track; detach is a user action. If the user instead asks to continue a specific existing remote session, reuse it via `send_remote_agent_prompt` without changing its parentage.

Report dispatch or creation, not completion. Do not poll for the handoff to finish.
