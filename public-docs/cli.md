---
title: CLI reference
description: "PSESS CLI reference: manage projects, sessions, plugins, scripts, schedules, daemons, and permissions from your terminal."
nav: CLI reference
order: 35
category: Orchestration
---

# CLI reference

The Rust PSESS CLI manages agents and daemon operations from your terminal. These instructions target the unpublished 0.13.1 source checkout; build the native runtime as described in [Updates](updates.md), not an old npm CLI package. Keep the executable with its generated adjacent assets.

Bare `psess` opens CLI chat. Use `psess onboard` for explicit setup, `psess daemon start` to start a detached daemon, and `psess daemon status` to see its state. The default home remains `~/.psess`.

> **Agent orchestration:** Local delegation uses the provider's native subagent tools. For an agent working across connected daemons, see the [remote workflow](/docs/orchestration-workflows#work-on-another-machine). The CLI remains available for direct session management and scripting.

## Quick reference

```bash
psess run "fix the tests"            # Start an agent
psess ls                             # List running agents
psess attach <id>                    # Stream agent output
psess send <id> "also fix linting"   # Send follow-up task
psess logs <id>                      # View agent timeline
psess stop <id>                      # Stop an agent
psess usage                          # Show account quotas and balances
```

## Account usage

Show account quotas and balances from the host's usage sources:

```bash
psess usage
psess usage ls --refresh
psess usage ls --agent <agent-id>
psess usage inspect <report-id>
psess usage inspect <report-id> --refresh
```

`psess usage` is equivalent to `psess usage ls`. The summary groups windows and balances by account, with report IDs, source and account labels, status, and fetch timestamps. Missing values appear as `-`; unavailable and failed reports include their reasons.

Copy the full report ID from the list into `inspect` to see reset times, balances and units, plan details, supplied forecasts, and login failures with recovery instructions. Report IDs require exact matches.

`--agent` selects the account quota associated with an agent. It does not measure that agent's token consumption or cost. Use the full agent ID, and do not combine `--agent` with `inspect`.

Queries use the host's five-minute cache when available. Add `--refresh` to bypass it. Use `--host` or `--home` to [select a daemon](#select-one-daemon). Hosts without usage-source support return an update message.

### Usage in scripts

```bash
psess usage ls --json
psess usage inspect <report-id> --json
psess usage ls --quiet
```

List JSON is always an array, including `[]` when no reports are returned. Inspect JSON is one report entry. Each entry includes `id`, `sourceId`, `sourceLabel`, `account`, `fetchedAt`, and a nested `report`. Read `report.status` before accessing its data:

| Status        | Fields                                                                 |
| ------------- | ---------------------------------------------------------------------- |
| `available`   | `windows`, with optional `planLabel`, `balances`, and `details`        |
| `unavailable` | `problem`, describing expired or rejected credentials or missing quota |
| `error`       | `error`, the failure message                                           |

Entries may also include `loginErrors`. Structured output preserves numeric values and optional fields. Standard `--format yaml`, `--no-headers`, and `--no-color` options are supported; `--quiet` prints full report IDs.

A completed query exits with status `0`, including when individual reports are unavailable or failed. Connection or request failures, unsupported hosts, unknown report IDs, and conflicting selectors exit with status `1` and write the error to stderr. Human output says **No usage reports returned** for an empty result; this does not establish whether account discovery succeeded for every source.

## Connected hosts

`--host` selects the daemon whose peer registrations you manage. It does not change the app's
saved connections. Manage a registration by `registrationId`; agents
select the destination by its learned `serverId` through `list_connected_daemons`.

```sh
psess --host localhost:6767 host add 'ssh://deploy@build-box' --label build-box --meta team=infra
psess --host localhost:6767 host ls --json
psess --host localhost:6767 host inspect hst_123
psess --host localhost:6767 host update hst_123 --meta team=tools --remove-meta obsolete
psess --host localhost:6767 host update hst_123 --connection 'ssh://deploy@new-address'
psess --host localhost:6767 host disable hst_123
psess --host localhost:6767 host enable hst_123
psess --host localhost:6767 host rm hst_123
```

`add` accepts `host:port`, `tcp://`, `ws://`, `wss://`, a local socket or pipe, or an SSH URI.
SSH connects to an already running daemon. Add `?password=...` to an SSH URI when that daemon requires a password (`&password=...` after `daemonPort`). Unreachable targets remain saved and retry automatically.
`ls` includes disabled and failed hosts. `inspect` includes safe connection details and recovery guidance.
JSON output never includes connection credentials.

`update --meta` replaces supplied keys; `--remove-meta` removes keys. Replacing a connection retains
the pinned daemon identity. Add `--replace-identity` with `--connection` only after verifying a changed
destination. `rm` removes the saved connection; sessions on that host keep running.

## Provider diagnostics

Ask the daemon to inspect the provider environment it actually uses:

```bash
psess provider diagnostic claude
psess provider diagnostic codex --json
psess --host devbox:6767 provider diagnostic opencode
```

The diagnostic includes the configured command, daemon `PATH` and shell, matching binaries, resolved path, version, model count, and provider status. Use the global `--host` option for a remote daemon. This is the same diagnostic shown under **Settings → your host → Providers → provider → Diagnostic**.

## Running agents

Use `psess run` to start a new agent with a task:

```bash
psess run "implement user authentication"
psess run --provider codex "refactor the API layer"
psess run --no-wait "run the focused test suite"
psess run --output-schema schema.json "name this branch"
psess run --cwd ~/dev/my-app "implement feature X"
psess run --cwd ~/dev/my-app "review the current diff"
psess run --output-schema schema.json "extract release notes"
psess run --output-schema '{"type":"object","properties":{"summary":{"type":"string"}},"required":["summary"]}' "summarize release notes"
```

From a human shell, `psess run` starts a session in the current directory. Use `--cwd <path>` to select another existing directory on the target host. PSESS does not create Git worktrees or check out branches for a run.

When an existing PSESS agent runs the command, PSESS recognizes it through `PSESS_AGENT_ID`. Without an explicit directory, the new agent becomes its subagent in the caller's directory. An explicit `--cwd` changes the working directory without changing parentage.

Use `--output-schema` to return only matching JSON output. You can pass a schema file path or an inline JSON schema object. This mode cannot be used with `--no-wait`.

By default, `psess run` waits for completion. Use `--no-wait` to return immediately while the agent keeps running, the same flag `psess send` takes.

The old `run --background` and `-d` aliases still mean `--no-wait`. They are deprecated, hidden from help, and print a warning to stderr. Use `--no-wait` in scripts.

## Projects

Register the current directory as a project, then list the projects known to the daemon:

```bash
cd ~/dev/my-app
psess project create
psess project ls
```

Use the project ID from `psess project ls` to rename, reset, or delete a project:

```bash
psess project rename <project-id> "My app"
psess project rename <project-id> --reset
psess project delete <project-id>
```

`--reset` restores the name derived from the project directory. Deleting a project removes its registration and archives its active directory-owner records. It does not delete the project directory or Git worktrees.

For a local daemon, `psess project create [path]` defaults to the current directory and resolves relative paths on the CLI machine. When you use the global `--host` option or `PSESS_HOST`, provide a path that the target daemon can access:

```bash
psess --host devbox:6767 project create /srv/repos/api
```

The remote daemon interprets that path on its own machine. See [Sessions and directories](/docs/workspaces) for the host → directory → session navigation model.

## Terminals

These commands control daemon-side PTYs on the host. The app opens interactive shells as **Terminal** tabs and shows script output as read-only logs.

Select a session with `--agent`, or a directory with `--cwd`:

```bash
psess terminal create --agent <agent-id> --name Development
psess terminal ls --cwd ~/dev/my-app --json
psess terminal send-keys <terminal-id> -l "echo ready"
psess terminal send-keys <terminal-id> Enter
psess terminal capture <terminal-id>
psess terminal kill <terminal-id>
```

`--agent <id>` selects the session's directory owner. Without it, creation uses `--cwd` or the current directory. `ls --all` lists every terminal on the host and cannot be combined with agent or directory filters.

Use `--json` for structured output and the global `--host` option to target another daemon. Results retain internal `workspaceId` ownership fields for protocol compatibility; select sessions and directories rather than managing those IDs.

For terminal operations and one-shot commands from a connected daemon, see
[MCP terminal tools](/docs/mcp#terminals).

## Scripts

List, start, and stop scripts configured in the selected directory's `psess.json`:

```bash
psess script ls
psess script start web
psess script stop web
```

Pass `--agent <agent-id>` to select a session's directory owner, or `--cwd <path>` to select another directory. Without either, commands use the current directory. Use the global `--host` option to target another daemon. Standard output options such as `--json` are supported.

The output includes each script's lifecycle and supervised terminal ID. Services also include their assigned port, proxy URL, and health. See [Project scripts and services](/docs/worktrees#scripts-and-services) for `psess.json` configuration.

## Plugins

> **Trust every plugin you add.** Native plugin executables, validation and declared preparation commands run unsandboxed with the daemon user's file, process, network and credential access. Dependencies and future updates are part of the trust decision. There is no JavaScript worker or Node fallback; the native client does not execute plugin UI. Global `--host` targets management at the remote daemon; directory paths must exist there and are not uploaded. `plugin init` creates a project locally.

The 0.13.1 checkout provides a Rust scaffold, not a claim that the SDK has been published. Use Rust 1.100+ and the local SDK path until your chosen native SDK revision is actually available remotely:

```sh
psess plugin init ./plugin --id my-plugin --sdk-path /absolute/path/to/psess/packages/plugin
cargo build --manifest-path ./plugin/Cargo.toml --release --target-dir ./plugin/target
./plugin/target/release/psess-plugin-server --validate ./plugin 0.13.1
psess plugin install ./plugin
psess plugin ls my-plugin
psess plugin update my-plugin --check
psess plugin update my-plugin --yes
psess plugin update --all --check
psess plugin update --all --yes
psess plugin reload my-plugin
psess plugin logs my-plugin
psess plugin disable my-plugin
psess plugin enable my-plugin
psess plugin remove my-plugin
```

On Windows, the scaffold selects `.exe`; invoke `.\plugin\target\release\psess-plugin-server.exe`. The manifest requires `runtime: "native"` and `server: {"executable":"contained/relative/binary","args":[]}`. Rebuild before reloading a directory installation; reload does not compile Rust. Both root `pluginsEnabled` and per-installation enablement must permit execution.

Source syntax below is illustrative; substitute a real trusted repository/package/artifact:

```text
psess plugin add owner/slug
psess plugin install github:owner/repository --ref v1.2.0
psess plugin install git:https://git.example/group/repository.git --ref v1.2.0
psess plugin install github:owner/monorepo --path plugins/review
psess plugin install cargo:psess-review@1.2.0
psess plugin install release:<HTTPS-archive-URL> --version <semver> --sha256 <digest> --format <tar.gz|zip>
```

Bare `owner/slug` is a registry listing, not a directory or GitHub shorthand. Prefix local relative paths with `./` or `../`. Git also accepts a `:<directory>` suffix. Cargo install versions use `@exact-semver`; omitting it selects the latest stable non-yanked release. Release archives require a lowercase 64-character SHA-256 over archive bytes and an explicit version; recognized URL suffixes can supply `--format`. `--path` selects a contained source subdirectory. A registry must provide native records; this checkout does not prove public listings have migrated. npm/legacy JavaScript sources are rejected, not executed.

Ordinary managed updates require `--yes`, and `--check` never applies. Explicit `--version <semver>` selects and authorizes one Cargo target; `--ref <ref>` does so for Git. Release updates use `--url <HTTPS-archive-URL> --version <semver> --sha256 <digest> [--format tar.gz|zip]`, retaining the installed URL origin; there is no implicit latest-release discovery. Explicit selections cannot be combined with `--all`. Proposals bind immutable artifacts; changed proposals fail instead of substituting content. Directory sources are edited/rebuilt/reloaded, not remotely updated.

`psess plugin reload <id>` waits for the daemon's stop/start operation and queues behind other plugin work. Canceling the CLI or losing its connection does not cancel the daemon's operation; another reload queues a new stop/start rather than merely observing the previous one.

`psess plugin ls [id]` reads installed metadata without querying the source. `psess plugin logs <id>` returns a recent daemon-side snapshot, not a live follower. Native stdout is reserved for IPC; authors log via stderr or `Context::log`. Add `--json` for structured log entries, or use `psess --host <target> plugin logs <id>` for another daemon.

Removal deletes the installation's settings; do not use remove/reinstall as a data-preserving migration. Duplicate-ID installation is rejected, and same-ID managed-source replacement is not implemented. The [migration guide](plugins/migration.md) documents an explicit directory-runtime port preserving the existing ID/settings and old receipts. See the [plugin reference](plugins/reference.md) for source, lifecycle, trust and IPC details, and [quickstart](plugins/index.md) for the runnable Rust example.

## Listing agents

```bash
psess ls                    # Non-archived sessions with active directory ownership
psess ls -a                 # Also include archived sessions
psess ls -g                 # Non-archived sessions, including inactive directory ownership
psess ls -a -g --json       # All sessions, including archived, as JSON
psess ls --background       # Also include retained background sessions
```

## Streaming output

Use `psess attach` to stream an agent's output in real-time:

```bash
psess attach abc123   # Attach to agent (Ctrl+C to detach)
```

Agent IDs can be shortened, `abc` works if it's unambiguous.

## Sending messages

Send follow-up tasks to a running or idle agent:

Use the recipient's agent ID from `psess ls`, or [copy it from the agent's tab](/docs/orchestration-workflows#send-a-prompt-to-another-agent).

```bash
psess send <id> "now run the tests"
psess send <id> --image screenshot.png "what's wrong here?"
psess send <id> --no-wait "run this task"
psess send <id> --behavior interrupt "stop and do this instead"
```

Agent-originated sends (`PSESS_AGENT_ID` set) default to steering the running turn. Other sends default to interrupting it. Use `--behavior steer` or `--behavior interrupt` to override the default. Steering uses the same fallback as the client: if steering is unavailable, the running turn is interrupted and replaced.

## Viewing logs

```bash
psess logs <id>                  # Full timeline
psess logs <id> -f               # Follow (streaming)
psess logs <id> --tail 10        # Last 10 entries
psess logs <id> --filter tools   # Only tool calls
```

## Stopping one background job

Use the full session ID and the current task token:

```bash
psess tasks <session-id>
psess stop-task <session-id> <task-token>
```

The list shows running jobs that OMP 19.5+ or Claude Code offers to stop. A token is valid only for that run in that session. Stopping one job does not interrupt the conversation. A stop request is not proof of completion; check **Background jobs** in the app for the reported outcome.

## Waiting for agents

Block until an agent finishes its current task:

```bash
psess wait <id>
psess wait <id> --timeout 60   # 60 second timeout
```

Useful in scripts or when one agent needs to wait for another.

## Schedules

Run an agent on a cron schedule. The CLI also accepts simple cadence presets and compiles them to cron. See [Schedules from the CLI](/docs/schedules-cli) for the full reference.

```bash
psess schedule create --every 30m --cwd ~/dev/my-app "Continue the refactor and leave a note."
psess schedule ls
psess schedule pause <id>
```

## Permissions

Agents may request permission for certain actions. Manage these from the CLI:

```bash
psess permit ls                # List pending requests
psess permit allow <id>        # Allow all pending for agent
psess permit deny <id> --all   # Deny all pending
```

## Agent modes

Change an agent's operational mode (provider-specific):

```bash
psess agent mode <id> --list   # Show available modes
psess agent mode <id> bypass   # Set bypass mode
psess agent mode <id> plan     # Set plan mode
psess agent detach <id>        # Make a subagent top-level
```

Detaching is an explicit lifecycle action, not a creation flag. The agent keeps running; only its relationship to its parent changes.

## Daemon management

Define an instance once, then start its saved configuration:

```bash
psess daemon config set daemon.listen 127.0.0.1:6799 --home ~/psess-test
psess daemon start --home ~/psess-test
psess project ls --home ~/psess-test
psess daemon restart --home ~/psess-test
psess daemon stop --home ~/psess-test
```

`start` runs in the background and reports the actual listening address and supervisor PID. It accepts only home selection and `--timeout <seconds>` (default 600). If waiting times out, the supervisor remains running: use the printed status, log, and stop instructions. A worker that exits before becoming ready makes startup fail.

`psess daemon ensure [--home <directory>] [--runtime <bundled-runtime-directory>] --json`
installs or starts an independent daemon. Use the complete bundled runtime directory
(including adjacent assets) for the first install; after that `--runtime` is unnecessary.
If a daemon already runs for the home, `ensure` leaves it and its supervisor alone. Simultaneous
requests for the same home share one installation. Success reports `state` (`installed`,
`started`, or `running`), `owner`, `pid`, and `listen`, after the daemon publishes its listen
address and local credential. Failure exits nonzero with `{"state":"failed","error":"…"}`.

On Linux, a working systemd user manager starts the daemon through `psess.service`
(or a home-specific unit name if that name is taken). PSESS enables a new unit for
subsequent logins. A recognized existing unit for the same home is reused through an
ExecStart-only drop-in; its original unit file is not replaced. Linux without a
working user manager, macOS, and Windows start a detached daemon without login
autostart. On every platform the daemon keeps running when Passession exits.

When the daemon runs as a systemd user service, each agent, terminal and other
long-running process it starts runs in its own transient scope
(`psess-<program>-<daemon pid>-<n>.scope`, in the service's slice) bound to the
service. Under memory pressure systemd-oomd then kills one scope, usually the
one causing the pressure such as an agent running a large build, instead of the
whole service with the daemon and every agent in it. Stopping the service still
stops every scope.
Without `systemd-run` or a reachable user manager these processes stay in the
service's own cgroup.

The daemon shows a tray icon with its version and listen address in a supported
graphical session. The icon remains after you close Passession and disappears
when the daemon stops. Its menu can reopen Passession or stop the daemon. Stopping
requires a second click to confirm because it can interrupt running agents.
On Linux the icon needs a session D-Bus StatusNotifierWatcher (provided by many
desktop shells or a shell extension); it appears when the watcher becomes
available. Headless, SSH-only, and container sessions do not show an icon.

The tray is enabled by default. Run `psess daemon config set daemon.tray false`
and restart the daemon to turn it off for that home.

`restart` requests a replacement worker from the existing supervisor. It rereads the file and retains the supervisor's original environment and arguments. Success confirms a different ready worker, following a changed address for a home target. It never starts a stopped daemon or refreshes the supervisor binary. A timeout reports whether the request was acknowledged; it does not prove why reconnection failed.

`stop --home` waits for that local supervisor to exit. On POSIX it signals the supervisor without contacting a TCP endpoint. On Windows it uses the ready daemon's shutdown RPC; an unbound instance requires explicit `--force`. `--force` permits forced process-tree cleanup after the graceful timeout (default 15 seconds). `stop --host` only reports **shutdown requested**; remote process exit is not verified. A service manager may start another instance after the captured supervisor exits.

`status` separates local supervisor state, its published endpoint, the configured address, and RPC reachability. A stopped home is never probed at its configured address. An unbound live supervisor is **not ready**. If an authenticated local connection remains open but status details time out, the result stays `reachable` with a note explaining the unavailable details. Worker and provider fields are omitted. An explicit `--host` query still fails when its status request fails.

`reload` validates the file, applies runtime-safe changes, and reports `appliedPaths`, `restartRequiredPaths`, and `overrideControlledPaths`. It never implicitly restarts. Use `--json` or `--format yaml` for structured results. An older host lacking the capability reports that it needs an update.

The root aliases `start`, `status`, `restart`, and `reload` use the same commands as `daemon`. Root `run` and `stop` remain agent operations.

### Durable updates

```bash
psess daemon update --home ~/psess-test --from /path/to/complete-runtime \
  --resume-agent <agent-id> --continuation-file continuation.txt
psess daemon update status <operation-id> --home ~/psess-test --json
psess daemon update wait <operation-id> --home ~/psess-test
```

`update` returns an `operationId` once the operation is durably admitted and handed to an executor outside the daemon; the replacement continues if this command, its connection, or the calling agent ends. Pass `--operation-id <uuid>` to fix the identity before submitting: repeating the same ID and input returns the existing operation, while the same ID with a different target or continuation is rejected. Without `--from` it installs the latest official release. `--from` takes a complete prepared runtime from this computer (not a bare executable); a local build may keep the same version number with a different digest and is never labeled an official release.

Official updates reuse release verification from the daemon's private cache for the selected home when the published inventory is unchanged. Stable releases normally use GitHub's direct download endpoint; beta releases still require the releases API for discovery.

`--resume-agent` and `--continuation-file` name one existing agent and the message it receives after the update commits. The file is read before submission, so later changes to it have no effect. `--idle-timeout <duration>` (default `5m`) bounds the wait for other running turns; when it expires the current daemon stays and the operation ends busy. `--force-running` interrupts those turns instead. While the update drains the daemon, new messages and agent creation are refused; stopping agents, closing items, and answering permissions still work. Connected apps that support it show a maintenance notice for that period.

`status` reads the operation record (`native-update-operation.json` in the home) and works while the daemon is down. A record left by the previous updater (`native-update.json`) is ignored. `wait` only observes; interrupting it never cancels the update. The `phase` `committed`, `rolled_back` or `failed` is the update result and `wait` exits 0 only for `committed`. `continuation.state` (`pending`, `accepted`, `not_delivered`, `unknown`, `failed`) is reported separately: an unconfirmed resume does not undo a committed update, and a later `status` can show an `unknown` resume as `accepted` once its message receipt proves delivery, without sending it again.

`--from` and `--continuation-file` require a local `--home`. With `--host`, `update` installs only an official release through a daemon that advertises `durableDaemonUpdates`, and `status`/`wait` query it remotely; a lost acknowledgement is retried with the same operation ID.

Windows daemons through 0.13.30 can fail before their first managed update commits.
Older versions can report `Cannot determine free space for the installation store`
or access denied while preserving the old runtime. Version 0.13.30 fixes those
failures but can still time out during startup or rollback when a descendant retains
the launcher's stderr pipe. Use a complete runtime containing the subsequent
launcher-completion fix; 0.13.30 is not sufficient for this recovery.
A phone request still uses the running daemon's old update code. Unpack the complete
fixed Windows daemon runtime and run **that runtime's CLI** from an independently
opened PowerShell window, under the same Windows account and with the existing
daemon home. Replace the example paths:

```powershell
& 'C:\path\to\fixed-runtime\psess.exe' daemon update `
  --home 'C:\path\to\existing-home' --from 'C:\path\to\fixed-runtime'
```

An agent-launched shell can report `Cannot launch the update executor outside the
daemon job`: its Windows Job deliberately prevents child processes from escaping.
Use a separately opened shell instead of weakening that process boundary. Do not
overwrite the running executable or delete the operation journal. Wait for the
operation to report `committed`; later phone updates then use the fixed daemon.

To prepare an existing local build without claiming official release provenance:

```bash
cargo xtask build-daemon --release
cargo xtask stage-runtime /absolute/path/to/runtime --profile release --kind standalone-local
```

The runtime contains the executable, its libraries, skills, notices and matching build
provenance. Admission pins the input bytes; changing a directory or archive after admission
requires a new operation ID. Symlinked inputs, incomplete packages and insufficient space
are rejected before the running daemon is stopped.

Managed replacement supports a verified systemd user service or a detached daemon.
Installations created by `ensure` are compatible with daemon updates, even if the
initial runtime came from a desktop bundle. Foreground and unrecognized launch
owners are refused. An existing systemd service first adopted by the updater is
switched to the fixed launcher through an ExecStart-only drop-in, preserving its
original configuration. Later updates select immutable runtimes without rewriting the
service path. Updating a standalone runtime that predates drain support requires
explicit `--force-running`.

The fixed launcher, `bin/psess` in the installation store, is also the stable `psess`
command: every user command it receives runs the active runtime's CLI, so put it (or a
symlink to it) on `PATH` and the command follows updates. A link to one runtime directory
breaks once a later update removes that runtime.

The installation store lives outside `PSESS_HOME`, located by `native-installation.json`.
Active/trial runtime selection is separate from the operation journal. If a trial cannot
become ready, the launch owner restores the known-good runtime; a later launcher invocation
also recovers an interrupted, uncommitted activation. Readiness checks the actual supervisor
and worker images, their process identities, the authenticated server identity and the launch
owner—not merely an open port. The replaced runtime is kept only until the update commits;
no backup runtime remains afterwards. Runtime cleanup runs when an update finishes, whether
it committed, failed or rolled back, when the launcher starts with no update in progress, and
when the daemon starts. The daemon waits for a running update to finish first, so the rules of
the version just installed apply even though the executor and launcher were older builds.
It removes replaced runtimes, failed or rolled-back candidates, downloaded staging copies and
executor copies, including those an earlier version kept, and best-effort failures are
reported without undoing the commit. It retains the active and trial runtimes, the candidate,
known-good runtime and staging of an unfinished update, and anything a running process uses.
It does not copy or restore the user's chat/receipt database.

### Foreground deployments and migration

Use environment overrides with the foreground deployment command:

```bash
PSESS_LISTEN=127.0.0.1:6799 psess daemon run --home ~/psess-test
```

It stays attached until the supervisor exits or you cancel, without a readiness timeout. Worker restart retains these launch inputs. Stop and relaunch the deployment to change them. If the home already has a live supervisor, `run` returns `already_running` without owning or launching a foreground process.

Add `--no-tray` to `daemon run` to disable the icon for that launch without
changing the persisted `daemon.tray` setting.

Managed `start` ignores inherited daemon-setting overrides, including `PORT` and `PSESS_LISTEN`. It preserves provider credentials and executable/runtime controls. `start --foreground` is removed; use `daemon run`. Former start/restart configuration flags such as `--port` fail before side effects; use the corresponding persisted setting. `--web-ui` is obsolete and has no native replacement. See [configuration edits](/docs/configuration#apply-changes).

### Select one daemon

Every daemon-connected CLI command accepts global `--home` or `--host`, before or after the command. A home selects a local supervisor's published endpoint; a host selects an explicit endpoint. There is no configured-address or default-port fallback.

| Selectors                                  | Result                                                 |
| ------------------------------------------ | ------------------------------------------------------ |
| `--home`                                   | That local home, overriding both environment selectors |
| `--host`                                   | That endpoint, overriding both environment selectors   |
| Both flags, or conflicting duplicate flags | `TARGET_AMBIGUOUS`                                     |
| Only `PSESS_HOME` or only `PSESS_HOST`     | The corresponding target                               |
| Both environment selectors, without a flag | `TARGET_AMBIGUOUS`                                     |
| Neither                                    | Default local home, `~/.psess`                         |

Local-only `start`, `daemon run`, `config`, `onboard`, and `set-password` reject explicit `--host` and ignore `PSESS_HOST`. Endpoint operations retain TCP, WebSocket, Unix socket, Windows pipe, and SSH transports. A host-side CLI controlling a container needs `--host` or `PSESS_HOST`.

## Connecting to a remote daemon

Use `--host` to connect to a running daemon. For remote access, use SSH from a machine with a working OpenSSH key or agent, `wss://` through a trusted TLS endpoint, or a private VPN such as Tailscale. Set a daemon password before enabling remote access and supply it with `PSESS_PASSWORD` when required. For setup, see [Connectivity](/docs/connectivity).

```bash
psess --host ssh://user@workstation ls
psess --host wss://daemon.example/ws run --cwd /srv/project "fix the failing tests"
```

`host:port`, `tcp://` and `ws://` do not provide encryption by default. Keep plain connections on loopback or a trusted private network. Local clients can also use a Unix socket or Windows named pipe.

You can also set it once via `PSESS_HOST` instead of passing `--host` on every command. An explicit flag overrides the environment variable.

## Multi-agent workflows

For automation from your own shell, launch a full session and keep its ID for follow-ups:

```bash
agent_id=$(psess run --no-wait --quiet --title api-agent "implement the API")
psess wait "$agent_id"
psess logs "$agent_id" --tail 5
```

Simple implement + verify loop:

```bash
# Requires jq
while true; do
  psess run --provider codex "make the tests pass" >/dev/null

  verdict=$(psess run --provider claude --output-schema '{"type":"object","properties":{"criteria_met":{"type":"boolean"}},"required":["criteria_met"],"additionalProperties":false}' "ensure tests all pass")
  if echo "$verdict" | jq -e '.criteria_met == true' >/dev/null; then
    echo "criteria met"
    break
  fi
done
```

To delegate from a running agent instead, use [provider-native subagents or connected-daemon tools](/docs/orchestration).

## Output formats

Most commands support multiple output formats for scripting:

```bash
psess ls --json                # JSON output
psess ls --format yaml         # YAML output
psess ls -q                    # IDs only (quiet)
```

## Global options

- `--host <target>`, select a daemon by `host:port`, `tcp://`, `ws://`, `wss://`, SSH, Unix socket or Windows named pipe. See [Connecting to a remote daemon](#connecting-to-a-remote-daemon).
- `--json`, JSON output
- `-q, --quiet`, minimal output
- `--no-color`, disable colors
