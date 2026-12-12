---
title: Common orchestration workflows
description: Prompts for delegating, parallelizing, reviewing, and continuing agent work with Paseo.
nav: Common workflows
order: 31
category: Orchestration
---

# Common orchestration workflows

Ask your main agent for one of these workflows. For work on the same daemon, use the provider's
native subagent tools when available; no Paseo tool injection is needed. For cross-daemon work,
see [Work on another machine](#work-on-another-machine).

Open **Session tools → Set up an OMP team** to choose lead, exploration, implementation, review and verification roles for this project. Native team settings apply to new OMP launches. Use a linked assignment for a role that needs a different provider.

For repeatable work, choose **Workflows**. Each step starts a separate session and receives an excerpt of the previous result. Check the destination before allowing an automatic step. Closing the app does not stop the host. Review interrupted steps before retrying; the host does not replay them on restart.

## Send work to a different model

Keep planning in your main chat and delegate implementation:

> Use your native subagent tools to delegate the parser change in this checkout. Use a different model if your provider supports it. Have the worker run the focused tests and report back.

The provider decides which models and directories its native workers can use. For a different
provider, start a separate Paseo session yourself or delegate to a connected daemon that offers it.

## Fan out research

Split independent questions between workers:

> Use your native subagent tools to split this research three ways. Have one trace the request path, one inspect the tests, and one look for related regressions. Do not edit files. Synthesize their findings when all three report back.

Your main agent collects the findings. Where Paseo can observe the provider's workers, they appear in the Subagents track.

## Parallelize edits without collisions

Prepare separate local checkouts first. If your provider supports selecting a directory for each native worker, ask:

> Run two native subagents in the existing directories /projects/parser-fix and /projects/ui-fix, one per issue. Have each run the focused checks for its change. Summarize both diffs when done.

Otherwise, [start separate Paseo sessions yourself](/docs/parallel-development). Paseo does not create or manage worktrees; use existing checkouts.

## Implement, then review

Choose different agents for making and judging a change:

> Use a native subagent to implement the change. When it finishes, launch an independent native reviewer to check the diff for correctness, missing tests, and unnecessary complexity. Bring the review back here.

Use **Session tools → Review and verify changes** to inspect local changes, recent checks, CI and open review threads. Check the selected reviewer and open a separate draft so it does not inherit the implementer's conversation. A local test result can predate your latest edit; CI covers only pushed changes.

## Send a prompt to another agent

To send a prompt to an existing full Paseo session yourself, copy its **agent ID** from the receiving
tab's context menu. Open that conversation in the app or use [`paseo send <id>`](/docs/cli#sending-messages)
against the daemon that owns it.

For agent-to-agent follow-ups on the same daemon, use the provider's native subagent control if it
supports one. For a full session on a connected daemon, use `send_remote_agent_prompt` as shown below.

## Check, redirect, or continue work

Send these prompts separately as needed:

> Summarize what the subagents are doing and flag anything blocked.

You get a progress summary in the main conversation.

> Tell the parser worker to add the malformed-input case and rerun its test file.

The worker continues in its existing conversation.

> Cancel the UI worker's current turn, but keep the agent so I can redirect it.

This works when the provider offers a native cancellation control. For a full remote Paseo
session, stop the turn through an authorized app or CLI connection to the destination.

## Work on another machine

Register the destination on the daemon running the main agent using
[`paseo --host A host add …`](/docs/cli#connected-hosts), then
[enable Paseo tool injection](/docs/orchestration#get-started). A saved host in the app is a
client connection, not a daemon peer. [Hub](/docs/hub) is separate and is not required.
The checkout and, for a new session, the provider and model must be available on the destination.

> On the connected build-box daemon, continue my parser build investigation in /srv/checkouts/parser. Reuse the existing session if it fits; otherwise start a fresh child there with codex/gpt-5.4. Investigate the failing build without changing files.

1. Use `list_connected_daemons` and select build-box's `serverId` from `hosts`. Do not use
   `self.serverId`, the label, or `registrationId` as the argument. Use that peer's `os` when
   choosing paths or shell syntax; the example below assumes a Unix destination.
2. Use `list_remote_agents` with that `serverId` and `cwd: "/srv/checkouts/parser"`. Inspect a
   candidate with `get_remote_agent_status` or `get_remote_agent_activity`. If it has the
   conversation you want to continue, send the assignment with `send_remote_agent_prompt`
   using its `agentId` and the same `serverId`. This does not change parentage.
3. If a new child is needed, call `list_remote_models` with that `serverId`, the intended
   `cwd`, and `query: "gpt-5.4"`.
   Check for the requested `providerModel` (`codex/gpt-5.4` in this example). If available, copy it
   into `create_remote_agent.provider` with the same `serverId`, `cwd: "/srv/checkouts/parser"`,
   a `title`, and the assignment as `initialPrompt`. Keep the returned `{serverId, agentId}`
   for follow-ups. Report an unavailable requested model rather than guessing a replacement.

Both operations return before the work finishes. With `notifyOnFinish` left on (the default),
wait for a notice rather than polling. Destination access is still checked and a permission
request is not a finish notice. If the destination is unavailable, neither operation falls back
to the calling daemon.

If you only need the result of a shell command on the other daemon, use
[`run_remote_command`](/docs/mcp#terminals) instead of creating a child or typing into a PTY.

## Keep an agent working with a heartbeat

A heartbeat prompts the same agent periodically, preserving its conversation:

> Use Paseo to create a heartbeat every 10 minutes. Continue this migration in small steps, run the focused checks after each step, and delete the heartbeat when the migration is complete. Set it to expire after two hours.

The agent resumes the task on that cadence. For a fresh agent on each run, [set up a schedule in the app or CLI](/docs/schedules#ways-to-create-one).

## Where the work appears

Open the **Subagents track** near the composer to inspect delegated work.

|              | Managed child on a connected daemon | Native provider subagent |
| ------------ | ----------------------------------- | ------------------------ |
| Provider     | Explicit provider/model available on the destination | Managed by the parent provider |
| Directory    | Explicit existing destination directory | Managed by the provider |
| Conversation | Full session you can open and prompt | A transcript where supported, not a separate Paseo session |
| Controls     | Standard Paseo session controls on the destination | Managed by the provider |

A new managed child appears in the parent's track. Reusing an existing session leaves its parentage
unchanged. To make a managed child a top-level agent, detach it in the app or with
[`paseo agent detach`](/docs/cli#agent-modes) on its destination. See the [MCP reference](/docs/mcp#mental-model)
for directory and parentage rules.
