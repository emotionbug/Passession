---
title: 在聊天中创建 heartbeat
description: 让 Agent 定期唤醒自己，并在同一个对话中继续任务。
nav: 聊天
---

# 在聊天中创建 heartbeat {#schedules-from-chat}

请[已启用 Paseo 工具的 Agent](/docs/orchestration#get-started)创建 **heartbeat**。它会定期向当前对话发送提示词，不会启动新的 Agent。

> 每 20 分钟检查这次重构做到哪里，然后继续下一步。重构完成后停止 heartbeat，或者让它在两小时后过期。

用 `create_heartbeat` 设置提示词和频率，用 `delete_heartbeat` 停止。再次用相同名称调用 `create_heartbeat` 会替换同一对话中尚未完成的 heartbeat。要修改没有名称的 heartbeat，请先删除，再创建新的。参数见 [MCP 参考](/docs/mcp#schedules-and-heartbeats)。

如果希望每次都由一个新 Agent 处理任务（例如每日分拣 issue），请[在定时任务视图或 CLI 中创建定时任务](/docs/schedules#ways-to-create-one)。注入 Agent 聊天的工具无法管理这类定时任务。
