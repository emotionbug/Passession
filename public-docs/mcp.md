---
title: MCP reference
description: Reference for the PSESS tools available to bound agents and owner MCP clients.
nav: MCP reference
order: 34
category: Orchestration
---

# MCP reference

[Enable PSESS tools](/docs/orchestration#get-started) to give a launched session the **agent-bound** catalog. **Owner MCP** is the unbound catalog for a human or an integration acting as the daemon owner. The catalogs differ: bound agents discover models and delegate on connected daemons, and can set heartbeats for themselves. Owner MCP retains local provider and profile discovery and new-agent schedule management.

## Configuration

| Setting                       | Default | Purpose                                            |
| ----------------------------- | ------- | -------------------------------------------------- |
| `daemon.mcp.enabled`          | `true`  | Run the MCP server.                                |
| `daemon.mcp.injectIntoAgents` | `false` | Give agents launched by PSESS access to its tools. |

Depending on the provider, PSESS delivers tools through its native tool interface or MCP. The capabilities are the same. Start a new agent or reload an existing one after changing injection settings.

## Limit PSESS tools by provider

Use provider policies when different agent profiles should receive different PSESS tools. Enable
tool injection globally, then add `paseoTools` to the exact provider IDs you launch:

```json
{
  "$schema": "https://paseo.sh/schemas/psess.config.v1.json",
  "version": 1,
  "daemon": {
    "mcp": {
      "enabled": true,
      "injectIntoAgents": true
    }
  },
  "agents": {
    "providers": {
      "codex-lead": {
        "extends": "codex",
        "label": "Codex Lead"
      },
      "codex-worker": {
        "extends": "codex",
        "label": "Codex Worker",
        "paseoTools": {
          "disabledTools": ["create_remote_agent", "send_remote_agent_prompt", "kill_agent"]
        }
      },
      "codex-isolated": {
        "extends": "codex",
        "label": "Codex Isolated",
        "paseoTools": {
          "enabled": false
        }
      }
    }
  }
}
```

Run `psess reload` after editing `~/.psess/config.json`, then start a new agent or reload an
existing one. A running session keeps the catalog it received at launch.

Omitting `paseoTools` enables the full agent-bound catalog. Set `enabled` to `false` to remove it,
or list exact tool IDs in `disabledTools` to remove selected tools. Custom profiles do not inherit
this policy from `extends`; configure each custom provider ID separately.
For the renamed discovery and remote session tools, an existing exclusion by the old tool ID
still blocks the corresponding new ID; prefer the new IDs in new policies.

The native runtime has no embedded browser automation tools or browser host.

This setting limits the catalog presented to an agent. It is not a security boundary for an agent
that can access the host through a shell.

## Mental model

Use the current provider's native subagent tools for local delegation, when available. The
agent-bound PSESS catalog offers cross-daemon delegation, not local equivalents of those tools.
Remote creation requires a directory that already exists on the destination. Directory selection
does not change parentage. PSESS does not create Git worktrees or prepare branches for sessions.

MCP does not expose an agent-detach tool. Detaching is a manual user action in the app or CLI.

## Tools

### Agents

#### Agent-bound: connected daemons

`list_connected_daemons` returns `{self, hosts}`. For each model or session tool below, use the
destination's `serverId` from `hosts`, never `self.serverId`, a label, or a `registrationId`.

`self.os` identifies the calling daemon's OS; `hosts[].os` identifies each peer daemon's OS
(for example `linux`, `macos`, or `windows`). An offline peer's value is the observation from
its last verified connection, not a live check. A peer that did not report its OS has `os: null`.
Use the selected peer's OS for shell syntax and paths. If unknown, confirm it before choosing
platform-specific syntax; never infer it from the caller.

| Tool                       | Function |
| -------------------------- | -------- |
| `list_remote_models`       | Find selectable models on `serverId`. Copy a returned `models[].providerModel` into `create_remote_agent.provider`. |
| `create_remote_agent`      | Start a managed child with `serverId`, existing destination `cwd`, `provider` in `provider/model` form, `title`, and `initialPrompt`. |
| `send_remote_agent_prompt` | Continue a session with `serverId`, `agentId`, and `prompt`. Does not change parentage. |
| `get_remote_agent_status`  | Read compact lifecycle, error, and permission status for `serverId` and `agentId`; use `detail` for exact snapshot fields. |
| `get_remote_agent_activity` | Read a bounded recent timeline page for `serverId` and `agentId`, with references for exact retained items. |
| `list_remote_agents`       | List recent sessions on `serverId`. Pass `cwd` to filter to a destination directory; no caller-directory default. |

For example, call `list_remote_models` with `{"serverId":"srv_build","query":"gpt-5.4"}`,
replacing `srv_build` with the discovered destination ID. If the response includes
`{"providerModel":"codex/gpt-5.4","label":"GPT-5.4"}`, pass `provider: "codex/gpt-5.4"` on
the same destination. `query` matches model IDs and labels by case-insensitive substring.
Optional `provider` narrows to an exact provider ID, and optional `cwd` selects the catalog
for that directory on the destination. Use `limit` (1–100; default 20) to size a page; follow
`nextCursor` with `cursor` and the same filters until it is `null`. `total` counts ready matches.
If `loading` is true, the available rows are incomplete; retry without `cursor` once discovery
has had time to finish. A changed catalog also requires restarting without `cursor`.
See the [remote workflow](/docs/orchestration-workflows#work-on-another-machine) for the complete launch.

Remote creation and prompting return without waiting for completion. Leave `notifyOnFinish`
at its default `true` to receive notices when the agent finishes, errors, or requests permission.
A permission notice is not completion; the origin daemon's permission tools cannot act on the destination.
Tool injection controls availability; peer credentials and destination RPC permissions control
access. The destination provider applies its own mode and approval rules separately.

#### Owner MCP

`list_hosts` is the host-discovery tool for owner MCP clients. It returns the same `{self, hosts}`
directory, including the OS fields above. Owner MCP's
`create_agent`, `send_agent_prompt`, `get_agent_status`, `get_agent_activity`, and `list_agents`
retain the optional `serverId` (omission selects the calling daemon). `create_agent` requires
`cwd` and `provider/model`, as well as `title` and `initialPrompt`. There is no parent finish
callback; use `get_agent_status` and `get_agent_activity` to check results.

#### Session controls on the calling daemon

These tools take a local `agentId`, not a destination `serverId`. Use an authorized app or CLI
connection to the destination for a remote session. Use `cancel_agent` to stop a turn, `kill_agent`
to close the runtime for later resumption, or `archive_agent` to remove the session from the active list.

For configuration changes with `update_agent`, pass settings as `settings` fields. For example,
`{"agentId":"<local ID>","settings":{"features":{"fast_mode":true}}}` enables fast mode on a
Codex configuration that supports it. Use `set_agent_mode` with `modeId` when only the mode changes.

| Tool             | Function |
| ---------------- | -------- |
| `cancel_agent`   | Abort an agent's current run but keep the agent alive. |
| `archive_agent`  | Soft-delete an agent and remove it from the active list. |
| `kill_agent`     | Close the runtime without deleting its record or history; the agent can be resumed. |
| `update_agent`   | Update an agent name, labels, or runtime settings such as mode/model/thinking/features. |
| `set_agent_mode` | Switch an agent's session mode. |

#### Reading activity and details

The examples below use agent-bound tool names; owner MCP clients use the corresponding
generic names above.

`list_remote_agents` keeps identity, lifecycle, location, labels and attention metadata.
Null fields, short IDs, detailed model/thinking settings and redundant timestamps
are omitted. A non-null `archivedAt` still identifies archived agents. Use
`get_remote_agent_status` detail to recover the complete snapshot when those fields matter.

`get_remote_agent_activity` defaults to eight canonical rows; `limit` accepts 1–20.
Pages run backward, with entries ordered oldest to newest within each page.
Following `nextCursor` never expands a page to include an entire overlapping tool
lifecycle. `view: "failures"` filters each bounded page: an empty `entries` array
does not mean there are no older failures. Continue until `nextCursor` is null.
Coverage describes retained canonical history, not every byte a provider ever emitted.

Activity reads do not load or resume a provider, including closed agents. If no
retained timeline exists, the request fails explicitly instead of preparing one.
Remote hosts must advertise `readOnlyAgentTimeline`; older hosts require an update
for this model-facing observation path.

Reasoning text is omitted from the default page; long fields have explicit previews.
For the exact retained item JSON, call `get_remote_agent_activity` with the page's
`agentId`/`serverId` and
`detail: {epoch: page.coverage.epoch, seqStart: entry.seqStart, seqEnd: entry.seqEnd}`.
The page carries the shared identity and epoch once instead of repeating a full
request on every row. Follow `nextRead` unchanged, concatenate its `chunk` strings,
then decode JSON. Chunks contain at most 4096 UTF-8 bytes; offsets are bytes, not
character positions. Unrelated tail growth does not invalidate older pages or item
details. Changed requested rows, epoch changes and retention loss fail explicitly
rather than mixing incompatible history.

`get_remote_agent_status` shows selected status/error fields, a permission count and at most
three permission previews. Its `detail` reads JSON pointers into the original
snapshot, such as `/pendingPermissions/3` or `/lastError`; an empty path reads the
whole snapshot. Start at offset zero, then use `nextRead` unchanged. A returned
`revision` pins the selected value, so unrelated status changes do not invalidate
a permission/error read. A changed selected value requires a new read; whole-snapshot
reads therefore require a stable snapshot. Truncated previews include their path
and revision. An activity page's `agentStatus.detail` belongs to `get_remote_agent_status`.

Recovery references retain `agentId` and, for remote calls, `serverId`. These compact
defaults affect model-facing tools only; UI/SDK timeline and snapshot contracts
retain their existing contents. “Exact” recovery means the stored canonical item or
the transport's authorized snapshot, not fields discarded by earlier normalization.

#### Batching read-only checks with OMP Eval

Use Eval to combine independent reads and print the fields needed for the current
question instead of returning every intermediate response to the model. This is
explicit task-specific selection, not a server-side lossy summary or an automatic
compaction policy. Keep errors, permission counts and exact-detail references;
follow truncated previews when their omitted content is needed.

For example, after selecting a destination from `list_connected_daemons`, check the lifecycle
and errors of up to three recent sessions in one Eval call. Use that destination's actual
`serverId` in place of `srv_build`. OMP's Eval tool bridge returns structured tool data in `details`:

```python
import asyncio

listed = (await tool.list_remote_agents({"serverId": "srv_build", "limit": 3}))["details"]
requests = [
    {"agentId": agent["id"], "serverId": listed["serverId"]}
    for agent in listed["agents"]
]
responses = await asyncio.gather(
    *(tool.get_remote_agent_status(request) for request in requests)
)
fields = (
    "agentId", "serverId", "status", "lastError", "errorText",
    "requiresAttention", "attentionReason", "pendingPermissions", "detail",
)
print([
    {key: value for key, value in response["details"].items() if key in fields}
    for response in responses
])
```

Give the Eval call a descriptive `title`. The timeline uses that request title;
opening the row shows the request (language, code and options) alongside available
output and errors. Running calls already expose their request. A missing or blank
title leaves the row labelled **Eval**, without using code or output as its title.


### Scripts

Configured `psess.json` scripts are managed in the app or with [`psess script`](/docs/cli#scripts), not through MCP. For a one-off command or multiline script on a connected daemon, use `run_remote_command`.

### Terminals

These tools control daemon-owned terminals. The same five PTY tools work in both catalogs. Omit
`serverId` to work on the calling daemon; for a peer, pass its `serverId` from `list_connected_daemons`
(agent-bound) or `list_hosts` (owner). An unavailable destination never falls back to local execution.
Keep the `serverId` and `terminalId` together when observing or controlling a remote terminal.

| Tool                 | Function |
| -------------------- | -------- |
| `list_terminals`     | Find terminals for a directory. For a remote list, pass an absolute destination `cwd` or `all: true`. |
| `create_terminal`    | Open a persistent interactive shell. For remote creation, pass an existing absolute destination workspace `cwd`. |
| `capture_terminal`   | Read the terminal's output without sending input. |
| `send_terminal_keys` | Send text or a key token (for example, `Enter`) to an interactive terminal. Use `literal: true` to send `keys` as text. |
| `kill_terminal`      | Terminate the terminal and its process. |
| `run_remote_command` | Transfer files to or from a connected daemon, run one shell command without a PTY, or combine those steps. |

Local `cwd` defaults to the calling agent's directory, or to the process directory for owner MCP.
The native app shows interactive shells as **Terminal** tabs and script output as read-only logs.

#### Run one remote command or use an interactive shell

For a one-shot command, call `run_remote_command` once with the whole command or script. Choose
syntax and an existing absolute `cwd` for the selected daemon's `os`. This example uses a Unix
destination and a `git` installation available on its system `PATH`:

```json
{"serverId":"srv_build","cwd":"/srv/checkouts/parser","command":"git status --short","timeoutSeconds":15}
```

`timeoutSeconds` defaults to 30 and accepts 1–120 seconds of execution time. The tool waits for
execution and returns `serverId`, `exitCode` (`null` on timeout or other non-normal exit),
`timedOut`, and the first 64 KiB each of `stdout` and `stderr` (decoded as UTF-8,
replacing invalid bytes), with `stdoutTruncated` and `stderrTruncated` flags. A nonzero exit code
is a command result, not a transport failure. Check the exit outcome and both flags before relying
on the output.

Use POSIX shell syntax on Unix (`/bin/sh`), or Windows PowerShell syntax on Windows. Execution is
non-interactive, with a clean system `PATH` and without the daemon's inherited custom environment
or credentials. It still runs with the daemon user's system access. Use an interactive terminal
for a persistent shell or terminal program, and configured scripts for services. Do not start
background services through `run_remote_command` or submit a bounded job via persistent terminal input
and poll its output.

Remote terminal creation, input, termination, and one-shot commands run on the destination
without confirmation there when the daemon link has `workspace.write`. Remote listing and
capture remain read-only. Never replay a mutation after a lost response or fall back to
local execution when the destination is unavailable.

#### Transfer files with a connected daemon

Use `uploads` to send files and `downloads` to bring them back. Omit `command` to copy files
without starting a shell. For example, this call sends an input, runs a converter on the peer,
then retrieves the result:

```json
{
  "serverId": "srv_build",
  "cwd": "/srv/converter",
  "uploads": [{"localPath": "input.csv", "remotePath": "source.csv"}],
  "command": "./convert source.csv result.bin",
  "downloads": [{"remotePath": "result.bin", "localPath": "result.bin"}]
}
```

- `localPath` is on the calling daemon. Bound agents can use relative or absolute paths inside
  their working directory. Owner MCP requires absolute local paths. `remotePath` must stay
  inside `cwd` on the peer. Use that machine's path syntax for each side.
- Both daemons must support file transfers. Uploads require `workspace.write`; downloads
  require `workspace.read`. Files travel as binary data, not command text or tool output.
- Each list takes 1–16 regular files, up to 1 GiB each. Parent directories must exist. Avoid
  symlinks and `..`. To replace a destination, set `"overwrite": true` on that file.
- Files are copied in list order. A transfer error stops later steps; already completed files
  are not rolled back. Check `completed` on the error before deciding what to retry. A nonzero
  exit or timeout skips downloads (`downloadsSkipped: true`). `timeoutSeconds` applies only
  to the command. Receipts list both paths and the byte count (`size`).

#### Read terminal output

`capture_terminal` remains unfiltered when `query` is omitted, returning the
existing `terminalId`, string `lines` and `totalLines`. Filtering is explicit:
provide a nonempty literal `query` (not a regex). Matching uses Unicode lowercasing,
preserves significant whitespace and can span newline-separated physical rows.
Search and context stay inside the captured `start`/`end` window.

With a query, `contextLines` accepts 0–20 (default 2) on each side and `matchLimit`
accepts 1–100 (default 20). Both require `query`. Limits and `totalMatches` count
matching start rows, not occurrences: repeated matches on one row count once.
Overlapping context is merged; `lines` becomes `{index, text, matched}` rows in
original order with original snapshot indices. Context can include extra matches
beyond the selected start-row limit.

`inspectedRange` gives inclusive snapshot bounds (`null` for an empty capture).
`noMatches: true` means only that this query matched nothing in that window, not
that the terminal contains no errors. `returnedMatches` counts selected start rows;
`truncated: true` means more matching starts remain. Use the inclusive `nextRange`
as `start`/`end` with the same query and omit `scrollback` (`true` overrides `start`).
This is another capture, not stable pagination: scrolling, resizing or resetting
the terminal can shift indices or change content. Omit `query` when you need the
unfiltered window; filtered snapshots are not a complete error audit.

### Schedules and heartbeats

#### Agent-bound: heartbeats

| Tool               | Function |
| ------------------ | -------- |
| `create_heartbeat` | Send a recurring prompt into this conversation. Requires `prompt` and a five-field `cron` expression; optional `name`, `timezone`, `maxRuns`, and `expiresIn` bound or identify the recurrence. |
| `delete_heartbeat` | Stop a heartbeat in this conversation by its returned `id`. |

For example, pass `{"name":"ci-watch","prompt":"Check the release build; stop this heartbeat when it ends.","cron":"*/10 * * * *","expiresIn":"2h"}` to `create_heartbeat`. Keep the returned `id` for `delete_heartbeat`. Reusing the name replaces a non-completed heartbeat in the same conversation. To change an unnamed heartbeat, delete it and create another.

#### Owner MCP: new-agent schedules

Only the owner MCP catalog exposes these tools. Each schedule run launches a fresh agent.
You can also manage [schedules](/docs/schedules) in the app or CLI.

| Tool                | Function |
| ------------------- | -------- |
| `create_schedule`   | Create a cron schedule that starts a new agent for each run.                 |
| `list_schedules`    | List new-agent schedules managed by the daemon.                              |
| `inspect_schedule`  | Inspect a schedule and its run history.                                      |
| `pause_schedule`    | Pause an active schedule.                                                    |
| `resume_schedule`   | Resume a paused schedule.                                                    |
| `update_schedule`   | Change a schedule's cron, prompt, agent settings, limits, or other settings. |
| `schedule_logs`     | Return recent runs and output for a schedule.                                |
| `run_schedule_once` | Start one new-agent schedule run without changing its cron.                  |
| `delete_schedule`   | Delete a new-agent schedule permanently.                                     |

With `create_schedule`, supply `prompt`, `cron`, and `provider` (`provider` or `provider/model`).
Pass an explicit `cwd` for the repository to run in.

`list_schedules` returns compact new-agent schedule rows: `id`, `name`, `status`,
`cadence`, available run/pause/expiry timestamps (`nextRunAt`, `lastRunAt`,
`pausedAt`, `expiresAt`), `maxRuns`, and `target`. Within `target.config`, only
`provider`, `model`, `cwd`, `modeId` and `isolation` are retained. `runCount` counts
recorded runs; `completedRunCount` counts recorded runs no longer marked `running`,
not only successful runs.

Each row includes `detail: {tool: "inspect_schedule", arguments: {id: ...}}`.
Use it for the complete schedule, including prompt, full target configuration and
run history. `inspect_schedule` is unchanged; compact listing does not discard
stored schedule data.

New-agent runs archive their sessions and stop owned terminals when they end by default; files and Git worktrees remain untouched. `create_schedule` and `update_schedule` do not expose **Archive on finish** (`archiveOnFinish`); [change the option in the app](/docs/schedules#keep-run-sessions) to keep subsequent run sessions active.

### Agent profiles

Owner MCP only. The bound catalog cannot look up saved PSESS profiles.

| Tool            | Function                                                                                                                           |
| --------------- | ---------------------------------------------------------------------------------------------------------------------------------- |
| `list_profiles` | Return the host's saved agent profiles, including their notes and launch settings. Returns an empty list when none are configured. |

`list_profiles` describes the calling daemon. Use `notes` to guide your choice of settings.
These notes do not tell you what is available on a connected destination. Provider-native
subagents use their provider's settings, not PSESS profiles.

`create_agent` takes explicit `provider/model`, not a `profile` parameter. Use `list_models` on
the calling daemon to fill in a missing model when launching there. For a connected destination,
verify model and settings there before using them. Apply a matching profile as follows:

| Profile field                   | Launch request field                                                        |
| ------------------------------- | --------------------------------------------------------------------------- |
| `provider` and optional `model` | `provider` as `provider/model`, using the saved or discovered model ID      |
| `modeId`                        | `settings.modeId`                                                           |
| `thinkingOptionId`              | `settings.thinkingOptionId`                                                 |
| `featureValues`                 | `settings.features`                                                         |
| `notes`                         | Selection guidance for the orchestrator; supply the task in `initialPrompt` |

Omit absent optional settings.

### Providers

These local provider tools are available only to owner MCP. Bound agents use `list_remote_models`
for model discovery on a connected daemon.

| Tool               | Function                                                          |
| ------------------ | ----------------------------------------------------------------- |
| `list_providers`   | List configured agent providers, availability, and modes.         |
| `list_models`      | Search and page selectable model IDs/labels; retrieve exact or paged full details. |
| `inspect_provider` | Inspect compact provider capabilities and draft feature settings. |

`list_models` requires `provider`. Its default response contains up to 20 selectable
models as `{id, label}` rows, the matched `total`, and `nextCursor` (`null` at the end).
Use `query` for a case-insensitive substring search of IDs and labels, and `limit`
from 1 to 100. Continue with the returned cursor and identical provider/query
arguments. A changed matching catalog, order or query rejects the cursor; restart
without it. Page size and detail level may change between pages.

Use `modelId` for one exact, case-sensitive selectable model and its full details.
An unavailable or nonselectable ID fails explicitly. Do not combine `modelId` with
`query` or `cursor`. Alternatively, `details: true` returns detailed list pages.
Detailed rows retain all original fields except `thinkingOptions`: a
`thinkingOptionsRef` indexes the response-local `thinkingOptionSets` array instead.
Reconstruct the original row by replacing that reference with
`thinkingOptions: thinkingOptionSets[thinkingOptionsRef]`. Missing, `null`, and empty
options remain distinct; `defaultThinkingOptionId` is unchanged. References belong
only to their own response, not a subsequent page. Raw SDK and native UI model
catalogs are unchanged.

### Permissions

These act on the calling daemon only. Read `agentId` and `requestId` from
`list_pending_permissions`, then pass both to `respond_to_permission` with the explicitly
authorized `response` (for example `{"behavior":"deny"}`). To handle a remote notice, use
an authorized client on the destination instead.

| Tool                       | Function                                          |
| -------------------------- | ------------------------------------------------- |
| `list_pending_permissions` | Return pending permission requests across agents. |
| `respond_to_permission`    | Approve or deny a pending permission request.     |
