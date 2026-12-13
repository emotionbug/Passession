---
title: 配置
description: 配置托管实例和前台部署。
nav: 配置
---

# 配置 {#configuration}

托管实例从主目录的 `config.json` 和默认值加载配置。前台部署可以用环境变量覆盖这个文件。

## 配置存放在哪里 {#where-config-lives}

PSESS 默认使用 `~/.psess` 作为主目录。配置文件是：

```bash
~/.psess/config.json
```

你可以通过设置 `PSESS_HOME` 或在 CLI 命令上使用 `--home` 来更改主目录。

## 优先级 {#precedence}

托管的 `start` 和桌面应用先使用默认值，再应用 `config.json`。继承来的 daemon 设置环境变量会从它们的启动环境中移除。

前台的 `psess daemon run`、Docker 和直接由进程管理器启动的方式会在文件之后应用环境变量。已有的旧版进程管理器参数在 worker 重启后保持其优先级。修改部署覆盖项需要停止并重新启动该部署。列表类设置会在各个来源之间追加，包括主机名和 CORS 来源。

## 示例 {#example}

配置监听地址、主机名和 MCP 的最小示例：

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

`daemon.hostnames` 是唯一的主机名字段。旧的 `daemon.allowedHosts` 名称会被忽略，请把其中的条目移到 `daemon.hostnames`。

## 应用更改 {#apply-changes}

通过 CLI 编辑所选的文件：

```bash
psess daemon config get daemon.listen --home ~/psess-test
psess daemon config set daemon.listen 127.0.0.1:6800 --home ~/psess-test
psess daemon config unset daemon.hostnames --home ~/psess-test
```

`get [path]` 报告已配置的值，并把缺失的字段标记为 unset。它不会创建主目录。`set` 会把输入解析为 JSON，否则当作字符串；`--string` 强制作为字面字符串。`--json` 选择输出格式。对于包含点号的动态键，请使用整个对象的 JSON。未知路径和无效值都会被拒绝，不会写入。密码使用 `set-password`。

编辑成功后会保存经过校验的文件，然后在实例可达时重新加载一次。输出会区分已应用的更改、需要重启的项和部署覆盖项。已停止、未绑定或不可达的实例会报告 **saved; not applied**。重新加载失败时会报告 **saved; reload failed** 并以非零状态退出；文件仍然保存。编辑从不会隐式重启。

直接编辑 `config.json` 后，重新加载它：

```bash
psess reload
```

它会应用运行时安全的更改，并列出仍然需要重启的设置。如果它报告了需要重启的路径，请运行：

```bash
psess daemon restart
```

运行时安全的设置包括：中继启用、MCP 设置、主机名、CORS 来源、受信任的代理、Git 进程限制、Agent 和脚本终端配置、Provider 定义、元数据生成、应用基础 URL、Provider 目录超时，以及全局插件开关。删除其中某个设置会应用该字段缺省时的行为；删除某个 Provider 会把它从之后的启动中移除。

当你删除 `daemon.relay.enabled` 时，新的主目录会保持中继关闭。如果 daemon 启动时其配置就已经省略了这个字段，它会为了兼容而保持旧版的中继开启行为。编辑较旧的配置时，请显式设置 `daemon.relay.enabled`。

监听地址、身份验证、中继端点和 TLS、服务代理地址和日志设置需要重启。重新加载会先应用同一文件中的其他有效编辑，再报告这些路径。

部署环境变量仍然具有最终决定权。当启动覆盖项阻止文件设置生效时，重新加载会在 `overrideControlledPaths` 中报告。主机名和 CORS 来源等列表仍会跨来源追加。要让文件值生效，请停止部署并在不带覆盖项的情况下重新启动。

## daemon 无法使用的设置 {#settings-the-daemon-cannot-use}

一个 daemon 不认识或无法接受的设置不会阻止它启动或重新加载。daemon 会在没有该设置的情况下运行，并在 `daemon.log`、`psess reload` 的 `ignoredSettings` 以及应用中重新加载时的 **Ignored** 下列出它和原因：

- 独立的设置（例如 `log.level` 或 `daemon.git.maxProcessConcurrency`）回退到默认值。
- `daemon.agentProfiles`、`daemon.terminalProfiles` 或 `agents.metadataGeneration.providers` 中的条目会从列表中去掉。
- `agents.providers` 下的 Provider 会被关闭，而不是用被该条目替换掉的默认值运行。

文件本身不会被修改。应用或 CLI 下一次保存更改时，会写入 daemon 当前使用的配置，并先把之前的文件复制为旁边的 `config.json.invalid`。

决定谁能访问 daemon 或它加载什么代码的设置绝不会被默认值替换。`version`、`daemon.listen`、`daemon.hostnames`、`daemon.trustedProxies`、`daemon.cors`、`daemon.auth`、`daemon.relay`、`daemon.mcp`、`daemon.web`、`daemon.serviceProxy`、`plugins`、`pluginsEnabled` 或 `pluginRegistries` 中的问题是错误：daemon 不会启动，重新加载也不会更改任何内容。不是有效 JSON 的文件同样如此。

## Agent Provider {#agent-providers}

Agent Provider，包括 PSESS 自带的一等 Provider 和你在 `agents.providers` 下添加的自定义条目，都在单独的页面中介绍。

心智模型见 [Provider](/docs/providers)，PSESS 可以启动的全部 Agent 见[支持的 Provider](/docs/supported-providers)。要让 Claude 指向兼容 Anthropic 的端点（Z.AI、Alibaba/Qwen）、使用多个配置、自定义二进制文件、ACP Agent，以及了解 `additionalModels` 的合并行为，见[自定义 Provider](/docs/custom-providers)。完整的字段参考在 GitHub 上的 [docs/custom-providers.md](https://github.com/emotionbug/Passession/blob/main/docs/custom-providers.md)。

## 已移除的语音设置 {#removed-speech-settings}

不再支持语音识别、语音对话和 TTS。旧的顶层 `providers`、`features.dictation` 和 `features.voiceMode` 设置会被忽略，不影响 `agents.providers` 下的 Agent 配置。

## 原生客户端 {#native-clients}

Rust daemon 提供 API，不提供内置 Web 产品客户端。请使用原生桌面/移动应用或 Rust CLI 连接。移动端只连接远程桌面/服务器 daemon，不在本地运行 daemon。

已移除的 `features.webUi` 和 `daemon.browserTools` 设置会在规范化时丢弃。没有可启用的 Web UI 或内嵌浏览器自动化。交互式 **Terminal** 会话和脚本 PTY 都在 daemon 上运行；脚本输出在客户端中以只读日志显示。

## 日志 {#logging}

daemon 只把一份日志写入文件。前台 daemon 还会把它输出到控制台：

- 级别：`info` 及以上
- 文件：`$PSESS_HOME/daemon.log`
- 文件轮转：单个文件最大 `10m`，除当前文件外保留 `3` 个轮转文件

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

当 `log.console` 没有设置它们时，使用 `log.level` 和 `log.format`。

## 密码验证 {#password-authentication}

你可以要求连接 daemon 时提供密码。设置后，所有 HTTP 和 WebSocket 客户端都必须通过验证。只有 `/api/health` 存活检查端点例外，以便进程管理器和负载均衡器无需凭据即可探测。

设置密码最简单的方式是使用 CLI：

```bash
psess daemon set-password
```

它会提示你输入密码，把 bcrypt 哈希写入 `config.json`，并提示你重启 daemon。身份验证属于启动设置，因此 `psess reload` 也会把它报告为需要重启。

或者设置 `PSESS_PASSWORD` 环境变量（明文，启动时自动哈希）：

```bash
PSESS_PASSWORD=my-secret psess daemon run
```

或者直接把哈希写入 `config.json`：

```json
{
  "daemon": {
    "auth": {
      "password": "$2b$12$..."
    }
  }
}
```

设置密码后，重启 daemon 使更改生效。

### 使用密码连接 {#connecting-with-a-password}

CLI 按以下顺序获取密码：

1. `tcp://` 主机 URI 上的 `password` 查询参数：

   ```bash
   psess --host "tcp://192.168.1.10:6767?password=my-secret" ls
   ```

2. `PSESS_PASSWORD` 环境变量，在主机未携带内嵌密码时作为后备使用（适用于 `localhost:6767`、裸的 `host:port`，或不带 `password=` 查询参数的 `tcp://` 主机）：

   ```bash
   PSESS_PASSWORD=my-secret psess ls
   PSESS_PASSWORD=my-secret psess --host 192.168.1.10:6767 ls
   ```

URI 中的 `password=` 总是优先于环境变量，因此你可以全局设置 `PSESS_PASSWORD`，同时通过在 URI 中写明密码来连接另一个 daemon。

在移动应用中，在直接连接的设置界面输入密码。

## 中继 {#relay}

新的主目录会写入 `daemon.relay.enabled: false`。配对设备时，PSESS 会先询问再启用中继；已有的主目录保留其已保存的值。选择和配置连接方式见[连接方式](/docs/connectivity)，中继的加密模型见[安全](/docs/security)。

在 `config.json` 中设置持久化的值：

```json
{
  "daemon": {
    "relay": {
      "enabled": true
    }
  }
}
```

`PSESS_RELAY_ENABLED=true|false` 会为前台部署覆盖文件中的值。托管的 `start` 使用文件中的值。在通过应用或 `psess daemon pair --relay` 修改中继之前，请结束并重新启动部署以移除它的覆盖项。

## 常用环境变量 {#common-env-vars}

- `PSESS_HOME`，设置 PSESS 主目录
- `PSESS_HOST`，设置 CLI 命令的 daemon 目标
- `PSESS_PASSWORD`，在 daemon 上表示要求的密码（明文，启动时哈希）；在 CLI 上表示主机 URI 未包含密码时用于连接的密码
- `PSESS_LISTEN`，覆盖 `daemon.listen`
- `PSESS_RELAY_ENABLED`，为本次 daemon 启动启用或关闭出站中继
- `PSESS_HOSTNAMES`，覆盖或扩展 `daemon.hostnames`
- `PSESS_TRUSTED_PROXIES`，为 `X-Forwarded-*` 请求头配置受信任的反向代理范围
- `PSESS_LOG_LEVEL`、`PSESS_LOG_FORMAT`，覆盖 `log.level` 和 `log.format`
- `PSESS_LOG_CONSOLE_LEVEL`、`PSESS_LOG_CONSOLE_FORMAT`，覆盖 `log.console.level` 和 `log.console.format`
- `PSESS_LOG_FILE_ROTATE_SIZE`，覆盖 `log.file.rotate.maxSize`
- `PSESS_LOG_FILE_ROTATE_COUNT`，覆盖 `log.file.rotate.maxFiles`
- 外部 Agent CLI 会继承 `OPENAI_API_KEY` 等 Provider 凭据；请按照对应 Provider 的文档配置。

## Schema {#schema}

要在编辑器中获得自动补全和校验，请把 `$schema` 设为：

```
https://paseo.sh/schemas/psess.config.v1.json
```
