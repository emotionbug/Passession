# Glossary

Use product terms consistently across the Rust daemon, Makepad client, CLI and external SDK. The current source map is in [architecture](architecture.md); retired TypeScript server/React client symbols are not native ownership references.

## Hosts and navigation

- **Daemon** — The Rust process that owns agent execution, storage, files, Git, scripts and integrations. Its stable identity is `serverId`; its home defaults to `~/.psess`.
- **Host** — A saved client connection profile for a daemon, possibly with more than one connection method. A daemon-side **connected host** is a separate saved delegation relationship; see [connected hosts](connected-hosts.md).
- **Connection** — A transport/endpoint for a host, not the host's identity. Reconnecting must not create another host or session.
- **Directory** — A path on one host. `(serverId, cwd)` is the relevant identity; equal paths on two hosts remain distinct.
- **Session tree** — The primary sidebar hierarchy **host → directory → session**. Empty directories and a single host still have rows. Search temporarily expands matching ancestors without replacing saved collapse state.
- **Project** — A host-local registered root with stable membership/identity. Repository metadata does not silently rekey or rehome it.
- **Directory owner (`workspaceId`)** — Internal durable identity retained in storage and the wire protocol for session, terminal and script ownership. Workspace is not a product creation, selection or navigation concept.
- **Checkout kind** — Git-derived directory classification (`directory`, `local_checkout`, `worktree`), not a creation option.
- **Worktree** — An existing Git working directory managed outside PSESS. PSESS can use it as a local directory but does not create, restore or delete it.
- **Placement** — A directory owner's stable project relationship and recorded checkout facts.
- **Explorer** — The supporting native Files/Git Log/Commit surface, distinct from the session tree.
- **Pane / tab / sheet** — Presentation containers, not agent or daemon lifetimes. Closing a tab does not archive a session; closing a log view does not stop a service.

## Agents and configuration

- **Agent session** — One managed provider conversation with stable PSESS identity, working directory, configuration and history. “Session” in user copy normally means this; a protocol connection session is an internal transport concept.
- **Provider** — The integration for an external coding-agent tool. Built-in integrations run in Rust; the provider executable has its own installation/authentication requirements.
- **Provider-native ID** — The provider's opaque conversation/session identifier, not a PSESS agent ID. Preserve it for import/resume.
- **Model** — A provider-advertised model choice.
- **Mode / thinking option / feature** — Provider-owned runtime controls. They must match actual advertised capabilities.
- **Agent profile** — A host-owned saved launch configuration. A profile can be selected as the **CLI default**; explicit CLI options override it.
- **Composer** — The native prompt surface, including text, attachments, provider controls and submit/stop actions. A draft is user state, not a submitted provider turn.
- **Permission request** — A provider/daemon authorization decision with explicit identity and response; hiding the requesting view does not grant or deny it.
- **Managed subagent** — A full PSESS agent related to a parent.
- **Provider subagent** — A provider-owned child execution observed through its own descriptor/timeline, not an independent managed PSESS agent.
- **Archive** — A daemon-owned durable lifecycle mutation, distinct from closing a view. See [agent lifecycle](agent-lifecycle.md).

## Files, scripts and automation

- **Markdown preview** — Native rendering of source Markdown; no embedded browser or executable HTML/React client runtime.
- **Source editor** — Native editing of a host-side file, with draft/revision/save ownership. A remote file is not a local-client path.
- **Summary-first diff** — Load file-tree/statistics first, then individual patch bodies on demand.
- **PTY** — Daemon-owned pseudo-terminal behind every terminal and script process. Clients never own one.
- **Terminal** — An interactive shell PTY opened from New Session → Launch → Terminal and shown as a terminal tab. Clients send it input; the focused client sets its size.
- **Script logs** — Read-only output/replay of script execution, with real running/completed/failed state.
- **Project script** — A named `psess.json` command. A **service** is the long-running kind; not every script is a service.
- **Schedule** — A durable trigger/cadence for sending work or creating an agent. **Heartbeat** is a recurring prompt associated with an existing agent's lifecycle.
- **MCP** — Model Context Protocol client/server integration and tools; not embedded browser automation.
- **Forge** — A Git hosting service. **Change request** is the neutral term; display PR or MR according to the actual service.
- **Usage source / report** — Account-scoped provider usage data. Missing data is not a fabricated zero balance.

## Runtime and distribution

- **Native client** — Rust/Makepad on Linux, macOS, Windows, Android and iOS. Android/iOS connect remotely and do not ship a daemon.
- **Native CLI** — The Rust `psess` executable. Bare `psess` opens chat; `psess onboard` is explicit setup; `psess daemon ensure` installs or starts an independent managed daemon.
- **Backend extension** — Optional trusted native executable using bounded JSONL IPC and the Rust `psess-plugin` SDK. Legacy JavaScript plugins require porting; executable React UI plugins are excluded.
- **SDK** — The Rust `psess-client` library, with shared wire types and encrypted connection support in `psess-protocol`.
- **Build tooling** — Rust/Cargo, `cargo xtask` and target platform toolchains used to produce artifacts. Node/npm and Flutter/Dart are not PSESS build prerequisites.
- **Release identity** — Validated source/version/channel/repository provenance, not merely an optimized compilation.
- **Attributions** — Dependency notices generated by packaging. They are not a compliance certificate or a corresponding-source offer; see [release](release.md#distribution-requirements).

There is no Electron/Chromium, embedded browser or browser automation. The **web UI** is the native client compiled to WebAssembly and served by a daemon that enables it; see [architecture](architecture.md#browser-client). The unused website is removed. External agent programs retain their own runtime requirements.
