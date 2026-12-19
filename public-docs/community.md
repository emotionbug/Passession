---
title: Related projects
description: Projects related to PSESS and built by the community.
nav: Related projects
order: 7
category: Getting started
---

# Related projects

These projects are related to PSESS and built by the community.

## Plugins

Install only native backend plugins whose target architecture and PSESS version requirements match your host. The native client does not execute React UI entries. To share a backend extension, follow [Publish a plugin](plugins/publishing.md).
Extensions run unsandboxed; read their listing and source before installing.

## Tools and integrations

| Project                                                                                      | What it does                                                                                                                                        |
| -------------------------------------------------------------------------------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------- |
| [PSESS for VS Code](https://marketplace.visualstudio.com/items?itemName=hinnes.psess-vscode) | Opens a matching project or worktree in VS Code and adds agent chat, file mentions, and editor links. Existing external worktrees are local directories in PSESS; confirm extension compatibility with its maintainer. |
| [VS Code Web plugin](https://github.com/itsjustanks/paseo-plugin-vscode-web)                 | Third-party VS Code tunnel integration. Its former PSESS UI entry is not a supported client plugin; use an external browser/tool workflow instead. |
| [PSESS Icon](https://github.com/gpambrozio/paseo-menubar)                                    | macOS menu-bar integration built around the former workspace UI. Ask its maintainer about session/directory compatibility before using it with current PSESS. |
| [PSESS Cross-Daemon Comms](https://github.com/xpufx/paseo-cross-daemon-comms)                | Lets agents communicate with agents on another PSESS daemon through an MCP server.                                                                  |
| [PSESS Antigravity ACP](https://github.com/tiezbro/paseo-agy-acp)                            | Connects Google Antigravity CLI to PSESS through ACP, with PSESS-specific context, permissions, and concurrency handling.                           |
| [Desvio](https://github.com/cleiter/desvio)                                                  | Rebuilds a personal fork from a set of branches, using an agent to resolve new conflicts and Git rerere to replay known resolutions.                |

## Hosting and infrastructure

| Project                                                                     | What it does                                                                                                                                                                       |
| --------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [PSESS Self-hosted](https://github.com/blockfeed/paseo-selfhosted)          | Third-party deployment of the former web UI/runtime, not a native-cutover container. Build the native daemon-only image from this checkout as described in [Docker](/docs/docker). |
| [Devbox Fleet](https://github.com/omrihaviv/devbox-fleet)                   | Provisions and maintains per-developer GCP devboxes with PSESS, coding agents, and Tailscale access.                                                                               |
| [PSESS Vercel Sandbox](https://github.com/vercel-labs/paseo-vercel-sandbox) | Creates persistent Vercel Sandboxes running a PSESS daemon with Codex, Claude Code, OpenCode, or Pi through Vercel AI Gateway. Use a secured direct endpoint for remote access.           |
