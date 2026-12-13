> Passession is a fork of [the upstream project](https://github.com/getpaseo/paseo).

# Passession

Passession is a native environment for running and reviewing coding-agent work. The client is native Rust (Makepad) on **Linux, macOS, Windows, Android, and iOS**. The daemon and `psess` CLI are Rust. Desktop clients can manage a local daemon; Android and iOS connect to a daemon on another machine.

This checkout is version **0.13.68**. See [release requirements](docs/release.md) for native artifacts, signing and distribution.

## Work across hosts

The sidebar is **host → directory → session**. Every host has its own expandable row, including a single configured host. Directories remain separate, including empty directories; sessions are ordered by recent activity. Host and directory rows collapse independently, directory collapse is persisted, and identical paths on different hosts remain distinct.

Search matches hosts, directory names and paths, session titles, and providers. Matching ancestors expand without replacing saved collapse preferences. A directory's plus action creates a session in that checkout on that host. Add Project includes a host-side folder browser: a remote host's path is never selected with a local OS file dialog.

Sessions run in existing local directories on the selected host. There is no separate Workspace product surface or managed Git worktree lifecycle. Existing external worktrees remain usable as directories; PSESS does not delete or migrate them. Session IDs, history, files, configuration, and internal ownership records remain in place. Closing a chat tab does not archive the session.

## Session tools

Open **Work inbox** to see requests, errors, and recent updates across hosts. **While you were away** uses saved events, not a model. Mark only the displayed updates as seen, or open a project briefing to prepare an editable AI summary request. Use **Ctrl+K** (**Cmd+K** on macOS) to search for sessions, models, files, commands, and settings.

Open a project session on an updated host. Use the session menu to jump directly to **Project dashboard** or **Mission board**, or search for a tool with **Ctrl+K** / **Cmd+K**. Switch between the dashboard and board with their shortcuts; Back returns to your previous view. **Session tools** groups the rest:

- **Project dashboard** shows the selected checkout, CI, work needing attention, and reported usage. **Session tree** links forks, handoffs, and workers. **Context and time breakdown** distinguishes measured usage from estimates.
- **Models, tools and memory** includes execution profiles for OMP 19.5+, skills, team routing, and approved notes. Choose a project profile for new sessions, or explicitly select a model and effort to override its defaults. Check the active account's quota before applying a team recommendation. Approve reusable notes only at the intended scope: session, project or host.
- **Mission board** runs independent tasks in parallel up to the selected limit. For OMP, list exact project-relative file paths, one per line, or leave the list blank for read-only work. Codex and Claude treat paths as guidance. Tool restrictions are not an OS sandbox. Review a completed task before starting its dependents. After an interruption, check the linked worker before retrying; existing changes are not rolled back.
- **Tasks and automation** also offers comparisons, cross-review, goals and templates. A USD limit checks reported costs **between** sessions, including retries. With a limit, comparisons run sequentially and missing cost information stops further launches. This is not a billing cap. GitHub events can create tasks to review. External alerts require opt-in and a host-side destination.
- **Results, changes and releases** provides file previews and downloads, change attribution, and GitHub Actions. Attribution only covers retained evidence, not every external edit. GitHub operations require an authenticated `gh` on the host. Review the exact commit, push, or publication operation before confirming.

On mobile, use **Share** from another app, choose Passession, then select a destination. Review the unsent draft and any attachments before sending. See [OMP session recovery](docs/custom-providers.md) if a host cannot reopen a saved conversation.

### From a conversation to verified changes

Use a direct owner connection to an updated host. The tools below are hidden on older hosts. OMP 19.5+ is the primary provider. Model availability and reported usage depend on the selected account.

1. In **OMP settings and project rules**, preview edits to the host’s `config.yml`, keep a backup, and set the project’s instructions, concurrency, final commands and repair limit. Repeated instructions are suggestions until you save them. **Model usage and fallback** compares observed outcomes, time, retries and reported costs. Confirm any proposed switch.
2. In **Mission board**, turn a conversation into a draft. Check the model, exact files and dependencies for every card before adding it. Edit pending work without replacing a running worker. Pause new starts or stop a particular attempt. **Live workers, context and side questions** links parent sessions, workers and background jobs. Ask a separate read-only question without steering the current turn, or review context use before compacting or handing off.
3. Use **Impact, review and diagnostics** to inspect references and related tests, or turn a selected error into a task draft. **Test explorer** discovers supported test runners, keeps results and can rerun failed tests. **Worker changes and partial commits** replays retained evidence and compares captured files. Review a proposed patch before applying it, restore selected blocks, or commit selected changes separately. Capture requires a supported Git checkout; overlapping or stale edits need manual review.
4. In **Final checks across hosts**, review the actual shell commands. Plan notes are never executed. Checks wait for queued work, active turns and background jobs; resolve unfinished cards first. Automatic repair is off until you choose a limit and exact files. A failed check can send a log excerpt to the selected OMP model and rerun the approved commands after each repair. Review the commands and checkout as trusted code: they run with the host account’s permissions. For distributed runs, select one project directory on each connected host. Each host checks the same clean commit before and after its commands. Sync the code yourself; distributed checks do not repair files. A lost connection is not a cancellation or proof of success.

**Semantic search and knowledge graph** links local conversation evidence, approved notes and code. Use **Scheduled maintenance** for opt-in checks and editable repair drafts, or choose a two-model debate to compare proposals, objections and a synthesis. These do not publish changes.

On mobile, open a session notification or **Mobile command center and device handoff** to review work and act on it. Share a draft and code position with another device connected to the same host; transfers expire after 15 minutes. Open a healthy registered HTTPS service in the external browser. **Physical device QA** uses the host’s Android tools or Xcode on macOS to inspect builds, confirm actions and record results and screenshots.

### When requirements change

Open **Work home** from a project session to pin tools, arrange sections, save session filters and jump to work that needs attention. These tools require an updated host and a direct owner connection.

- On **Mission board**, choose **Revise from latest request** to ask OMP for a comparison. Inspect what stays, changes, stops or starts later. Only applying the proposal changes the board. Returning a set-aside task puts it on hold, not back in the queue. **Simulate mission** compares schedules, file conflicts and available time, token and cost estimates. It does not start workers or reserve capacity.
- Review **File access requests** before letting an OMP worker continue with more files. Approval starts a new restricted attempt, not a permission change in the running session. Use **Partial reruns and checkpoints** to inspect affected dependents and rerun only ready work. Neither action restores files; check existing edits first.
- **Code intelligence · LSP** uses an installed language server and a temporary copy of supported sources. Confirm only for trusted projects. Check which files and server capabilities were available. **Tests for changes** suggests tests from local dependencies. Review its omissions and exact commands; run broader tests when coverage is unclear.
- In **Requirement evidence**, link a requirement to implementation files and passing **Test explorer** results for the current source snapshot. A passing command alone does not prove the requirement. Use **Trace a regression** to compare with a known-good revision without checking out old code. Ranked commits and changed blocks are clues, not a verdict.
- **Visual regression** compares project PNGs or retained device captures. Original captures stay on the host; the requesting owner receives scaled previews. Check the heatmap and inspect possible clipping and overlap on the actual device.

## Native application scope

- Agent chat, permissions, provider/model selection, profiles, session import, and history.
- Markdown rendering, file browsing and source editing, and summary-first Git diffs with patch bodies loaded on demand.
- Interactive terminals: start a **Terminal** session on any host, from desktop or mobile. Every shell, explicitly started project script and service runs in a daemon-owned PTY; scripts show **read-only logs**. Terminal emulation is Ghostty's VT engine on both sides.
- Schedules, MCP tools and servers, connected hosts, and remote directory selection.
- Native desktop integration and local-daemon lifecycle, with remote-only mobile clients.
- Generic effect-sound playback; no speech recognition, voice conversation or TTS.

There is **no Electron or Chromium runtime, embedded browser, browser automation, or executable React UI-plugin compatibility**. External links open outside the app. The same Rust client also runs in a browser as WebAssembly when a daemon enables its web UI (Host settings → **Enable web UI**, off by default); see [architecture](docs/architecture.md#browser-client). The unused website has been removed; documentation remains in this repository. PSESS's runtime, SDKs and build tools do not require Node or TypeScript. Agent CLIs are external programs and may have their own runtime requirements.

Built-in provider and usage integrations execute in Rust. Backend plugins use native executables and the Rust `psess-plugin` SDK; existing JavaScript/TypeScript plugins must be ported to that contract. See [plugins](docs/plugins.md).

## Build and run from this checkout

Install Rust/Cargo, Zig 0.15.2 (it builds the Ghostty terminal library) and the native toolchain for your target. See [development](docs/development.md) for prerequisites and isolated development state.

```sh
cargo fetch --locked
cargo xtask build-daemon
cargo xtask dev app
```

For a standalone development daemon and a native client:

```sh
cargo xtask dev daemon
# In another terminal:
cargo xtask dev app
```

Both development commands target the checkout's `.dev/psess-home` and port `6768`; keep the installed daemon's home and port separate. Build and release commands run through the Rust `psess-xtask` crate.

Build a client on a suitable host:

```sh
cargo xtask build-gui linux
cargo xtask build-gui macos
cargo xtask build-gui windows
cargo xtask build-gui android --arch arm64
cargo xtask build-gui ios
```

Desktop builds require their target OS; iOS requires macOS/Xcode. Android/iOS builds contain no daemon. Artifacts and build descriptors are written under `artifacts/native/`. Android uses **Passession**, package `sh.paseo.sessions`; unsigned/debug-signed output is not a store-ready release. See [Android](docs/android.md) and [release](docs/release.md) for signing and packaging.

For a headless host, the native build produces `target/debug/psess` (`psess.exe` on Windows), or the corresponding directory under `CARGO_TARGET_DIR`. Keep its generated runtime assets alongside it:

```sh
./target/debug/psess onboard
./target/debug/psess daemon start
./target/debug/psess daemon status
```

`psess onboard` is explicit setup. Bare `psess` opens CLI chat; it is not an installer or onboarding command. The normal runtime home is `~/.psess`, overridable with `PSESS_HOME` or `--home`; `config.json`, agent history, project/workspace metadata, and connection credentials keep their existing persistence contracts. Use `--host` for a remote daemon and `PSESS_PASSWORD` when required. SSH transport connects to an existing daemon; it does not install one.

**Upgrading to PSESS:** stop the previous daemon and its automatic service before installing the complete desktop package or replacing the standalone runtime. The previous component updater cannot switch executable names. On first start without a home override, PSESS copies `~/.paseo` into an empty `~/.psess` and keeps the original. It never merges two profiles. Do not run both copies of the same server identity. Use `PSESS_HOME` for custom locations and update scripts to invoke `psess`. See [storage and recovery](docs/data-model.md#directory-layout).

The [Docker guide](docs/docker.md) builds a native daemon-only container. It does not serve an app at the HTTP root.

## CLI and SDK

Choose **Use for CLI** on an agent profile in host settings to set the default provider, model, mode, and thinking level. Explicit CLI options take priority. Conflicting provider/model arguments fail before connecting.

```sh
psess
psess --resume <session-id>
psess run --provider codex "review this checkout"
psess ls
psess attach <session-id>
psess send <session-id> "also add tests"
psess import --provider pi <native-session-id>
psess run --host workstation.local:6767 --cwd /workspace --provider codex "review the diff"
```

The Rust `psess-client` SDK lives in `packages/client`. Shared wire types and relay cryptography live in `packages/protocol` (`psess-protocol`); the daemon and the native client use the same crates. The former TypeScript SDK is replaced rather than wrapped.

## Development map

| Area                                                          | Source                                 |
| ------------------------------------------------------------- | -------------------------------------- |
| Daemon, CLI, providers, storage, supervisor, desktop-host IPC | `packages/daemon`                      |
| Five-platform native client                                   | `packages/gui`, `packages/gui-core`    |
| Desktop and mobile OS integration                             | `packages/gui-platform`                |
| Ghostty terminal emulation for daemon and client              | `packages/terminal`                    |
| Packaging resources and installers                            | `packaging`                            |
| Rust client SDK and shared protocol                           | `packages/client`, `packages/protocol` |
| Native plugin SDK                                             | `packages/plugin`                      |
| Rust relay and syntax highlighting                            | `packages/relay`, `packages/highlight` |
| Rust build and release tooling                                | `xtask`                                |

Read [architecture](docs/architecture.md), [development](docs/development.md), [testing](docs/testing.md), and [release](docs/release.md) before changing runtime boundaries.

Linux daemon and desktop-host lifecycle execution is recorded; the native Rust client's own execution evidence is tracked separately. Default CI runs tests in one Linux environment; manually available cross-platform build definitions are not evidence that Windows, macOS, Android, or iOS have been executed in this migration. The current evidence and outstanding checks are recorded in [testing](docs/testing.md).

## License and distribution

PSESS source is Apache-2.0; dependency licenses remain their own. Packaging generates Cargo and bundled-asset attributions. Preserve those notices with the distributed artifacts; they are not a compliance certification or corresponding-source offer. See [release](docs/release.md#distribution-requirements).
