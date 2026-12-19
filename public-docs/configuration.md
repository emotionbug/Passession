---
title: Configuration
description: Configure managed instances and foreground deployments.
nav: Configuration
order: 40
category: Configuration
---

# Configuration

Managed instances load their configuration from the home’s `config.json` and defaults. Foreground deployments can override that file with environment variables.

## Where config lives

By default, PSESS uses `~/.psess` as its home directory. The configuration file is:

```bash
~/.psess/config.json
```

You can change the home directory by setting `PSESS_HOME` or selecting `--home` on a CLI command.

## Precedence

Managed `start` and Desktop use defaults, then `config.json`. Inherited daemon-setting environment variables are removed from their launches.

Foreground `psess daemon run`, Docker, and direct supervisor launches apply environment variables after the file. Existing legacy supervisor flags retain their precedence across worker restart. Changing deployment overrides requires stopping and relaunching that deployment. Lists append across sources, including hostnames and CORS origins.

## Example

Minimal example that configures listening address, hostnames, and MCP:

```json
{
  "$schema": "https://paseo.sh/schemas/psess.config.v1.json",
  "version": 1,
  "daemon": {
    "listen": "127.0.0.1:6767",
    "hostnames": ["localhost", ".localhost"],
    "mcp": { "enabled": true }
  }
}
```

`daemon.hostnames` is the only hostname field. The old `daemon.allowedHosts` name is ignored; move its entries to `daemon.hostnames`.

## Apply changes

Edit the selected file through the CLI:

```bash
psess daemon config get daemon.listen --home ~/psess-test
psess daemon config set daemon.listen 127.0.0.1:6800 --home ~/psess-test
psess daemon config unset daemon.hostnames --home ~/psess-test
```

`get [path]` reports configured values and labels missing fields unset. It does not create a home. `set` parses JSON, otherwise treats the input as a string; `--string` forces a literal string. `--json` selects output format. Use whole-object JSON for dynamic keys containing dots. Unknown paths and invalid values are rejected without writing. Passwords use `set-password`.

A successful edit saves the validated file, then reloads once if the instance is reachable. Output distinguishes applied changes, restart requirements, and deployment overrides. A stopped/unbound/unreachable instance reports **saved; not applied**. A failed reload reports **saved; reload failed** with a nonzero exit; the file remains saved. Edits never implicitly restart.

After editing `config.json` directly, reload it:

```bash
psess reload
```

The daemon applies runtime-safe changes and lists any settings that still need a restart. If it reports restart-required paths, run:

```bash
psess daemon restart
```

Runtime-safe settings include MCP settings, hostnames, CORS origins, trusted proxies, Git process limits, agent and script terminal profiles, provider definitions, metadata generation, provider catalog timeout, and the global plugin switch. Removing one of these settings applies its omitted-field behavior; removing a provider removes it from future launches.

Listen addresses, authentication, service-proxy addresses, and logging require a restart. Reload applies other valid edits in the same file before reporting those paths.

Deployment environment variables remain authoritative. Reload reports a changed file setting under `overrideControlledPaths` when a launch override prevents it from taking effect. List settings such as hostnames and CORS origins still append across sources. Stop and relaunch the deployment without the override to make the file value authoritative.

## Settings the daemon cannot use

One setting the daemon does not recognize or cannot accept does not stop it from starting or reloading. The daemon runs without that setting and names it, with the reason, in `daemon.log`, in `ignoredSettings` of `psess reload`, and under **Ignored** when you reload from the app:

- A standalone setting, such as `log.level` or `daemon.git.maxProcessConcurrency`, falls back to its default.
- An entry of `daemon.agentProfiles`, `daemon.terminalProfiles`, or `agents.metadataGeneration.providers` is dropped from its list.
- A provider under `agents.providers` is turned off. It is not run with defaults that its entry replaced.

The file itself is not changed. The next change saved by the app or the CLI writes the configuration the daemon is running with, after copying the previous file to `config.json.invalid` next to it.

Settings that decide who can reach the daemon or what code it loads are never replaced by a default. A problem in `version`, `daemon.listen`, `daemon.hostnames`, `daemon.trustedProxies`, `daemon.cors`, `daemon.auth`, `daemon.mcp`, `daemon.web`, `daemon.serviceProxy`, `plugins`, `pluginsEnabled`, or `pluginRegistries` is an error: the daemon does not start, and a reload changes nothing. The same holds for a file that is not valid JSON.

## Agent providers

Agent providers, both the first-class ones PSESS ships with and custom entries you add under `agents.providers`, are documented on their own page.

See [Providers](/docs/providers) for the mental model and [Supported providers](/docs/supported-providers) for the full list of agents PSESS can launch. For pointing Claude at Anthropic-compatible endpoints (Z.AI, Alibaba/Qwen), multiple profiles, custom binaries, ACP agents, and the `additionalModels` merge behavior, see [Custom providers](/docs/custom-providers). The full field reference lives on GitHub at [docs/custom-providers.md](https://github.com/emotionbug/Passession/blob/main/docs/custom-providers.md).

## Removed speech settings

Speech recognition, voice conversations and TTS are no longer supported. Legacy top-level `providers`, `features.dictation` and `features.voiceMode` settings are ignored. This does not affect agent configuration under `agents.providers`.

## Native clients

The Rust daemon serves APIs, not a bundled web product client. Connect with the native desktop/mobile app or the Rust CLI. Mobile clients connect to a remote desktop/server daemon; they do not run one locally.

Retired `features.webUi` and `daemon.browserTools` settings are discarded during normalization. There is no web UI or embedded browser automation to enable. Interactive **Terminal** sessions and script PTYs run on the daemon; script output appears in the client as read-only logs.

## Logging

The daemon writes one log to a file. A foreground daemon also prints it to the console:

- Level: `info` and above
- File: `$PSESS_HOME/daemon.log`
- File rotation: `10m` max file size, `3` rotated files kept alongside the active file

```json
{
  "log": {
    "console": {
      "level": "info",
      "format": "pretty"
    },
    "file": {
      "path": "daemon.log",
      "rotate": {
        "maxSize": "10m",
        "maxFiles": 3
      }
    }
  }
}
```

`log.level` and `log.format` apply when `log.console` does not set them.

## Password authentication

Set a daemon password before enabling [remote connections](/docs/connectivity). This controls access to the daemon API and WebSocket sessions; it does not encrypt traffic. The `/api/health` liveness endpoint remains available without credentials.

On the daemon computer, open **Settings → local host → Daemon server → Direct connections from other devices**. With no local host connected, open **Settings → Local daemon** instead. Leave **Allow connections from other devices** off to listen only on this computer. Turning it on selects all IPv4 interfaces on the existing port; if no password is set, the app asks for one first. **Password** sets or changes the password on its own. A running daemon keeps its previous settings until it restarts: the page shows **Restart to apply** until then. Turning the setting off again keeps the password. On another device, choose **Add host → Direct connection** and enter the address shown under **Address to connect to**, or the daemon computer’s VPN address and port, with the password. Use a trusted network or TLS; the password does not encrypt the connection.

On another device, open **Settings → host → Daemon server** while connected directly as an authenticated owner. You can change the listening IP address and port or replace the password without viewing the old one. Use WSS, SSH or a trusted VPN. Choose an address assigned to the daemon computer, not the phone. A restart applies saved changes and can disconnect the app; update the saved connection address and password before reconnecting. Launch overrides must be changed on the daemon computer. Without an authenticated connection, set the initial password there first.

On a headless host, set the password from an interactive terminal:

```bash
psess daemon set-password
```

`set-password` prompts without echoing your input and writes the bcrypt hash to `config.json`. Authentication is a startup setting; `psess reload` reports that a restart is required.

For direct access from another device, also select a reachable listen address before restarting. For example, `psess daemon config set daemon.listen 192.168.1.10:6767` binds only to that LAN address; substitute the daemon computer’s own address. Use `0.0.0.0:6767` only if you intend to listen on every IPv4 interface.

Alternatively, set the `PSESS_PASSWORD` environment variable (plaintext, hashed automatically at startup):

```bash
PSESS_PASSWORD=my-secret psess daemon run
```

Or write the hash directly in `config.json`:

```json
{
  "daemon": {
    "auth": {
      "password": "$2b$12$..."
    }
  }
}
```

After setting a password, restart the daemon for the change to take effect.

### Connecting with a password

Supply the password through `PSESS_PASSWORD` using a secret manager or a private environment. For example, with that variable already set:

```bash
psess --host ssh://user@workstation ls
psess --host wss://daemon.example/ws ls
```

A `password` query parameter in a supported endpoint URI takes precedence over `PSESS_PASSWORD`. Avoid putting passwords in command lines, shell history or logs. Do not send credentials over untrusted plaintext connections.

In the mobile app, enter the password in the direct connection setup screen.

## Common env vars

- `PSESS_HOME`, set PSESS home directory
- `PSESS_HOST`, set the daemon target for CLI commands
- `PSESS_PASSWORD`, on the daemon, the password to require (plaintext, hashed at startup); on the CLI, the password used to connect when the host URI doesn't include one
- `PSESS_LISTEN`, override `daemon.listen`
- `PSESS_HOSTNAMES`, override/extend `daemon.hostnames`
- `PSESS_TRUSTED_PROXIES`, configure trusted reverse proxy ranges for `X-Forwarded-*` headers
- `PSESS_LOG_LEVEL`, `PSESS_LOG_FORMAT`, override `log.level` and `log.format`
- `PSESS_LOG_CONSOLE_LEVEL`, `PSESS_LOG_CONSOLE_FORMAT`, override `log.console.level` and `log.console.format`
- `PSESS_LOG_FILE_ROTATE_SIZE`, override `log.file.rotate.maxSize`
- `PSESS_LOG_FILE_ROTATE_COUNT`, override `log.file.rotate.maxFiles`
- Provider credentials such as `OPENAI_API_KEY` are inherited by external agent CLIs; configure them according to the provider's documentation.

## Schema

For editor autocomplete/validation, set `$schema` to:

```
https://paseo.sh/schemas/psess.config.v1.json
```
