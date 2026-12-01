---
name: paseo-advisor
description: Spin up a single agent as an advisor — second opinion on the current task. Use when the user says "advisor", "second opinion", "what does X think", or wants an outside take without delegating the work itself.
user-invocable: true
argument-hint: "[--profile <name>] <question or topic>"
---

# Paseo Advisor

Single agent. Reads the situation you're in. Gives a judgment. You decide what to do — the advisor doesn't drive the work.

**User's request:** $ARGUMENTS

## Prerequisites

Read the **paseo** skill. Use the current provider's native subagent tools for a local advisor. If the user directs the work to a connected daemon, follow the skill's remote flow. Don't use the CLI or human/unbound tools to create a local advisor.

## Picking the advisor

Match the advisor to the work: design and approach, audit and review, or research and root-cause analysis. Prefer a contrasting perspective where the runtime supports it. For local work use the provider's supported subagent settings. For remote work, confirm the desired model with `list_remote_models` on the destination. If `--profile` is specified, use its settings only if already supplied or known and supported there; the injected tools cannot look up saved Paseo profiles. Say when the requested choice cannot be used.

## The briefing

The advisor has zero context. Make it self-contained:

- The question, sharply.
- What you've considered and what you've ruled out.
- Relevant files by path (don't paste — let the agent read).
- Explicit ask: "give me a recommendation, with reasoning."

End with the no-edits suffix:

```
This is analysis only. Do NOT edit, create, or delete any files. Do NOT write code.
```

## Forwarded skills

If `$ARGUMENTS` contains another skill reference — `/unslop`, `/unslop-risk`, `$unslop`, etc. — the user is asking the advisor to run that skill against the current task. Examples:

- `/paseo-advisor /unslop` → advisor runs `/unslop` on the current diff.
- `/paseo-advisor /unslop-risk` → advisor does an unslop-risk review.
- `/paseo-advisor $diagnose this build failure` → advisor invokes `/diagnose`.

Parse the forwarded skill name out of `$ARGUMENTS` (`/<name>` or `$<name>`). In the briefing, tell the advisor explicitly:

```
Invoke the `<name>` skill against this task. Load it via the Skill tool before doing anything else.
```

Pass through any remaining arguments after the skill name as the skill's own input. The advisor — not you — runs the skill; you're still just the orchestrator handing it the work.

## Launch and synthesize

Start an advisor with the briefing and a descriptive title such as `[Advisor] <topic>` where supported. If the user asks to continue an existing remote advisor, send the briefing with `send_remote_agent_prompt` rather than creating a duplicate. Use the provider's native completion mechanism locally or await the remote finish notification. Synthesize the advisor's verdict and your recommendation.

## Persistent advisor

If the user wants ongoing input ("keep this advisor for the next few decisions"), keep its native child handle or qualified remote `{serverId, agentId}`. Use the provider's follow-up control or `send_remote_agent_prompt` as appropriate; if native follow-ups aren't supported, say so.
