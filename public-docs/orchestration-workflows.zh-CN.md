---
title: 常用编排工作流
description: 用 Paseo 委派、并行、审查和延续 Agent 工作的提示词。
nav: 常用工作流
---

# 常用编排工作流 {#common-orchestration-workflows}

让主 Agent 执行下面的某个工作流。在同一个 daemon 上委派时，如果 Provider 支持原生子 Agent 工具，就使用这些工具，无需注入 Paseo 工具。跨 daemon 委派见[在另一台机器上工作](#work-on-another-machine)。

## 把工作交给另一个模型 {#send-work-to-a-different-model}

在主聊天中继续做规划，把实现委派出去：

> 用你的原生子 Agent 工具委派当前检出目录中的解析器改动。如果 Provider 支持，就选择不同的模型。让执行者运行相关测试并汇报结果。

原生执行者可用的模型和目录由 Provider 决定。如果需要另一个 Provider，请自己启动单独的 Paseo 会话，或把任务交给已连接且提供该 Provider 的 daemon。

## 分头调研 {#fan-out-research}

把相互独立的问题分给多个执行者：

> 用原生子 Agent 工具分头调研。一个追踪请求路径，一个检查测试，一个查找相关回归问题。不要编辑文件。三个都汇报后，综合它们的发现。

主 Agent 会汇总发现。如果 Paseo 能观察到这些 Provider 原生执行者，它们会出现在 **Subagent** 面板中。

## 并行编辑而不冲突 {#parallelize-edits-without-collisions}

先准备好独立的本地检出目录。如果 Provider 支持为各原生执行者选择目录，可以这样要求：

> 用两个原生子 Agent 分别处理这两个 issue，使用现有目录 /projects/parser-fix 和 /projects/ui-fix。让各自运行相关检查，完成后总结两份 diff。

否则，请[自己启动独立的 Paseo 会话](/docs/parallel-development)。Paseo 不创建或管理 worktree；请使用已有的检出目录。

## 先实现，再审查 {#implement-then-review}

为完成改动和评判改动选择不同的 Agent：

> 用一个原生子 Agent 完成改动。完成后，启动一个独立的原生审查者来检查 diff 的正确性、缺失的测试和不必要的复杂度。把审查结果带回来。

启动新的执行者进行审查，不要沿用实现者的对话。

## 向另一个 Agent 发送提示词 {#send-a-prompt-to-another-agent}

要亲自向现有的完整 Paseo 会话发送提示词，请在接收方标签页的右键菜单中复制其 **Agent ID**。在应用里打开该会话，或对拥有它的 daemon 运行 [`paseo send <id>`](/docs/cli#sending-messages)。

在同一个 daemon 上继续指导子 Agent 时，请使用 Provider 自己提供的后续控制（如果支持）。要提示已连接 daemon 上的完整会话，请按下面的方式使用 `send_remote_agent_prompt`。

## 检查、调整或继续工作 {#check-redirect-or-continue-work}

按需分别发送这些提示词：

> 总结子 Agent 们正在做什么，并标出任何被阻塞的地方。

你会在主对话中得到一份进度总结。

> 告诉解析器执行者添加畸形输入的用例，并重新运行它的测试文件。

执行者会在它现有的对话中继续。

> 取消 UI 执行者当前这一轮，但保留这个 Agent，以便我调整它的方向。

这需要 Provider 提供原生取消控制。如果是远程的完整 Paseo 会话，请用有权限的应用或 CLI 连接到目标端，再停止当前一轮。

## 在另一台机器上工作 {#work-on-another-machine}

用 [`paseo --host A host add …`](/docs/cli#connected-hosts) 把目标注册到运行主 Agent 的 daemon，然后[启用 Paseo 工具注入](/docs/orchestration#get-started)。应用中保存的主机只是客户端连接，不是 daemon 对等连接。[Hub](/docs/hub) 是独立的服务，这个工作流不需要 Hub。检出目录必须存在于目标端；新建会话所用的 Provider 和模型也必须在目标端可用。

> 在已连接的 build-box daemon 上继续调查 /srv/checkouts/parser 中的解析器构建问题。如果已有合适的会话就复用，否则用 codex/gpt-5.4 在该目录下创建新的子 Agent。调查失败原因，不要修改文件。

1. 用 `list_connected_daemons` 从 `hosts` 中选择 build-box 的 `serverId`。不要把 `self.serverId`、标签或 `registrationId` 作为参数。按该对等端的 `os` 选择路径或 shell 语法；下面的示例以 Unix 为目标。
2. 用该 `serverId` 和 `cwd: "/srv/checkouts/parser"` 调用 `list_remote_agents`。用 `get_remote_agent_status` 或 `get_remote_agent_activity` 检查候选会话。如果是要继续的会话，用它的 `agentId` 和同一个 `serverId` 调用 `send_remote_agent_prompt`。复用不会改变父子关系。
3. 如果需要新建子 Agent，用同一个 `serverId`、计划使用的 `cwd` 和 `query: "gpt-5.4"` 调用 `list_remote_models`。确认结果中有要求的 `providerModel`（本例为 `codex/gpt-5.4`），并原样填入 `create_remote_agent` 的 `provider`。另外传入同一个 `serverId`、`cwd: "/srv/checkouts/parser"`、`title` 和作为任务说明的 `initialPrompt`。保留返回的 `{serverId, agentId}`，以便后续操作。若要求的模型不可用，请说明情况，不要自行换用其他模型。

两种操作都会在工作完成之前返回。保留 `notifyOnFinish` 的默认设置，等待通知即可，不必轮询。目标端仍会检查访问权限；权限请求不是完成通知。如果目标不可用，两种操作都不会退回到调用方的 daemon。

如果只需要另一台 daemon 上一条 shell 命令的结果，请用 [`run_remote_command`](/docs/mcp#terminals)，无需创建子 Agent 或向 PTY 输入命令。目标 daemon 的所有者会在执行前审核确切的命令。

## 用 heartbeat 让 Agent 持续工作 {#keep-an-agent-working-with-a-heartbeat}

heartbeat 会定期提示同一个 Agent，并保留它的对话：

> 用 Paseo 创建一个每 10 分钟一次的 heartbeat。以小步推进这次迁移，每一步之后运行相关检查，迁移完成后删除这个 heartbeat。设置它在两小时后过期。

Agent 会按这个节奏继续任务。如果希望每次运行都启动新的 Agent，请[在应用或 CLI 中创建定时任务](/docs/schedules#ways-to-create-one)。

## 工作出现在哪里 {#where-the-work-appears}

打开 Composer 附近的 **Subagent** 面板查看委派出去的工作。

|          | 已连接 daemon 上的托管子 Agent       | Provider 原生子 Agent |
| -------- | ----------------------------------- | --------------------- |
| Provider | 显式指定目标端支持的 Provider/模型 | 由父 Agent 的 Provider 管理 |
| 目录     | 显式指定目标端已有的目录           | 由 Provider 管理 |
| 对话     | 可以打开并发送提示词的完整会话     | 支持时可查看记录，不是独立的 Paseo 会话 |
| 控制     | 使用目标端的 Paseo 会话控制        | 由 Provider 管理 |

新建的托管子 Agent 会出现在父 Agent 的面板中；复用现有会话不会改变父子关系。要把托管子 Agent 变为顶层会话，请在应用中解除关系，或在目标端使用 [`paseo agent detach`](/docs/cli#agent-modes)。目录和父子关系的规则见 [MCP 参考](/docs/mcp#mental-model)。
