---
title: 连接
description: 在本机或通过 SSH、私有网络或 Tailscale 将 PSESS 客户端直接连接到 daemon。
nav: 连接
---

# 连接 {#connectivity}

原生客户端直接连接桌面电脑或服务器上的 Rust daemon。Linux、macOS、Windows 客户端可使用本地 daemon 或远程主机；Android、iOS 仅作为远程客户端。桌面端和 CLI 还可通过 SSH 隧道连接。

在 daemon 主机使用 `psess onboard` 显式设置，然后运行 `psess daemon start` 和 `psess daemon status`。直接运行 `psess` 打开聊天。普通运行端口为 `6767`；仓库开发默认使用 `.dev/psess-home` 和 `6768`。此次原生迁移尚未发布，本地构建说明见[更新](/docs/updates)。

应用保存的连接用于让客户端访问 daemon，不会为[跨 daemon 委派](/docs/cli#connected-hosts)注册对等连接。

- [直接连接](#direct-connection)
- [SSH](#ssh)
- [Tailscale](#tailscale)

## 直接连接 {#direct-connection}

在同一台电脑上，保留默认监听地址 `127.0.0.1:6767` 即可。CLI 和 Rust SDK 还支持本地 Unix 套接字和 Windows 命名管道。

要从另一台设备连接：

1. 在 daemon 所在的电脑上[设置密码](/docs/configuration#password-authentication)，把 `daemon.listen` 设为该电脑的局域网或 VPN 地址及端口，重启 daemon。用防火墙限制访问。手机无法访问只绑定到电脑回环地址的服务。
2. 在应用中打开 **设置 → 添加主机 → 直接连接**。普通局域网或系统 VPN 选择 **普通**；使用应用内置的网络节点时，见下文 [Tailscale](#tailscale)。
3. 输入 daemon 的可达地址、端口和密码。仅在端点支持 TLS 时（例如通过可信反向代理转发 WebSocket 升级请求）启用 TLS，然后选择 **连接**。

CLI 接受 `host:port`、`tcp://`、`ws://` 和 `wss://` 端点，例如 `psess --host wss://daemon.example/ws ls`。密码只控制访问，不会加密流量。在不可信网络上请使用 SSH、WSS 或加密 VPN。不要将明文监听端口暴露到公网。

## SSH {#ssh}

SSH 传输通过你本地的 OpenSSH 客户端连接到一个已有的 daemon。它不会在远程主机上安装、启动或配置 PSESS。

连接之前：

1. 在远程主机上启动 PSESS daemon。
2. 确认 `ssh user@host` 可以通过密钥或 SSH agent 登录。PSESS 使用非交互式 SSH，并遵循你的 OpenSSH 配置。

CLI 接受 SSH URI 作为主机：

```bash
psess --host ssh://user@host ls -a
```

daemon 应位于远程主机的 `127.0.0.1:6767`。SSH URL 中的端口是 SSH 服务器的端口：

```bash
psess --host ssh://user@host:2222 ls -a
```

用 `daemonPort` 设置不同的远程 daemon 端口：

```bash
psess --host 'ssh://user@host?daemonPort=7777' ls -a
```

请把 `--host` 放在命令之前。`psess daemon status` 查看的是默认的本地 home；要查询远程 daemon，请使用 `psess --host ssh://user@host daemon status`。`psess --host ssh://user@host run --cwd /path/on/remote ...` 需要一个在远程主机上存在的工作目录。

在 PSESS 桌面端中，打开 **设置 → 添加主机 → 远程 SSH**，输入同样的 `ssh://` 目标地址；如果端口与默认值不同，请带上 `:port` 或 `?daemonPort=`。

如果远程 daemon 设置了密码，请在 **守护进程密码** 中输入；它会随主机一起保存，并在每次连接时发送，与直连的密码一样。SSH 登录本身仍然基于密钥，PSESS 从不提示输入 SSH 密码。

## Tailscale {#tailscale}

在 daemon 所在的电脑上安装 [Tailscale](https://tailscale.com/download)，并登录你的 tailnet。手机可使用应用内置的 Tailscale 节点，不会改变系统路由或其他应用的网络连接。

### 1. 找到 daemon 机器的 Tailscale IP {#1-find-the-daemon-machines-tailscale-ip}

在 daemon 机器上运行：

```bash
tailscale ip -4
```

复制它打印出的地址。下面的示例使用 `100.101.102.103`。

### 2. 配置 daemon {#2-configure-the-daemon}

打开 `~/.psess/config.json`，把 `daemon.listen` 设置为 Tailscale IP：

```json
{
  "$schema": "https://paseo.sh/schemas/psess.config.v1.json",
  "version": 1,
  "daemon": {
    "listen": "100.101.102.103:6767"
  }
}
```

保留文件中已有的其他设置。如果文件中已有 `daemon` 对象，请把 `listen` 加到该对象中。

重启前请[设置 daemon 密码](/docs/configuration#password-authentication)。

重启 daemon：

```bash
psess daemon restart
```

如果 daemon 由 PSESS 桌面端管理，请使用 **设置 → 你的主机 → Daemon 服务器 → 重启 Daemon**。

### 3. 连接手机应用 {#3-connect-the-phone-app}

1. 在 **设置 → Tailscale** 启用内置 Tailscale，选择浏览器登录，批准设备并返回应用刷新状态。
2. 打开 **设置 → 添加主机 → 直接连接**，将连接网络设为 **内置 Tailscale**。
3. 输入 daemon 的 Tailscale IP 或 MagicDNS 名称、端口 `6767` 和密码。仅在端点支持 TLS 时启用 TLS，然后选择 **连接**。确保 tailnet 访问规则和主机防火墙允许该节点访问此端口。

内置模式仅用于选定主机的 `ws://` 和 `wss://` 直连，不支持 SSH 或本地 IPC。连接失败时不会退回普通网络。如使用系统安装的 Tailscale，请选择 **普通** 模式。

## 故障排查 {#troubleshooting}

- **SSH 认证失败**：在终端中运行 `ssh user@host`，在那里修复密钥、agent、主机密钥或 `~/.ssh/config` 条目。PSESS 不会提示输入 SSH 密码。
- **SSH 能连上但 PSESS 被拒绝**：在远程主机上运行 `psess daemon status`。SSH 传输不会启动 daemon。
- **SSH 能连上但 PSESS 报告 “Password required”**：远程 daemon 受密码保护。从主机中移除这个 SSH 连接并重新添加，这次在 **守护进程密码** 中输入 daemon 密码。
- **连接超时**：检查两台设备上的 Tailscale 是否都已连接，以及你使用的是否是 daemon 机器的 Tailscale IP。
- **连接被拒绝**：运行 `psess daemon status`，确认 daemon 正在配置的 IP 和端口上运行。
- **配置修改没有生效**：运行 `psess reload`。`daemon.listen` 是启动时生效的设置，所以当命令提示时请重启。
