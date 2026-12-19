---
title: Docker
description: Build and operate the native Rust daemon container with remote native clients.
nav: Docker
order: 6
category: Getting started
---

# Docker

The native container runs the Rust daemon and CLI for servers and development hosts. Connect with a remote native desktop/mobile client or the CLI; it does not serve a web product client or include Node, Electron, Chromium, or embedded browser automation.

This guide describes the 0.13.1 source checkout, not a publication announcement. Published `latest` images are not evidence of this runtime. Build a local image from this checkout:

```bash
docker build -f docker/base/Dockerfile -t psess-native:local .
```

This is a local build, not a signed or verified release artifact.

```bash
docker run -d --name psess \
  -p 127.0.0.1:6767:6767 \
  -e PSESS_PASSWORD=change-me \
  -v "$PWD/psess-home:/home/psess" \
  -v "$PWD:/workspace" \
  psess-native:local
```

Add a direct connection to `127.0.0.1:6767` on the Docker host and enter the configured password. These examples publish only on loopback. To connect from another machine, use SSH, publish on a trusted VPN address, or configure a TLS reverse proxy. Never publish the plain daemon port to the internet.

## What the image includes

The image:

- installs the Rust PSESS daemon and CLI with their adjacent runtime assets
- provides APIs for native clients, without a bundled web UI
- listens on `0.0.0.0:6767` inside the container
- stores daemon state under `/home/psess/.psess`
- runs the daemon and launched agents as the non-root `psess` user

The image does not bundle agent CLIs such as Claude Code, Codex, OpenCode, Copilot, Pi, or Muse Code. Add the agents you use with a small child image.

Host-side CLI commands select the container explicitly, for example `psess project ls --host 127.0.0.1:6767`. Without an endpoint selector the CLI looks for a local home’s supervisor. Container environment settings are deployment overrides; worker restart preserves them. Your container manager owns full supervisor replacement.

## Docker Compose

```yaml
services:
  psess:
    image: psess-native:local
    container_name: psess
    restart: unless-stopped
    ports:
      - "127.0.0.1:6767:6767"
    environment:
      PSESS_PASSWORD: "change-me"
      # PSESS_HOSTNAMES: "psess.example.com,.lan"
    volumes:
      - ./psess-home:/home/psess
      - ./workspace:/workspace
```

Start it:

```bash
docker compose up -d
```

## Install agent CLIs

Use the existing [`docker/Dockerfile.agents.example`](https://github.com/emotionbug/Passession/blob/main/docker/Dockerfile.agents.example) as a starting point, setting its base image to your local native image. Install each provider using its supported distribution and include any runtime it requires. The base runtime has no `node` or `npm`, so an npm-based provider installation requires explicitly adding those tools to your child image first.

Backend plugins use native executables built with the Rust `psess-plugin` SDK for the container's target architecture. Existing JavaScript/TypeScript plugins need porting. PSESS's repository build and plugin runtime do not require Node.

Use the resulting child image in Compose.

Leave the child image user as root. The base entrypoint uses root only for first-run mounted-volume setup, then drops the daemon and launched agents to the non-root `psess` user.

You can authenticate agents either by passing provider environment variables or by running the provider login flow inside the container:

```bash
docker exec -it --user psess psess codex
docker exec -it --user psess psess claude
```

Agent credentials persist in `/home/psess`.

## Volumes

Mount two paths for most deployments:

| Mount         | Purpose                                                                   |
| ------------- | ------------------------------------------------------------------------- |
| `/home/psess` | PSESS state plus agent config and credentials such as `.codex`, `.claude` |
| `/workspace`  | Code that PSESS and launched agents can read and write                    |

On Linux, the built-in `psess` user is uid/gid `1000:1000`. Make mounted directories writable by that user, or run the container with Docker's `--user` / Compose `user:` option.

## Reverse proxy

Forward normal HTTP traffic and WebSocket upgrades to the container.

Caddy:

```caddy
psess.example.com {
  reverse_proxy 127.0.0.1:6767
}
```

Nginx:

```nginx
server {
    listen 443 ssl;
    server_name psess.example.com;

    location / {
        proxy_pass http://127.0.0.1:6767;
        proxy_http_version 1.1;
        proxy_set_header Upgrade $http_upgrade;
        proxy_set_header Connection "upgrade";
        proxy_set_header Host $host;
        proxy_set_header X-Forwarded-Proto $scheme;
    }
}
```

If you reach PSESS by DNS name, allow that host:

```yaml
environment:
  PSESS_HOSTNAMES: "psess.example.com,.lan"
```

IPs and `localhost` are allowed by default.

## Security

Set `PSESS_PASSWORD` for any published port or network-reachable deployment. Use HTTPS/WSS at your reverse proxy outside trusted local connections. The daemon API and WebSocket require password authentication when configured; there is no static product web UI.

Agents can access whatever you mount into `/workspace` and whatever credentials you place in `/home/psess`. Keep those mounts scoped to what the agents should be able to use.

See [Security](/docs/security) for the full daemon trust model.

## Troubleshooting

- **Client cannot connect:** if `PSESS_PASSWORD` is set, add a direct connection with the same password.
- **403 Host not allowed:** set `PSESS_HOSTNAMES` to the DNS names you use.
- **Provider not available:** install that agent CLI in a child image or make sure the binary is on `PATH`.
- **Permission errors in `/workspace`:** make the mounted directory writable by uid/gid `1000:1000`, or run the container as the host uid/gid.
- **Logs:** run `docker logs psess`, or inspect `/home/psess/.psess/daemon.log` inside the container.
