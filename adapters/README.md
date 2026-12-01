# Agent 框架适配器

共享协议见 [`../protocol/memory-protocol-v1.md`](../protocol/memory-protocol-v1.md)。

| 框架 | 状态 | 接入方式 | 说明 |
|---|---|---|---|
| Claude Code | v0.1 已实现 | MCP + hooks | `memoryd-mcp` + `claude_hook`（SessionStart/UserPromptSubmit/PostToolUse/Stop） |
| Codex | v0.1 已实现（wrapper + MCP） | [codex/](codex/README.md) | `context` 注入系统提示 + `session.end` |
| OpenCode | v0.1 已实现（插件 + MCP） | [opencode/](opencode/README.md) | `chat.params` 注入内联 L0，插件上报事件 |
| Pi / 其他 | v0.1 已实现（通用 wrapper） | MCP 或 `memory_adapter` CLI | 见下方通用 Adapter |
| 任意 MCP 客户端 | 已实现 | `memoryd-mcp` | `memory_context/search/read/write` |

## 通用 Adapter（wrapper 模式）

适用于没有 hooks、但可以包一层命令行的框架：

```bash
# 1) 会话开始：取 L0，拼接到系统提示前
MEMORY_CONTEXT=$(memory_adapter context \
  --endpoint unix:$HOME/.harness/memory/memoryd.sock \
  --actor "$USER" --scope "user:$USER" --session "$SESSION_ID")

# 2) 每轮：上报事件（stdin 接受单个对象或数组）
printf '%s' "$(jq -nc --arg p "$USER_MSG" '{role:"user",payload:$p,source_trust:"user"}')" \
  | memory_adapter event --endpoint ... --session "$SESSION_ID"

# 3) 会话结束：触发异步抽取
memory_adapter end --endpoint ... --session "$SESSION_ID"
```

Windows / 无 Unix socket 平台使用 TCP：

```bash
memoryd --db %APPDATA%\harness\memory\memory.db --listen 127.0.0.1:7331
memory_adapter health --endpoint tcp:127.0.0.1:7331 --actor me
```

## 共同原则

- Adapter 只负责采集、注入、工具暴露、身份透传；
- 不直接读写 SQLite；
- 模型不能自报 actor/tenant/scope；
- MCP 发起的写入固定 candidate；`user_stated` 必须由能定位用户消息 span 的适配器写入。
