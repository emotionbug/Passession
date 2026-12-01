---
title: Orchestration
description: Coordinate agents across providers and machines, delegate work, and keep tasks moving with schedules and heartbeats.
nav: Overview
order: 30
category: Orchestration
---

# Orchestration

Paseo lets your coding agents coordinate other agents, split work across providers and machines, and keep tasks moving automatically.

You can also supervise tasks in the native app: [run parallel tasks in existing directories](/docs/parallel-development), inspect their diffs and read-only script logs, and test with your project's tools or an external browser/terminal before choosing what to merge.

## What your agents can do

- **Delegate locally:** split research, implementation, and review with your current provider's native subagent tools, when available. The provider controls worker models, directories, and follow-ups.
- **Work across daemons:** on a [connected daemon](/docs/orchestration-workflows#work-on-another-machine), reuse a session and its conversation, or start a fresh child with a provider, model, and directory available there.
- **Coordinate ongoing work:** check progress, send follow-ups, and collect results using the controls for that worker.
- **Create a heartbeat:** have an agent [prompt itself periodically](/docs/orchestration-workflows#keep-an-agent-working-with-a-heartbeat) to continue work in the same conversation.

## Get started

For local delegation, ask your agent to use its provider's native subagent tools. This does not
require Paseo tool injection. If the provider does not support the requested workflow, you can
start a separate local session in the app or CLI.

### Built-in Paseo tools (MCP)

Enable Paseo tools for work on connected daemons, managing configured scripts on the agent's host,
and creating a heartbeat for the current conversation. Register a destination only for work on
another daemon.

1. [Register the destination daemon on the agent's daemon](/docs/cli#connected-hosts).
2. Open **Settings → your host → Agents** on the agent's daemon and turn on **Enable Paseo tools**. Injection is off by default.
3. Start a new agent or reload an existing one so it receives the tools.
4. Ask:

> On the connected build daemon, continue the existing parser review. If there isn't a suitable session, start a fresh child in /srv/checkouts/parser with codex/gpt-5.4, which is configured there.

See the [remote workflow](/docs/orchestration-workflows#work-on-another-machine) for how the agent
selects a destination, reuses a session, or starts a child. A new child appears in the
**Subagents track**. The caller gets finish and permission notices by default. Enabling tools does
not authorize the remote work: the peer link and destination permissions must allow it.

See the [MCP reference](/docs/mcp) for tool configuration and the full catalog. [Orchestration skills](/docs/skills) are optional reusable workflows.

### CLI

Use the CLI from your own terminal to launch and manage full Paseo sessions independently of tool
injection. With Paseo installed, a running host, and Codex configured:

```bash
paseo run --provider codex --no-wait \
  "Review this branch without changing files"
paseo ls -a
```

The first command starts a top-level session in the shell's current directory and returns immediately;
the second lists archived and background sessions as well. No directory or branch is created.

See the [CLI reference](/docs/cli) for follow-ups, output, directory selection, and remote hosts.

## Pick settings once with profiles

Save a provider, model, thinking level, mode, and available feature settings as an **agent profile**, then select it in one click when creating an agent.

Add **When to use** notes to record what each profile is for: UI work, planning, or independent review. [Create agent profiles](/docs/agent-profiles).

## Go further

- [Delegate implementation and get an independent review](/docs/orchestration-workflows#implement-then-review).
- [Run parallel changes in separate directories](/docs/orchestration-workflows#parallelize-edits-without-collisions).
- [Coordinate work on another machine](/docs/orchestration-workflows#work-on-another-machine).
- [Create recurring jobs](/docs/schedules) or [continue a task with a heartbeat](/docs/orchestration-workflows#keep-an-agent-working-with-a-heartbeat).
- [Install reusable orchestration skills](/docs/skills).
