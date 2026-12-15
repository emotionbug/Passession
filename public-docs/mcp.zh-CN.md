---
title: MCP 参考
description: 绑定 Agent 和所有者 MCP 客户端可使用的 PSESS 工具参考。
nav: MCP 参考
---

# MCP 参考 {#mcp-reference}

[启用 PSESS 工具](/docs/orchestration#get-started)，让启动的会话获得**绑定 Agent 的工具目录**。以 daemon 所有者身份操作的用户或集成使用**所有者 MCP** 的未绑定目录。绑定 Agent 可以在已连接的 daemon 上查找模型和委派工作，也可以为自己的对话创建 heartbeat。所有者 MCP 保留本地 Provider 和配置查询，以及新建 Agent 的定时任务管理工具。

## 配置 {#configuration}

| 设置                          | 默认值  | 用途                                     |
| ----------------------------- | ------- | ---------------------------------------- |
| `daemon.mcp.enabled`          | `true`  | 运行 MCP 服务器。                        |
| `daemon.mcp.injectIntoAgents` | `false` | 让 PSESS 启动的 Agent 可以使用它的工具。 |

根据 Provider 的不同，PSESS 通过其原生工具接口或 MCP 提供工具，能力是相同的。修改注入设置后，请启动新的 Agent 或重新加载已有的 Agent。

## 按 Provider 限制 PSESS 工具 {#limit-psess-tools-by-provider}

当不同的 Agent 配置应获得不同的 PSESS 工具时，请使用 Provider 策略。先全局启用工具注入，然后在你启动所用的确切 Provider ID 上添加 `paseoTools`：

```json
{
  "$schema": "https://paseo.sh/schemas/psess.config.v1.json",
  "version": 1,
  "daemon": {
    "mcp": {
      "enabled": true,
      "injectIntoAgents": true
    }
  },
  "agents": {
    "providers": {
      "codex-lead": {
        "extends": "codex",
        "label": "Codex Lead"
      },
      "codex-worker": {
        "extends": "codex",
        "label": "Codex Worker",
        "paseoTools": {
          "disabledTools": ["create_remote_agent", "send_remote_agent_prompt", "kill_agent"]
        }
      },
      "codex-isolated": {
        "extends": "codex",
        "label": "Codex Isolated",
        "paseoTools": {
          "enabled": false
        }
      }
    }
  }
}
```

编辑 `~/.psess/config.json` 后运行 `psess reload`，然后启动新的 Agent 或重新加载已有的 Agent。正在运行的会话保留它启动时得到的工具目录。

省略 `paseoTools` 会启用完整的绑定 Agent 工具目录。把 `enabled` 设为 `false` 会移除整个目录，在 `disabledTools` 中列出确切的工具 ID 则只移除所选的工具。自定义配置不会从 `extends` 继承这一策略；请为每个自定义 Provider ID 分别配置。
更名后的 daemon 发现与远程会话工具仍遵循已有的禁用规则：旧工具 ID 的禁用项也会禁用对应的新工具。新策略请使用新的 ID。

原生运行时没有内嵌浏览器自动化工具或浏览器主机。

这项设置限制的是呈现给 Agent 的工具目录。对于可以通过 shell 访问主机的 Agent，它不是安全边界。

## 心智模型 {#mental-model}

在当前 daemon 上委派工作时，使用当前 Provider 的原生子 Agent 工具（如果支持）。为 Agent 注入的 PSESS 工具提供跨 daemon 委派，不提供这些工具的本地版本。远程创建必须指定目标主机上已有的目录。目录选择不会改变父子关系，PSESS 也不会为会话创建 Git worktree 或准备分支。

MCP 不提供解除 Agent 父子关系的工具。解除关系是用户在应用或 CLI 中手动执行的操作。

## 工具 {#tools}

### Agent {#agents}

#### Agent 使用的工具：已连接的 daemon

`list_connected_daemons` 返回 `{self, hosts}`。以下模型和会话工具都需要显式传入从 `hosts` 中取得的目标 `serverId`；不要使用 `self.serverId`、标签或 `registrationId`。

`self.os` 是发起调用的 daemon 的操作系统标识；`hosts[].os` 是各对等 daemon 的操作系统标识，例如 `linux`、`macos` 或 `windows`。对等端离线时，该值来自上一次通过验证的连接，不代表实时状态。对等端未报告系统时，`os` 为 `null`。请按所选目标的系统选择 shell 语法和路径；系统未知时先确认，不要用调用方的系统来推断。

| 工具                        | 功能 |
| --------------------------- | ---- |
| `list_remote_models`        | 查找 `serverId` 对应的 daemon 上可选的模型。将结果中的 `models[].providerModel` 原样填入 `create_remote_agent` 的 `provider`。 |
| `create_remote_agent`       | 创建受 PSESS 管理的子 Agent，必须提供 `serverId`、目标端已有的 `cwd`、显式的 `provider`（格式为 `provider/model`）、`title` 和 `initialPrompt`。 |
| `send_remote_agent_prompt`  | 用 `serverId`、`agentId` 和 `prompt` 继续现有会话；不会改变父子关系。 |
| `get_remote_agent_status`   | 用 `serverId` 和 `agentId` 查看精简的运行状态、错误和权限请求；用 `detail` 读取原始快照字段。 |
| `get_remote_agent_activity` | 用 `serverId` 和 `agentId` 读取最近的有限时间线条目，以及读取原始保留条目的引用。 |
| `list_remote_agents`        | 列出 `serverId` 对应的 daemon 上的近期会话。可用 `cwd` 按目标端目录筛选，不默认使用调用方的目录。 |

例如，用 `{"serverId":"srv_build","query":"gpt-5.4"}` 调用 `list_remote_models`，先把 `srv_build` 替换成发现的目标 ID。如果结果包含 `{"providerModel":"codex/gpt-5.4","label":"GPT-5.4"}`，在同一目标上创建子 Agent 时传入 `provider: "codex/gpt-5.4"`。`query` 在模型 ID 和标签中做不区分大小写的子字符串匹配。可用 `provider` 按确切的 Provider ID 筛选，用 `cwd` 查看目标端特定目录可用的模型。`limit`（1–100，默认 20）控制每页大小；用相同筛选参数和返回的 `nextCursor` 作为 `cursor` 继续，直到 `nextCursor` 为 `null`。`total` 统计已就绪的匹配项。如果 `loading` 为 `true`，当前结果还不完整；稍后不带 `cursor` 重新查询。模型目录变化时也要从头查询。完整步骤见[远程工作流](/docs/orchestration-workflows#work-on-another-machine)。

远程创建和发送提示词不会等待任务完成。`notifyOnFinish` 默认为 `true`，会报告完成、错误和权限请求。权限请求不是完成通知，调用方 daemon 上的 MCP 权限工具也不能处理目标端的请求。是否注入工具决定 Agent 能否看到工具；是否允许访问则取决于对等连接的凭据和目标端 RPC 权限。目标端 Provider 另有自己的模式和审批规则。

#### 所有者 MCP

所有者 MCP 客户端用 `list_hosts` 发现主机，返回同样的 `{self, hosts}` 目录及上述操作系统字段。其 `create_agent`、`send_agent_prompt`、`get_agent_status`、`get_agent_activity` 和 `list_agents` 仍接受可选的 `serverId`（省略时选择当前 daemon）。`create_agent` 必须提供 `cwd`、`provider`（格式为 `provider/model`）、`title` 和 `initialPrompt`。此类调用不向父 Agent 发送完成通知；使用 `get_agent_status` 和 `get_agent_activity` 查看结果。

#### 当前 daemon 的会话控制

这些工具接收本地 `agentId`，不接收目标 `serverId`。操作远程会话时，请使用有权限且直连目标端的应用或 CLI。要停止当前一轮，用 `cancel_agent`；要关闭运行时并保留会话以便以后恢复，用 `kill_agent`；要将会话从活动列表中移除，用 `archive_agent`。

用 `update_agent` 更改运行时设置时，将设置放在 `settings` 中。例如，对支持快速模式的 Codex 配置，可传入 `{"agentId":"<本地 ID>","settings":{"features":{"fast_mode":true}}}`。如果只切换会话模式，用 `set_agent_mode` 并传入 `modeId`。

| 工具             | 功能 |
| ---------------- | ---- |
| `cancel_agent`   | 中止 Agent 当前的运行，但保留该 Agent。 |
| `archive_agent`  | 软删除 Agent，并把它从活动列表中移除。 |
| `kill_agent`     | 关闭运行时但保留记录和历史；之后可以恢复。 |
| `update_agent`   | 更新 Agent 的名称、标签或运行时设置，例如模式、模型、思考选项和功能。 |
| `set_agent_mode` | 切换 Agent 的会话模式。 |

#### 读取远程会话的状态和活动

用 `get_remote_agent_status` 查看当前状态、错误或待处理的权限请求，用 `get_remote_agent_activity` 查看已保留的时间线。读取更早的活动时，保留相同的 `serverId` 和 `agentId`，使用返回的 `nextCursor` 继续翻页。

### 脚本 {#scripts}

在应用中或通过 [`psess script`](/docs/cli#scripts) 管理 `psess.json` 中配置的脚本。MCP 不提供项目脚本管理工具。在已连接的 daemon 上运行单次命令或多行脚本时，请使用 `run_remote_command`。

### 终端 {#terminals}

两套工具目录都提供以下五个 PTY 工具。省略 `serverId` 时操作当前 daemon 的终端；操作已连接的 daemon 时，绑定 Agent 通过 `list_connected_daemons` 获取其 `serverId`，所有者 MCP 则通过 `list_hosts` 获取。目标不可用时不会转为在本地执行。读取或操作远程终端时，请保留配套的 `serverId` 和 `terminalId`。

| 工具                 | 功能 |
| -------------------- | ---- |
| `list_terminals`     | 查找某个目录的终端。远程查询时必须传入目标端的绝对路径 `cwd` 或 `all: true`。 |
| `create_terminal`    | 打开持久的交互式 shell。在远程创建时，`cwd` 必须是目标端已有工作区的绝对路径。 |
| `capture_terminal`   | 只读地抓取终端输出。 |
| `send_terminal_keys` | 向交互式终端发送文本或按键标记（例如 `Enter`）。设 `literal: true` 可把 `keys` 原样作为文本发送。 |
| `kill_terminal`      | 结束终端及其进程。 |
| `run_remote_command` | 与已连接的 daemon 双向传输文件、执行一次非 PTY 命令，或将两者组合。 |

本地 `cwd` 默认为调用方 Agent 的目录；所有者 MCP 默认为进程目录。原生应用用 **Terminal** 标签页打开交互式 shell，并以只读日志显示脚本输出。

#### 单次远程命令与交互式 shell

用一次 `run_remote_command` 调用传入完整的单次命令或多行脚本。根据所选 daemon 的 `os` 选择命令语法和目标端已有目录的绝对路径 `cwd`。下面的示例以 Unix 为目标，且 `git` 已在其系统 `PATH` 中：

```json
{"serverId":"srv_build","cwd":"/srv/checkouts/parser","command":"git status --short","timeoutSeconds":15}
```

`timeoutSeconds` 默认为 30，执行时限为 1–120 秒。工具等待命令结束，返回 `serverId`、`exitCode`（超时或未正常退出时为 `null`）、`timedOut`，以及 `stdout` 和 `stderr` 各自的前 64 KiB 和截断标记 `stdoutTruncated`、`stderrTruncated`。输出按 UTF-8 解码，无效字节会被替换。非零退出码是命令结果，不是传输失败。使用输出前，先检查退出状态和两个截断标记。

Unix 使用 POSIX shell（`/bin/sh`）语法，Windows 使用 Windows PowerShell 语法。执行不接受交互式输入，使用干净的系统 `PATH`，不继承 daemon 的自定义环境或凭据，但仍以 daemon 用户的系统权限运行。需要持久 shell 或终端程序时使用交互式终端；服务应使用已配置的脚本。不要用 `run_remote_command` 启动后台服务，也不要把有明确结束的任务输入持久 shell 后反复抓取输出。

daemon 连接具备 `workspace.write` 时，创建终端、发送输入、终止终端和单次命令直接在目标端执行，无需在目标端确认。远程列出终端和抓取输出仍是只读操作。丢失响应后，不要重放会改变状态的请求；目标不可用时，不要改为在本地执行。

#### 与已连接的 daemon 传输文件

使用 `uploads` 发送文件，使用 `downloads` 取回文件。省略 `command` 即可只传文件，不启动 shell。下面的调用先上传输入文件，在目标端运行转换程序，再下载结果：

```json
{
  "serverId": "srv_build",
  "cwd": "/srv/converter",
  "uploads": [{"localPath": "input.csv", "remotePath": "source.csv"}],
  "command": "./convert source.csv result.bin",
  "downloads": [{"remotePath": "result.bin", "localPath": "result.bin"}]
}
```

- `localPath` 位于调用端 daemon。绑定 Agent 可以使用自己工作目录内的相对或绝对路径；所有者 MCP 必须使用绝对路径。`remotePath` 必须位于目标端 `cwd` 内。两端分别使用对应系统的路径格式。
- 两端都需要支持文件传输。上传需要 `workspace.write`，下载需要 `workspace.read`。文件以二进制形式传输，不占用命令或输出空间。
- 每个列表可指定 1–16 个普通文件，每个最大 1 GiB。父目录必须已存在，避免符号链接和 `..`。仅在确认要替换目标文件时为该项设置 `"overwrite": true`。
- 按列表顺序传输；传输失败会停止后续步骤，但不会回滚已完成的文件。重试前请检查错误中的 `completed`。命令退出码非零或超时时跳过下载（`downloadsSkipped: true`）。`timeoutSeconds` 仅限制命令运行时间。传输结果包含两端路径和字节数 `size`。

#### 读取终端输出

不传 `query` 时，`capture_terminal` 返回未经筛选的文本行。用非空 `query` 在捕获的 `start`/`end` 范围内做不区分大小写的字面匹配（不是正则表达式）；可用 `contextLines`（0–20，默认 2）和 `matchLimit`（1–100，默认 20）限制上下文和匹配行数。`noMatches: true` 只说明该次抓取范围内没有匹配项。如需继续搜索，用 `nextRange` 提供的 `start` 和 `end` 重新抓取，保留原 `query` 且不传 `scrollback`。终端滚动、调整大小或重置后，行号可能变化。

### 定时任务与 heartbeat {#schedules-and-heartbeats}

#### 绑定 Agent：heartbeat

| 工具               | 功能 |
| ------------------ | ---- |
| `create_heartbeat` | 定期向当前对话发送提示词。需要 `prompt` 和五字段 `cron` 表达式；可选 `name`、`timezone`、`maxRuns` 和 `expiresIn`。 |
| `delete_heartbeat` | 用已返回的 `id` 停止当前对话中的一个 heartbeat。 |

例如，用 `{"name":"ci-watch","prompt":"检查发布构建；构建结束后停止这个 heartbeat。","cron":"*/10 * * * *","expiresIn":"2h"}` 调用 `create_heartbeat`。保留返回的 `id`，以便调用 `delete_heartbeat`。复用同一名称会替换本对话中尚未完成的 heartbeat；没有名称的 heartbeat 要先删除，再新建。

#### 所有者 MCP：新建 Agent 的定时任务

下列工具只在所有者 MCP 目录中提供。每次运行都会启动一个新的 Agent。也可以在应用或 CLI 中管理[定时任务](/docs/schedules)。

| 工具                | 功能 |
| ------------------- | ---- |
| `create_schedule`   | 创建一个 cron 定时任务，每次运行都启动一个新的 Agent。    |
| `list_schedules`    | 列出 daemon 管理的新建 Agent 定时任务。                   |
| `inspect_schedule`  | 查看定时任务及其运行历史。                                |
| `pause_schedule`    | 暂停一个活动的定时任务。                                  |
| `resume_schedule`   | 恢复一个已暂停的定时任务。                                |
| `update_schedule`   | 修改定时任务的 cron、提示词、Agent 设置、限制或其他设置。 |
| `schedule_logs`     | 返回定时任务最近的运行及输出。                            |
| `run_schedule_once` | 启动一次新建 Agent 的定时任务运行，不改变它的 cron。      |
| `delete_schedule`   | 永久删除一个新建 Agent 的定时任务。                       |

调用 `create_schedule` 时，提供 `prompt`、`cron` 和 `provider`（格式为 `provider` 或 `provider/model`）。用显式 `cwd` 选择任务所在的仓库目录。调用 `list_schedules` 后，可按结果项的 `detail` 引用调用 `inspect_schedule`，读取完整的提示词、目标设置和运行历史。

默认情况下，新 Agent 定时运行结束后会归档其会话并停止所属终端，但不会删除文件或 Git worktree。`create_schedule` 和 `update_schedule` 不提供 **Archive on finish**（`archiveOnFinish`）；要保留之后的运行会话，请[在应用中修改该选项](/docs/schedules#keep-run-sessions)。

### Agent 配置 {#agent-profiles}

仅限所有者 MCP。绑定 Agent 的工具目录无法查询已保存的 PSESS 配置。

| 工具            | 功能                                                                          |
| --------------- | ----------------------------------------------------------------------------- |
| `list_profiles` | 返回主机上保存的 Agent 配置，包括它们的说明和启动设置。没有配置时返回空列表。 |

`list_profiles` 描述的是当前 daemon。配置的 `notes` 有助于选择设置，但无法说明目标端提供哪些设置。Provider 原生子 Agent 使用 Provider 自己的设置。

`create_agent` 没有 `profile` 参数，必须显式提供 `provider/model`。如果要在当前 daemon 上启动，而已保存的配置缺少模型，可调用 `list_models`。在已连接的 daemon 上启动前，请先确认目标端支持所选的模型和设置。按下面的方式填入匹配的配置：

| 配置字段                    | 启动请求字段                                                   |
| --------------------------- | -------------------------------------------------------------- |
| `provider` 和可选的 `model` | `provider`，格式为 `provider/model`，使用保存的或发现的模型 ID |
| `modeId`                    | `settings.modeId`                                              |
| `thinkingOptionId`          | `settings.thinkingOptionId`                                    |
| `featureValues`             | `settings.features`                                            |
| `notes`                     | 供编排者选择时参考；任务放在 `initialPrompt` 中                |

省略不存在的可选设置。

### Provider {#providers}

只有所有者 MCP 可以使用以下本地 Provider 工具。绑定 Agent 要在已连接的 daemon 上查找模型，请使用 `list_remote_models`。

| 工具               | 功能                                        |
| ------------------ | ------------------------------------------- |
| `list_providers`   | 列出已配置的 Agent Provider、可用性和模式。 |
| `list_models`      | 列出某个 Agent Provider 的模型。            |
| `inspect_provider` | 查看精简的 Provider 能力和草稿功能设置。    |

### 权限 {#permissions}

这些工具只操作当前 daemon。用 `list_pending_permissions` 查到 `agentId` 和 `requestId` 后，连同明确获准的 `response`（例如 `{"behavior":"deny"}`）传给 `respond_to_permission`。远程权限请求需要用有权限的客户端在目标端处理。

| 工具                       | 功能                                |
| -------------------------- | ----------------------------------- |
| `list_pending_permissions` | 返回所有 Agent 中待处理的权限请求。 |
| `respond_to_permission`    | 批准或拒绝一个待处理的权限请求。    |
