---
title: 编排
description: 跨 Provider 和机器协调 Agent、委派工作，并用定时任务和 heartbeat 让任务持续推进。
nav: 概览
---

# 编排 {#orchestration}

Paseo 让你的编程 Agent 协调其他 Agent，把工作分配到不同的 Provider 和机器上，并自动推进任务。

也可在原生应用亲自监督任务：[在现有目录中运行并行任务](/docs/parallel-development)，检查 diff 和只读脚本日志，再使用项目工具或外部浏览器/终端测试，决定合并内容。

## 你的 Agent 能做什么 {#what-your-agents-can-do}

- **本地委派**：如果当前 Provider 支持原生子 Agent 工具，可以用它分配调研、实现和审查任务。执行者的模型、目录和后续控制由 Provider 决定。
- **跨 daemon 工作**：在[已连接的 daemon](/docs/orchestration-workflows#work-on-another-machine) 上复用现有会话及其对话，或使用目标端可用的 Provider、模型和目录创建新的子 Agent。
- **协调进行中的工作**：使用相应执行者提供的控制方式查看进度、发送后续提示词并收集结果。
- **创建 heartbeat**：让 Agent [定期给自己发送提示词](/docs/orchestration-workflows#keep-an-agent-working-with-a-heartbeat)，在同一个对话中继续任务。

## 开始使用 {#get-started}

本地委派时，请让 Agent 使用当前 Provider 的原生子 Agent 工具，无需注入 Paseo 工具。如果 Provider 不支持所需的工作流，你可以在应用或 CLI 中另开一个本地会话。

### 内置 Paseo 工具（MCP） {#built-in-paseo-tools-mcp}

启用 Paseo 工具后，Agent 可以在已连接的 daemon 上委派工作、管理自己主机上已配置的脚本，以及为当前对话创建 heartbeat。只有在另一台 daemon 上工作时才需要注册目标。

1. [在运行 Agent 的 daemon 上注册目标 daemon](/docs/cli#connected-hosts)。
2. 在运行 Agent 的主机上打开 **设置 → 你的主机 → Agents**，打开 **启用 Paseo tools**。工具注入默认关闭。
3. 启动新 Agent，或重新加载已有 Agent，让它收到工具目录。
4. 提出要求：

> 在已连接的构建 daemon 上继续现有的解析器审查。如果没有合适的会话，就在 /srv/checkouts/parser 中用目标端已配置的 codex/gpt-5.4 创建新的子 Agent。

[跨 daemon 工作流](/docs/orchestration-workflows#work-on-another-machine)说明如何选择目标、复用会话或创建子 Agent。新建的子 Agent 会出现在 **Subagent** 面板中。默认会向调用方发送完成通知和权限请求通知。启用工具本身不会授予远程访问权限；对等连接和目标端必须允许该操作。

工具配置和完整目录见 [MCP 参考](/docs/mcp)。[编排技能](/docs/skills)是可选的可复用工作流。

### CLI {#cli}

从你自己的终端使用 CLI 启动和管理完整的 Paseo 会话，无需注入工具。在已安装 Paseo、daemon 正在运行并且配置了 Codex 的情况下：

```bash
paseo run --provider codex --no-wait \
  "Review this branch without changing files"
paseo ls -a
```

第一条命令在 shell 的当前目录中启动顶层会话并立即返回；第二条命令还会列出已归档和后台会话。不创建目录或分支。

后续提示词、输出、目录选择和远程主机的用法见 [CLI 参考](/docs/cli)。

## 用配置一次选好设置 {#pick-settings-once-with-profiles}

把 Provider、模型、思考级别、模式和可用的功能设置保存为一个 **Agent 配置**，创建 Agent 时一键选择。

在 **适用场景** 中记录各配置的用途，例如 UI 工作、规划或独立审查。[创建 Agent 配置](/docs/agent-profiles)。

## 更进一步 {#go-further}

- [委派实现并获取独立审查](/docs/orchestration-workflows#implement-then-review)。
- [在不同的目录中运行并行改动](/docs/orchestration-workflows#parallelize-edits-without-collisions)。
- [协调另一台机器上的工作](/docs/orchestration-workflows#work-on-another-machine)。
- [创建周期性任务](/docs/schedules)，或[用 heartbeat 继续任务](/docs/orchestration-workflows#keep-an-agent-working-with-a-heartbeat)。
- [安装可复用的编排技能](/docs/skills)。
