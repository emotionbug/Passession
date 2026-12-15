---
name: psess
description: Use PSESS tools for connected-daemon delegation, remote commands, terminals, scripts, local session controls, and heartbeats. Includes owner CLI examples for registrations, projects, and schedules.
---

PSESS manages coding agents and terminals. Use the tools exposed to this session. Owner CLI examples are for helping the user operate PSESS.

## Local delegation

Use your provider's own subagent tools for same-daemon work. Use its native wait, status, and follow-up controls; not every provider exposes those controls or supports a different model or directory. If your provider lacks the requested capability, say so. Don't substitute PSESS CLI, SDK, or human/unbound MCP calls for the missing local delegation tools.

## Connected hosts

When work should run on another daemon, call `list_connected_daemons`. Select a destination `serverId` from `hosts`, never `self.serverId`, a label, or a `registrationId`. A host saved in the app is a client connection; it is not a daemon peer registration. Hub runs externally triggered workflows and is not required for peer delegation.

Check that destination's `hosts[].os` when choosing shell syntax or paths (`linux`, `macos`, `windows`, etc.). `self.os` describes the calling daemon only. An offline peer shows the last verified connection's observation; `null` means the peer did not report an OS. If unknown, confirm it rather than assuming it matches the caller.

Each of these agent-bound tools requires the destination `serverId`:

1. **Reuse an existing session:** call `list_remote_agents` with `{ serverId, cwd? }` to find a candidate if you don't already know its `agentId`. `cwd` filters on the destination and never defaults to your directory. Verify the intended conversation with `get_remote_agent_status` or `get_remote_agent_activity` using `{ serverId, agentId }`. If it fits, call `send_remote_agent_prompt` with `{ serverId, agentId, prompt }`; the existing conversation continues without changing parentage.
2. **Start a fresh child instead:** call `list_remote_models` with `{ serverId }` or, for example, `{ serverId, query: "gpt-5.4" }`. Pass the intended `cwd` there when model availability depends on the directory. Copy the desired result's `providerModel` into `create_remote_agent.provider`, not its display label. Call `create_remote_agent` with `{ serverId, cwd, provider, title, initialPrompt }` on the same destination, using an existing absolute path there. Local directory and provider settings are not inherited. If discovery is still `loading`, the result is incomplete. If the requested model is unavailable, report that rather than substituting one. Keep the returned `{ serverId, agentId }` for follow-ups.

`create_remote_agent` and `send_remote_agent_prompt` default `notifyOnFinish` to `true`; they return before work finishes. Continue your work and wait for the notification rather than polling. `send_remote_agent_prompt` defaults `activeTurnBehavior` to `steer` (falls back to `interrupt` when steering is unavailable). Set `activeTurnBehavior` explicitly if needed.

PSESS tool injection is off by default. Having a tool exposed does not grant access to a destination: the link's authority and the destination's RPC checks still apply. The destination provider can independently require approvals. A permission notice is not a finish notice; permission tools on the origin daemon do not act on the destination. Use an authorized client connected to the destination to respond.

`list_hosts`, `create_agent`, `send_agent_prompt`, `get_agent_status`, `get_agent_activity`, and `list_agents` remain available to owner MCP clients, not to agents through PSESS's injected catalog. Bound agents also do not have local provider, model, or profile discovery tools.

Manage registrations through the CLI; use the returned `registrationId` for updates and removal:

```bash
psess --host localhost:6768 host add localhost:6779 --label build
psess --host localhost:6768 host ls --json
```

## Projects

Manage the daemon's project registry through the CLI:

```bash
psess project create [path]
psess project ls
psess project rename <project-id> <name>
psess project rename <project-id> --reset
psess project delete <project-id>
```

For a local daemon, `project create` defaults to the current directory and resolves relative paths on the CLI machine. With `--host` or `PSESS_HOST`, always provide a path; the target daemon interprets it on its own machine. Deleting a project archives its associated records and removes it from PSESS without deleting directories or Git worktrees.

## Local directories

Start sessions in an existing directory on the selected daemon. PSESS does not create or manage Git worktrees, run automatic setup/teardown hooks, or migrate existing directories. An externally managed Git worktree is usable by passing its directory as `cwd`.

## Scripts

Manage configured `psess.json` scripts in the app or with the CLI. The CLI accepts a session ID or local directory:

```bash
psess script ls [--cwd <path> | --agent <agent-id>]
psess script start <name> [--cwd <path> | --agent <agent-id>]
psess script stop <name> [--cwd <path> | --agent <agent-id>]
```

## Terminals and remote commands

Use `run_remote_command` with `uploads` (send) or `downloads` (fetch) instead of embedding file contents in shell commands. Both are lists of `{"localPath":"input.bin","remotePath":"input.bin"}`. Use paths inside the calling agent's working directory (absolute for owner MCP) and inside the peer's `cwd`, respectively. Parent directories must exist. Limit each direction to 16 regular files, 1 GiB each. Use `overwrite: true` per file only when replacement is intended. Omit `command` for a direct copy. Otherwise uploads precede the command and downloads run only on success. Check `completed` after a transfer error; earlier steps may already have succeeded.

For a single command or multiline script on a connected daemon, make one `run_remote_command` call with the entire script. Use a `serverId` from `list_connected_daemons` and an existing absolute `cwd` in the destination's path syntax. Example for a Unix destination with `git` on its system `PATH`:

```json
{"serverId":"srv_build","cwd":"/srv/checkouts/parser","command":"git status --short","timeoutSeconds":15}
```

Replace the example ID and directory with the user's destination. Use POSIX shell syntax on Unix and Windows PowerShell syntax on Windows. Commands run non-interactively with the destination's system `PATH`. The execution deadline defaults to 30 seconds and accepts 1–120. Check `exitCode`, `timedOut`, `stdout`, `stderr`, and both output truncation flags. This tool does not create a terminal or preserve shell state. Do not use it for background services or send a bounded job in fragments to a persistent shell and poll for the result.

Use `list_terminals`, `create_terminal`, `capture_terminal`, `send_terminal_keys`, and `kill_terminal` for interactive shells and terminal programs. Omit `serverId` for the calling daemon. For a peer, pass its `serverId` on every call. `list_terminals` on a peer needs an absolute destination `cwd` or `all: true`; `create_terminal` needs an existing absolute workspace `cwd`. Keep the returned terminal ID paired with the host. Use `capture_terminal` for output (with `query` for a literal search), not to interact. Use `send_terminal_keys` with `literal: true` for text and, for example, `keys: "Enter"` for a separate key press.

Remote terminal creation, input, termination, and one-shot commands run on the destination without confirmation there when the daemon link has `workspace.write`. Never replay a mutation after a lost response or fall back to local execution. Listing terminals and capturing output are read-only.

## Agents

For `create_remote_agent`, `workspaceId` in the result is internal ownership metadata, not a placement selector. Use `cwd` to choose an existing destination directory. Optional `settings` can set `modeId`, `thinkingOptionId`, and provider-specific `features` supported there; if omitted, the destination's defaults apply.

A newly created remote session is your managed child and appears in the Subagents track. Detach is a user gesture, not an agent tool. Reusing an existing session does not make it your child.

The following controls operate on the calling daemon only. For a remote session, direct the user to an authorized app or CLI connected to the destination.

**`update_agent`** — `{ agentId, name?, labels?, settings? }`. Use `settings` for known, supported runtime changes on an existing agent: `modeId`, model ID (`model`), `thinkingOptionId`, or provider-specific `features`. For example, `settings: { features: { "fast_mode": true } }` enables fast mode when supported by that agent's Codex configuration.

**`set_agent_mode`** — `{ agentId, modeId }`. Use a mode ID supported by that agent's provider.

**`cancel_agent`** — `{ agentId }`. Stop the current turn without closing the agent.

**`kill_agent`** — `{ agentId }`. Close the runtime but keep the agent and its history for later resumption.

**`archive_agent`** — `{ agentId }`. Interrupt the agent if running and remove it from the active list.

## Permissions

Use `list_pending_permissions` to find pending requests on the calling daemon. Use `respond_to_permission` with the `agentId`, `requestId`, and authorized `response` for that exact request. A remote permission notice requires action on the destination; these tools cannot respond there.

## Observing remote sessions

`list_remote_agents` also accepts `statuses`, `sinceHours`, `includeArchived`, and `includeBackground`. Use `get_remote_agent_status` for current lifecycle, error, or permission status; use `get_remote_agent_activity` for retained timeline entries. For older activity pages, keep the same `serverId` and `agentId` and follow `nextCursor`. See the [MCP reference](https://paseo.sh/docs/mcp#reading-activity-and-details) for reading full fields or exact entries.

## Heartbeats and schedules

Use `create_heartbeat` only for this conversation. It delivers the supplied `prompt` on a `cron` cadence and never starts a new agent. For example, to check CI every ten minutes for up to two hours:

```json
{"name":"ci-watch","cron":"*/10 * * * *","prompt":"Check the release CI run and report failures or completion. Delete this heartbeat when the run ends.","expiresIn":"2h"}
```

Pass the returned `id` to `delete_heartbeat` to stop the recurrence. To replace a named, non-completed heartbeat, call `create_heartbeat` again with the same name and the desired settings. To change an unnamed one, delete it first. You can only delete heartbeats that belong to this conversation.

To start a fresh agent each time, the user can set up a new-agent schedule in the app, the CLI, or owner MCP. The injected tools do not create or manage those schedules; do not use a heartbeat as a substitute.

## CLI semantics

Use CLI examples when helping a human manage their sessions and automation. They are not an agent's fallback for local delegation:

```bash
psess run --cwd /absolute/path/to/repository --provider codex/gpt-5.4 "<prompt>"
psess send <agent-id> "<follow-up>"
psess ls
psess schedule create --cron "*/15 * * * *" --cwd /absolute/path/to/repository \
  --provider codex/gpt-5.4 "Check CI and summarize its status"
```

Discover with `psess --help` and `psess <cmd> --help`.

For product questions, setup, logs, version problems, or troubleshooting, use the **psess-help** skill.
