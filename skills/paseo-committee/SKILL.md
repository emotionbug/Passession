---
name: paseo-committee
description: Form a committee of two high-reasoning agents to step back, do root cause analysis, and produce a plan. Use when stuck, looping, tunnel-visioning, or facing a hard planning problem.
user-invocable: true
---

# Committee Skill

Two workers with distinct reasoning roles, fresh context for new workers, and independent planning in parallel.

**User's additional context:** $ARGUMENTS

## Prerequisites

Read the **paseo** skill. Use the current provider's native subagent tools for local members, or the remote tools for a destination the user has selected. Don't use the CLI or human/unbound tools to create local committee members.

## Composition

Choose two members with different reasoning roles: one to trace likely causes and one to challenge the assumptions or compare alternatives. Use different models when the runtime offers that choice. For a connected daemon, use `list_remote_models` to choose models available there. The injected tools cannot resolve saved profile names; apply only supplied or already known settings that the chosen runtime supports.

## Hard rules

- **No edits.** Every prompt to a committee member ends with the no-edits suffix:

  ```
  This is analysis only. Do NOT edit, create, or delete any files. Do NOT write code.
  ```

- **Wait without polling.** Use the provider's native completion mechanism for local members. For new remote children or prompts to existing remote sessions, leave `notifyOnFinish` on.

## Workflow

1. Write a shared problem statement, then give each member its own role and end both briefings with the no-edits suffix.
2. Start both workers in parallel. Use `[Committee] <task>` titles if supported. On a connected daemon, reuse a specified committee session instead of creating a duplicate.
3. Collect both responses.
4. If they disagree, use available follow-up controls to share each argument with the other. If those controls are unavailable, compare the arguments yourself and report any remaining disagreement.

Share the consensus with the user. Summarize where the agents diverged and how they resolved it.
