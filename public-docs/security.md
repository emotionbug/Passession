---
title: Security
description: Protect direct daemon connections, authenticate clients and limit access to files and agents.
nav: Security
order: 5
category: Getting started
---

# Security

The daemon manages coding agents on your machine. A connected client can receive source files, agent messages and terminal output. Protect the network path as well as access to the daemon.

## Architecture

The PSESS daemon can run anywhere you want to execute agents: your laptop, a Mac Mini, a VPS, or a Docker container. The daemon listens for connections and manages agent lifecycles.

Native clients connect directly over WebSocket. Desktop and CLI clients can use SSH to reach a remote daemon that listens only on loopback. For mobile access, use a trusted private network such as Tailscale, or a trusted `wss://` endpoint. See [Connectivity](/docs/connectivity).

## Direct connections

The default listener is `127.0.0.1:6767`. Other users and processes on that computer may be able to reach it. A phone cannot reach the computer's loopback address directly.

### Local IPC

The CLI and Rust SDK can connect locally through a Unix socket or Windows named pipe. Restrict access to the intended OS users.

### VPN access

Use a VPN such as [Tailscale](https://tailscale.com) when you want a direct connection outside your local network. The VPN encrypts the traffic and keeps the daemon off the public internet. Bind the daemon to its VPN address, set a PSESS password, then add that address as a direct connection in the client.

### Binding to 0.0.0.0

> **Warning:** Binding to `0.0.0.0` makes the daemon reachable on all network interfaces, including public Wi-Fi and local networks. This can expose your daemon to unauthorized access. If you must bind to all interfaces, ensure you have proper firewall rules and review your `hostnames` configuration.

## DNS rebinding protection

**CORS is not a complete security boundary.** It controls which browser origins can make requests, but does not prevent a malicious website from resolving its domain to your local machine (DNS rebinding).

PSESS uses a host allowlist to validate the `Host` header on incoming requests. Requests with unrecognized hosts are rejected.

Configure via `daemon.hostnames` in `config.json`:

- Default (`[]`): allow `localhost`, `*.localhost`, and all IP addresses
- `['.example.com']`: allow `example.com` and any subdomain, plus defaults
- `true`: allow any host (not recommended)

## Password authentication

Without a password, anyone who can reach the daemon listener can control it. [Set a password](/docs/configuration#password-authentication) before making it reachable from other devices. The daemon stores the password as a bcrypt hash in `config.json`.

WebSocket clients send the password in `hello`. Protected HTTP API calls use `Authorization: Bearer <password>`. Health checks (`GET /api/health`) and CORS preflight requests do not require it. File downloads and agent MCP endpoints use separate capability tokens.

On the daemon machine, local clients can authenticate to the exact endpoint published by the running daemon using its per-run local credential. Protect the daemon home and the client’s saved connection data. A password does not protect the daemon against processes running as the daemon user.

### What password auth does and does not do

- **Does:** Prevents unauthorized clients from controlling your agents, even if they can reach the daemon over the network.
- **Does not:** Encrypt traffic. Use SSH, WSS or an encrypted VPN to protect credentials and session data.

### When to use it

- You want to bind the daemon to a LAN or Tailscale address and restrict who can connect.
- You don't fully trust your local network (shared office, public Wi-Fi with a VPN, etc.).
- You're exposing the daemon via a reverse proxy and want an additional authentication layer.

If a proxy terminates TLS, it can read credentials and session data. Trust the proxy and secure the connection from it to the daemon.

## Docker self-hosting

The native Docker definition runs the Rust daemon, without a bundled web UI or Node runtime. It binds to `0.0.0.0:6767` inside the container. This migration is unpublished; build the local image as described in [Docker](/docs/docker), rather than assuming a published image contains it.

For Docker deployments:

- Set `PSESS_PASSWORD` and publish only to loopback or a trusted private network.
- Use HTTPS/WSS at your reverse proxy outside trusted local connections.
- Set `PSESS_HOSTNAMES` for any DNS names you use to reach the container.
- Keep `/workspace` mounts scoped to repositories the agents should be able to read and write.
- Treat `/home/psess` as sensitive, it can contain daemon state and provider credentials.

The image runs the daemon and launched agents as the non-root `psess` user, but container user isolation is not a substitute for careful mounts. Agents can still access whatever code and credentials you mount into the container.

See [Docker](/docs/docker) for Compose and reverse proxy examples.

## Native desktop trust boundary

The native desktop client does not bundle Electron or Chromium. Chromium sandbox switches and helper-installation instructions do not apply. This does not sandbox agents: providers, script PTYs and **Terminal** shells run with the daemon user's filesystem and credential access. Script tasks show read-only logs; what you type in a **Terminal** tab goes to that shell on the daemon host.

Grant `workspace.write` only to daemon links you trust to run commands with the destination
daemon user's access. Remote terminal operations and one-shot commands are not sandboxed or
held for confirmation. See [MCP terminals](/docs/mcp#terminals).

Built-in integrations run in Rust. Native backend plugins execute trusted code in separate processes with the daemon user's privileges. Process isolation is not a security sandbox; install only plugins you trust. Executable React UI plugins and embedded browser automation are not part of the native product.

## Agent authentication

PSESS wraps agent CLIs (Claude Code, Codex, OpenCode, Muse Code) but does not manage their authentication. Each agent provider handles its own credentials:

- **Claude Code**, authenticates via Anthropic's OAuth flow, stored in `~/.claude/`
- **Codex**, uses your OpenAI API key or OAuth session
- **OpenCode**, configured via provider-specific API keys

Agents run in your user context with their existing credentials. Protect `config.json`, the daemon environment, and backups as sensitive state because they may contain provider credentials.

## Recommendations

- **Keep the daemon private**. Use a trusted VPN for mobile access and restrict the listener and firewall to the clients that need access.
- **Set a password** if you bind to a network address, it prevents unauthorized clients from controlling your agents
- **Never bind to 0.0.0.0 without a password**, without one, any device on your network can connect
- **Scope Docker mounts tightly**, agents can access mounted directories and provider credentials
- **Keep your daemon updated**, security improvements are released regularly
