---
title: Plugin quickstart
description: Build and manage a trusted native backend extension with Rust.
nav: Quickstart
order: 44
category: Plugins
---

# Plugin quickstart

A PSESS plugin is a **standalone native executable** on the daemon host. The Rust `psess-plugin` SDK supplies bounded newline-JSON IPC, RPC handlers, lifecycle hooks, settings, provider connections, usage sources and the daemon-client bridge. It is not a Rust dynamic library and does not run inside the client.

This guide describes the **0.13.1 source checkout, not a published release**. There is no JavaScript worker, embedded compiler or Node fallback. Existing JavaScript plugins need an [explicit port](migration.md). The native client does not execute plugin screens, React components, panels, themes or timeline renderers; mobile connects remotely and does not host plugins.

## Prepare the daemon host

Use Rust 1.100 or newer (edition 2024) to build source plugins. Git sources also require Git. Prebuilt native plugins need the correct operating system, architecture and runtime libraries, not a Rust compiler merely to execute them. Build the checkout daemon with `cargo xtask build-daemon`; use an isolated development daemon, never an existing production installation for experiments.

Plugins and their preparation commands are **trusted, unsandboxed code**, with the daemon user's file, process, network and credential access. Validation itself runs the executable. Review the source, dependencies, artifacts and updates before installing.

## Create a plugin

Use a local SDK checkout until the desired SDK revision is actually available remotely:

```sh
psess plugin init /absolute/path/to/workspace-plugin --sdk-path /absolute/path/to/psess/packages/plugin
cd /absolute/path/to/workspace-plugin
cargo build --release --target-dir target
./target/release/psess-plugin-server --validate . 0.13.1
```

On Windows the scaffold selects `target/release/psess-plugin-server.exe`; invoke `.\target\release\psess-plugin-server.exe`. When moving a project between operating systems, update `server.executable` accordingly.

The scaffold creates `Cargo.toml`, `src/main.rs`, `paseo-plugin.json`, `README.md`, `OVERVIEW.md` and `.gitignore`. It registers the `greeting.create` RPC: input `{"name":"World"}` returns `{"message":"Hello, World!"}`. It does not download dependencies or compile at creation time. Without `--sdk-path`, its SDK dependency points to the PSESS Git repository; pin a revision containing the required crate before distribution, rather than assuming crates.io publication.

The manifest uses `runtime: "native"`, a contained `server.executable`, and `server.args: []`. The scaffold declares a Cargo preparation command. See the [reference](reference.md) for the complete contract.

## Install and try it

On a selected **test daemon**:

```sh
psess plugin install /absolute/path/to/workspace-plugin
psess plugin ls workspace-plugin
psess plugin logs workspace-plugin
```

The daemon-wide `pluginsEnabled` setting defaults to `true` when omitted; set it to `false` to disable all external plugins. Each installation's enabled flag must also allow execution. Explicit global and per-installation opt-outs are preserved. After changing the root setting in `config.json`, use `psess reload --json`; `psess plugin enable workspace-plugin` changes only that installation. A `running` status means activation succeeded, not that every RPC/provider path works or that an old plugin UI is supported.

For a remote daemon, put `--host <url>` before the management command and use an absolute plugin path **on that host**. The CLI does not upload your local files. `plugin init` creates files locally.

## Run the repository example

From the repository root on Linux/macOS:

```sh
cargo build -p psess-workspace-inspector --target-dir plugin-examples/workspace-inspector/target
./plugin-examples/workspace-inspector/target/debug/psess-workspace-inspector --validate plugin-examples/workspace-inspector 0.13.1
psess plugin install ./plugin-examples/workspace-inspector
psess plugin ls workspace-inspector
psess plugin logs workspace-inspector
```

On Windows, append `.exe` to the example manifest's `server.executable` and invoke `.\plugin-examples\workspace-inspector\target\debug\psess-workspace-inspector.exe` with the same validation arguments.

The [example implementation](../../plugin-examples/workspace-inspector/src/lib.rs) is a real local-file inspector, not an AI service:

- `file.inspect` accepts `{"cwd":"/absolute/workspace","path":"README.md"}` and returns bounded UTF-8 file statistics and a preview. Direct RPC reads are explicitly requested by the caller and do not create a provider permission prompt.
- `lifecycle.counts` reports the current process's observed `agent.created` events.
- `inspection` settings persist `maxBytes` (default 65536, range 1–1048576). The session-open hook adds `PSESS_INSPECT_MAX_BYTES` to launch overrides.
- Select provider `workspace-inspector` and model `local-file`, then send a relative file path or its `inspect` command. Approve or deny the read request. The example rejects traversal, symlinks, oversized and non-UTF-8 files; it is not a sandbox against malicious concurrent filesystem changes.
- Persistence, steering, configuration changes, images and output schemas are not advertised by this example.

## Edit and reload

Rebuild into the path named by the manifest before reloading:

```sh
cargo build --release --target-dir target
psess plugin reload workspace-plugin
psess plugin ls workspace-plugin
psess plugin logs workspace-plugin
```

These commands are for the scaffold directory; use the example's debug build command for `workspace-inspector`. Reload starts a new executable; it does not compile Rust on demand. Register cleanup for owned tasks, processes, subscriptions, files and sockets, and honor cancellation.

## Install and update shared plugins

Directory, Git, Cargo crate, checksum-pinned HTTPS release archive and compatible registry sources are supported. The source and update flags are documented in the [reference](reference.md#plugin-sources); distribution and trust requirements are in [publishing](publishing.md).

```sh
psess plugin update workspace-plugin --check
psess plugin update workspace-plugin --yes
```

Directory sources are edited and reloaded, not remotely updated. Ordinary managed updates require `--yes`; `--check` only previews. No installation, publication or deployment is performed by reading these instructions.
