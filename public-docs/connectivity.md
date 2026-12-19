---
title: Connectivity
description: Connect a PSESS client directly to a daemon on your computer or over SSH, a private network, or Tailscale.
nav: Connectivity
order: 4
category: Getting started
---

# Connectivity

The native client connects directly to a Rust daemon on your desktop computer or server. Linux, macOS and Windows clients can use a local daemon or remote hosts. Android and iOS are remote-only clients. Desktop and the CLI can also use SSH.

On the daemon host, use `psess onboard` for explicit setup, then `psess daemon start` and `psess daemon status`. Bare `psess` opens chat. Normal operation uses port `6767`; repository development defaults to `.dev/psess-home` and `6768`. This native migration is unpublished; see [Updates](/docs/updates) for local build availability.

An app's saved connection lets that client reach a daemon. It does not register a peer for
[daemon-to-daemon delegation](/docs/cli#connected-hosts).

- [Direct connection](#direct-connection)
- [SSH](#ssh)
- [Tailscale](#tailscale)

## Direct connection

On the same computer, keep the default `127.0.0.1:6767` listener. The CLI and Rust SDK also support local Unix sockets and Windows named pipes.

To connect another device:

1. On the daemon computer, [set a password](/docs/configuration#password-authentication). Bind `daemon.listen` to the computer's private LAN or VPN address and port, then restart the daemon. Restrict access with the firewall. A phone cannot reach a listener bound only to the computer’s loopback address.
2. In the app, choose **Settings → Add host → Direct connection**. For an ordinary LAN or system VPN, use **Normal**. For an app-owned tailnet connection, follow [Tailscale](#tailscale) below.
3. Enter the daemon's reachable address, port and password. Enable TLS only for a TLS endpoint, such as a trusted reverse proxy forwarding WebSocket upgrades. Select **Connect**.

The CLI accepts `host:port`, `tcp://`, `ws://` and `wss://` endpoints, for example `psess --host wss://daemon.example/ws ls`. A password controls access but does not encrypt traffic. Use SSH, WSS or an encrypted VPN outside a trusted network. Do not expose a plain daemon listener to the internet.

## SSH

SSH transport connects to an existing daemon through your local OpenSSH client. It does not install, start, or configure PSESS on the remote host.

Before connecting:

1. Start the PSESS daemon on the remote host.
2. Confirm `ssh user@host` works with a key or SSH agent. PSESS uses non-interactive SSH and follows your OpenSSH config.

The CLI accepts an SSH URI as its host:

```bash
psess --host ssh://user@host ls -a
```

The daemon is expected at `127.0.0.1:6767` on the remote host. The port in the SSH URL is the SSH server port:

```bash
psess --host ssh://user@host:2222 ls -a
```

Set a different remote daemon port with `daemonPort`:

```bash
psess --host 'ssh://user@host?daemonPort=7777' ls -a
```

Put `--host` before the command. `psess daemon status` observes the default local home; use `psess --host ssh://user@host daemon status` to query a remote daemon. `psess --host ssh://user@host run --cwd /path/on/remote ...` requires a working directory that exists on the remote host.

In PSESS Desktop, open **Settings → Add host → Remote SSH** and enter the same `ssh://` destination, including `:port` or `?daemonPort=` when those differ from the defaults.

If the remote daemon has a password, enter it in **Daemon password**; it is stored with the host and sent on every connection, the same as a direct connection's password. SSH login itself stays key-based — PSESS never prompts for an SSH password.

## Tailscale

The native app can join your tailnet itself using embedded libtailscale. This does **not** enable a phone-wide VPN or change other apps' network access. Normal Passession hosts and external internet connections still work while it is enabled.

Install [Tailscale](https://tailscale.com/download) on the **daemon machine** and sign it into your tailnet. The app's embedded node does not automatically expose a daemon bound only to `127.0.0.1`.

### 1. Find the daemon machine's Tailscale IP

Run this on the daemon machine:

```bash
tailscale ip -4
```

Copy the address it prints. The example below uses `100.101.102.103`.

### 2. Configure the daemon

Open `~/.psess/config.json` and set `daemon.listen` to the Tailscale IP:

```json
{
  "$schema": "https://paseo.sh/schemas/psess.config.v1.json",
  "version": 1,
  "daemon": {
    "listen": "100.101.102.103:6767"
  }
}
```

Keep the other settings already in the file. If it has a `daemon` object, add `listen` inside that object.

Before restarting, [set a daemon password](/docs/configuration#password-authentication).

Restart the daemon:

```bash
psess daemon restart
```

If PSESS Desktop manages the daemon, use **Settings → your host → Daemon server → Restart daemon**.

### 3. Connect the phone app

1. In Passession, open **Settings → Tailscale** and enable **Enable embedded Tailscale**.
2. Select **Log in with browser**, approve the app's node in your Tailscale account, then return and refresh status. Complete device approval in the tailnet admin console if required.
3. Open **Settings → Add host → Direct connection** and select **Embedded Tailscale** under **Connection network**.
4. Enter the daemon's Tailscale IP or MagicDNS name and port `6767`, then enter the daemon password. Use TLS only if that daemon endpoint is configured for it.
5. Connect. Tailnet ACLs and the daemon machine's firewall must permit the app node to reach that port.

Only hosts selected as **Embedded Tailscale** use this app-owned node. Their failures do not silently switch to Normal connections. Other hosts can remain **Normal** and use the ordinary network, including a separately installed system Tailscale app if desired. Embedded mode accepts direct `ws://` and `wss://` endpoints, not SSH or local IPC.

### Account and connection controls

**Settings → Tailscale** shows account, tailnet, device name, IPs and connection errors. **Disconnect** pauses the app's tailnet connections without stopping daemon sessions or forgetting login; **Reconnect** resumes them. **Log out** requests expiry of this app node's key and removes its local identity only after confirmation. Failed logout retains encrypted identity for retry. Removing the device's admin-console entry is a separate operation.

The device hostname is configurable. **Advanced control server** defaults to the official Tailscale service; a custom server requires HTTPS. Log out before changing servers. HTTP is accepted only for literal loopback development fixtures, not ordinary remote services.

Encrypted node state depends on OS secure storage: Linux Secret Service, Apple Keychain, Windows Credential Manager or Android Keystore. Unlock/restore the original store if it reports an error; copying only the encrypted state to another installation is not a portable login backup.

## Troubleshooting

- **SSH authentication failed:** Run `ssh user@host` in a terminal and fix the key, agent, host key, or `~/.ssh/config` entry there. PSESS does not prompt for SSH passwords.
- **SSH connects but PSESS is refused:** Run `psess daemon status` on the remote host. SSH transport does not start the daemon.
- **SSH connects but PSESS reports "Password required":** The remote daemon is password-protected. Remove the SSH connection from the host and add it again, this time entering the daemon password in **Daemon password**.
- **Connection timed out:** Check the app's **Settings → Tailscale** status, the daemon machine's Tailscale connection, and tailnet ACL/firewall access. Confirm that this host is using the intended Normal or Embedded Tailscale mode.
- **Connection refused:** Run `psess daemon status` and confirm the daemon is running on the configured IP and port.
- **Config change has no effect:** Run `psess reload`. `daemon.listen` is a startup setting, so restart when the command reports it.
- **Embedded library missing:** Use a complete native app bundle built by `cargo xtask build-gui`; the standalone Rust GUI executable does not include its adjacent native library.
- **Secure storage unavailable:** Unlock the OS credential store. Linux additionally needs a running Secret Service and session bus. Passession does not fall back to plaintext keys.
- **Unknown embedded host:** Use a peer's Tailscale IP or MagicDNS name. Unrelated public hosts should use Normal mode; enabling Tailscale does not make the entire internet a tailnet route.
