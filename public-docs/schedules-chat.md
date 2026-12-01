---
title: Heartbeats from chat
description: Ask an agent to wake up periodically and continue the same conversation.
nav: Chat
order: 26
category: Schedules
---

# Heartbeats from chat

Ask an agent with [Paseo tools enabled](/docs/orchestration#get-started) to create a **heartbeat**. A heartbeat sends a recurring prompt into the current conversation without launching another agent.

> Every 20 minutes, check where you left off on this refactor and take the next step. Stop the heartbeat when the refactor is done, or let it expire after two hours.

Use `create_heartbeat` to set the prompt and cadence and `delete_heartbeat` to stop it. A repeated call to `create_heartbeat` with the same name replaces a non-completed heartbeat in that conversation; to change an unnamed heartbeat, delete it and create a new one. See the [MCP reference](/docs/mcp#schedules-and-heartbeats) for the arguments.

For work that should run in a fresh agent each time, such as daily issue triage, [create a schedule in the Schedules view or CLI](/docs/schedules#ways-to-create-one). An agent chat cannot manage new-agent schedules through its injected tools.
