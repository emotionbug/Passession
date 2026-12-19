---
title: 安全
description: 保护 daemon 直连，验证客户端身份并限制对文件和 Agent 的访问。
nav: 安全
---

# 安全 {#security}

daemon 在你的机器上管理编程 Agent。连接的客户端可以接收源文件、Agent 消息和终端输出。既要控制对 daemon 的访问，也要保护网络传输。

## 架构 {#architecture}

PSESS daemon 可以运行在任何你想运行 Agent 的地方：你的笔记本电脑、Mac Mini、VPS 或 Docker 容器。daemon 监听连接并管理 Agent 的生命周期。

原生客户端通过 WebSocket 直连。桌面端和 CLI 可以通过 SSH 访问只监听回环地址的远程 daemon。移动端可使用 Tailscale 等可信私有网络或可信的 `wss://` 端点。详见[连接方式](/docs/connectivity)。

## 直接连接 {#direct-connections}

默认监听地址是 `127.0.0.1:6767`。本机的其他用户和进程也可能访问该地址。手机不能直接访问电脑的回环地址。

### 本地 IPC {#local-ipc}

CLI 和 Rust SDK 可以通过 Unix 套接字或 Windows 命名管道连接本机 daemon。请限制可访问的操作系统用户。

### 通过 VPN 访问 {#vpn-access}

当你需要在本地网络之外直接连接时，请使用 [Tailscale](https://tailscale.com) 之类的 VPN。VPN 会加密流量，并让 daemon 不暴露在公共互联网上。把 daemon 绑定到它的 VPN 地址，设置 PSESS 密码，然后在客户端中把该地址添加为直接连接。

### 绑定到 0.0.0.0 {#binding-to-0000}

> **警告**：绑定到 `0.0.0.0` 会让 daemon 在所有网络接口上都可被访问，包括公共 Wi-Fi 和本地网络。这可能让你的 daemon 遭到未经授权的访问。如果你必须绑定到所有接口，请确保配置了合适的防火墙规则，并检查你的 `hostnames` 配置。

## DNS 重绑定防护 {#dns-rebinding-protection}

**CORS 并不是完整的安全边界**。它控制哪些浏览器来源可以发起请求，但无法阻止恶意网站把它的域名解析到你的本地机器（DNS 重绑定）。

PSESS 使用主机白名单校验传入请求的 `Host` 请求头。主机无法识别的请求会被拒绝。

通过 `config.json` 中的 `daemon.hostnames` 配置：

- 默认（`[]`）：允许 `localhost`、`*.localhost` 以及所有 IP 地址
- `['.example.com']`：允许 `example.com` 及其任何子域名，外加默认值
- `true`：允许任何主机（不推荐）

## 密码验证 {#password-authentication}

如果没有设置密码，任何能访问 daemon 监听地址的人都可以控制它。允许其他设备连接前请先[设置密码](/docs/configuration#password-authentication)。daemon 将密码以 bcrypt 哈希形式存入 `config.json`。

WebSocket 客户端在 `hello` 中发送密码。受保护的 HTTP API 使用 `Authorization: Bearer <password>`。健康检查（`GET /api/health`）和 CORS 预检无需密码，文件下载和 Agent MCP 端点使用独立的能力令牌。

本机客户端可使用每次运行时生成的本地凭据连接当前 daemon 公布的确切端点。请保护 daemon 主目录和客户端保存的连接数据。密码无法防范以 daemon 用户身份运行的进程。

### 密码验证能做什么、不能做什么 {#what-password-auth-does-and-does-not-do}

- **能**：阻止未经授权的客户端控制你的 Agent，即使它们能通过网络访问 daemon。
- **不能**：加密流量。使用 SSH、WSS 或加密 VPN 保护凭据和会话数据。

### 何时使用 {#when-to-use-it}

- 你想把 daemon 绑定到局域网或 Tailscale 地址，并限制谁可以连接。
- 你不完全信任本地网络（共享办公室、通过 VPN 使用的公共 Wi-Fi 等）。
- 你通过反向代理暴露 daemon，并且想要额外一层身份验证。

终止 TLS 的反向代理可以读取凭据和会话数据。仅使用可信代理，并保护代理与 daemon 之间的连接。

## 用 Docker 自托管 {#docker-self-hosting}

原生 Docker 定义运行 Rust daemon，不包含 Web UI 或 Node 运行时。容器内监听 `0.0.0.0:6767`。此次迁移尚未发布，请按 [Docker](/docs/docker) 构建本地镜像，不要假定已发布镜像包含它。

对于 Docker 部署：

- 设置 `PSESS_PASSWORD`，仅将端口发布到回环地址或可信私有网络。
- 在可信本地连接之外，在反向代理使用 HTTPS/WSS。
- 为你用来访问容器的所有 DNS 名称设置 `PSESS_HOSTNAMES`。
- 让 `/workspace` 挂载只包含 Agent 应该能读写的仓库。
- 把 `/home/psess` 视为敏感目录，它可能包含 daemon 状态和 Provider 凭据。

镜像以非 root 的 `psess` 用户运行 daemon 和它启动的 Agent，但容器用户隔离不能替代谨慎的挂载。Agent 仍然可以访问你挂载到容器中的任何代码和凭据。

Compose 和反向代理的示例见 [Docker](/docs/docker)。

## 原生桌面信任边界 {#native-desktop-trust-boundary}

原生桌面客户端不包含 Electron 或 Chromium，Chromium 沙盒参数及辅助程序安装说明不适用。这并不隔离 Agent：Provider、脚本 PTY 和 **Terminal** shell 拥有 daemon 用户的文件系统与凭据访问权限。脚本显示只读日志；你在 **Terminal** 标签页中输入的内容会发送到 daemon 主机上的该 shell。

只向你信任的 daemon 连接授予 `workspace.write`，因为它能以目标 daemon 用户的权限执行命令。远程终端操作和单次命令不在沙盒内运行，也不会等待确认。详见 [MCP 终端工具](/docs/mcp#terminals)。

内置集成在 Rust 中运行。原生后端插件以 daemon 用户权限在独立进程中执行受信任代码。进程隔离不是安全沙盒，只安装可信插件。原生产品不包含可执行 React UI 插件或内嵌浏览器自动化。

## Agent 身份验证 {#agent-authentication}

PSESS 封装了 Agent CLI（Claude Code、Codex、OpenCode、Muse Code），但不管理它们的身份验证。每个 Agent Provider 自行处理凭据：

- **Claude Code**：通过 Anthropic 的 OAuth 流程验证，保存在 `~/.claude/` 中
- **Codex**：使用你的 OpenAI API 密钥或 OAuth 会话
- **OpenCode**：通过各 Provider 专用的 API 密钥配置

Agent 在你的用户上下文中使用现有凭据运行。`config.json`、daemon 环境和备份可能包含 Provider 凭据，应作为敏感状态保护。

## 建议 {#recommendations}

- **保持 daemon 私有**：移动端使用可信 VPN，通过监听地址和防火墙限制可访问的客户端。
- **设置密码**，如果你绑定到网络地址，它可以阻止未经授权的客户端控制你的 Agent
- **不要在没有密码的情况下绑定到 0.0.0.0**，否则你网络中的任何设备都可以连接
- **严格限定 Docker 挂载范围**，Agent 可以访问挂载的目录和 Provider 凭据
- **保持 daemon 为最新版本**，安全改进会定期发布
