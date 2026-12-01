# Codex Adapter（v0.1，wrapper + MCP）

Codex 没有 Claude Code 那样的 hooks 接口，因此采用**两段式**接入：

1. **MCP**：`memoryd-mcp` 暴露 `memory_context / memory_search / memory_read / memory_write`。
2. **Wrappa**：用 `memory_adapter` 启动/收尾会话并注入 L0；MCP 负责会话中的工具调用。

## 1. 构建

```bash
cargo build --manifest-path rust/Cargo.toml --release \
  --bin memoryd --bin memoryd-mcp --bin memory_adapter
```

## 2. 启动 sidecar

```bash
./rust/target/release/memoryd \
  --db ~/.harness/memory/memory.db \
  --socket ~/.harness/memory/memoryd.sock
```

## 3. MCP 配置

在 Codex 的 MCP 配置里加入（字段名以对应版本为准）：

```json
{
  "mcpServers": {
    "harness-memory": {
      "command": "/absolute/path/to/memoryd-mcp",
      "args": [
        "--db", "/Users/you/.harness/memory/memory.db",
        "--actor", "u1",
        "--purpose", "cross_session",
        "--scope", "user:u1",
        "--policy", "local"
      ]
    }
  }
}
```

## 4. Wrapper 注入 L0

```bash
#!/usr/bin/env bash
set -euo pipefail
ENDPOINT="unix:$HOME/.harness/memory/memoryd.sock"
SESSION="codex-$(date +%s)-$$"

CONTEXT=$(memory_adapter context --endpoint "$ENDPOINT" \
  --actor "$USER" --scope "user:$USER" --session "$SESSION" --budget 2000)

trap 'memory_adapter end --endpoint "$ENDPOINT" --actor "$USER" --session "$SESSION" >/dev/null || true' EXIT

codex --append-system-prompt "$CONTEXT" "$@"
```

- `context` 输出 `<memory_core>` 文本；按 Codex 版本的提示注入方式选择 `--append-system-prompt` 或等价参数。
- 若版本不支持追加系统提示，可把 `CONTEXT` 写到 `AGENTS.md` 顶部（只读派生，Harness 会覆盖）。
- 会话结束的 `trap` 触发 `session.end`，由 `memory_worker` 异步抽取。

## 5. 事件上报（可选）

若无 MCP，则所有交互需由 wrapper 代理：

```bash
printf '%s' "$(jq -nc --arg p "$USER_PROMPT" '{role:"user",payload:$p,source_trust:"user"}')" \
  | memory_adapter event --endpoint "$ENDPOINT" --actor "$USER" --scope "user:$USER" --session "$SESSION"
```

## 6. 已知限制

- 没有 hook 意味着**无法自动感知工具调用**；只能靠 MCP 工具返回值或 wrapper 代理。
- 无法做 transcript redaction；撤权后需新会话。
- `user_stated` 写入需 wrapper 在用户明确表达时用 `op:"write"` + quote 调用（`memory_adapter` 目前只做事件上报，不自动判定）。
