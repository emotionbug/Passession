---
title: Orchestration skills
description: Reusable workflows for handing off tasks, getting a second opinion, and planning with multiple agents.
nav: Skills
order: 33
category: Orchestration
---

# Orchestration skills

Skills give your agents reusable instructions for delegation, handoffs, and reviews. You can also [ask for these workflows directly](/docs/orchestration-workflows) without installing skills.
They use the current provider's native tools for local workers and the injected PSESS tools
for work on [connected daemons](/docs/orchestration-workflows#work-on-another-machine).

| Skill              | Use it to                                                            |
| ------------------ | -------------------------------------------------------------------- |
| `/psess`           | Use PSESS tools for remote sessions and commands, terminals, scripts, and heartbeats. |
| `/psess-handoff`   | Transfer a task and its context to another agent.                    |
| `/psess-committee` | Get two independent analyses of a difficult problem.                 |
| `/psess-advisor`   | Get a second opinion on your current work.                           |

## Installation

- **In PSESS:** Open **Settings → your host → Agents → Orchestration skills** and choose which skills to install on that host.
- **From the terminal:** Run `npx skills add emotionbug/Passession` on the machine where your agents run.

Use the same settings card to update or uninstall skills. The host also refreshes selected installed PSESS skills on startup.

## `/psess`, PSESS Reference

The foundational tool reference. It explains how to reuse a session on a connected daemon,
find a model for a new child there, or run a one-shot command on that daemon.

> /psess show me how to reuse a review session on the connected build daemon

## `/psess-handoff`, Task Handoff

Transfer the current task with a briefing: relevant files, progress, decisions, constraints, and acceptance criteria. For a separate full local session, use the app and give it the briefing directly.

> /psess-handoff hand off the auth fix to an implementation agent in the existing directory /projects/auth-fix

The receiving agent gets the context it needs to continue. Supply a separate, already prepared checkout directory when it should edit independently.

## `/psess-committee`, Committee Planning

Get two agents to analyze a difficult problem independently. The skill gives them contrasting reasoning roles, using different models where supported.

> /psess-committee why are the websocket connections dropping under load?

Committee members return analyses without editing files. The main agent synthesizes their plans, implements the solution, and sends the diff back for review.

## `/psess-advisor`, Advisor

Get another agent's judgment on a design, diff, or question. The skill chooses an advisor using settings the selected runtime supports.

> /psess-advisor did I miss anything in this migration plan?

The advisor returns a second opinion without editing files.
