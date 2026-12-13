---
title: 编排技能
description: 用于移交任务、获取第二意见以及多 Agent 规划的可复用工作流。
nav: 技能
---

# 编排技能 {#orchestration-skills}

技能为你的 Agent 提供可复用的指令，用于委派、移交和审查。你也可以不安装技能，[直接要求执行这些工作流](/docs/orchestration-workflows)。
本地执行者使用当前 Provider 的原生工具；在[已连接的 daemon](/docs/orchestration-workflows#work-on-another-machine) 上工作则使用注入的 PSESS 工具。

| 技能               | 用途                                               |
| ------------------ | -------------------------------------------------- |
| `/psess`           | 使用 PSESS 工具操作远程会话和命令、终端、脚本及 heartbeat。 |
| `/psess-handoff`   | 把任务及其上下文移交给另一个 Agent。               |
| `/psess-committee` | 对一个难题获取两份独立分析。                       |
| `/psess-advisor`   | 对你当前的工作获取第二意见。                       |

## 安装 {#installation}

- **在 PSESS 中**：打开 **设置 → 你的主机 → Agents → 编排 skills**，选择要在该主机上安装的技能。
- **在终端中**：在运行 Agent 的机器上执行 `npx skills add emotionbug/Passession`。

使用同一张设置卡片更新或卸载技能。主机启动时也会刷新已选择安装的 PSESS 技能。

## `/psess`：PSESS 参考 {#psess-psess-reference}

基础工具参考，说明如何复用已连接 daemon 上的会话、为新的子 Agent 查找模型，或在该 daemon 上执行单次命令。

> /psess 告诉我如何复用已连接的构建 daemon 上的审查会话

## `/psess-handoff`：任务移交 {#psess-handoff-task-handoff}

带着一份简报移交当前任务：相关文件、进展、决策、约束和验收标准。如果需要完整、独立的本地会话，请在应用内创建并直接提交简报。

> /psess-handoff 把认证修复移交给一个实现 Agent，让它使用现有目录 /projects/auth-fix

接收方 Agent 会获得继续工作所需的上下文。如果它需要独立编辑，请提供单独且已准备好的检出目录。

## `/psess-committee`：委员会规划 {#psess-committee-committee-planning}

让两个 Agent 独立分析一个难题。技能会分配不同的分析角色，并在运行时支持的情况下选用不同模型。

> /psess-committee 为什么 websocket 连接在高负载下会断开？

委员会成员只返回分析，不编辑文件。主 Agent 综合它们的方案，实现解决方案，再把 diff 发回去审查。

## `/psess-advisor`：顾问 {#psess-advisor-advisor}

就某个设计、diff 或问题征求另一个 Agent 的判断。技能会用所选运行时支持的设置来选择顾问。

> /psess-advisor 这份迁移计划我有没有遗漏什么？

顾问只返回第二意见，不编辑文件。
