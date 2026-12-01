# OpenCode Adapter（v0.1，插件/包装）

OpenCode 支持插件与 MCP。推荐组合：

- **MCP**：`memoryd-mcp`（工具调用）。
- **插件或 wrapper**：会话开始取 `context`、结束发 `end`；若有 `chat.params`/`system` 注入点，直接拼接 L0。

## 1. MCP 配置（opencode.json 或等价配置）

```json
{
  "mcp": {
    "harness-memory": {
      "type": "local",
      "command": ["/absolute/path/to/memoryd-mcp",
        "--db", "/Users/you/.harness/memory/memory.db",
        "--actor", "u1", "--scope", "user:u1", "--policy", "local"],
      "enabled": true
    }
  }
}
```

## 2. 插件骨架

```ts
// ~/.config/opencode/plugin/harness-memory.ts
import { $ } from "bun"

const ENDPOINT = `unix:${process.env.HOME}/.harness/memory/memoryd.sock`
const ARGS = ["--endpoint", ENDPOINT, "--actor", process.env.USER ?? "local"]

export const HarnessMemory = async ({ project, client }) => {
  let session = `opencode-${Date.now()}`
  let context = ""

  return {
    // 会话开始 / 每一轮之前注入
    "chat.params": async (input, output) => {
      if (!context) {
        context = (await $`memory_adapter context ${ARGS} --scope user:${process.env.USER} --session ${session}`.text()).trim()
      }
      if (context) {
        output.system = [context, output.system].filter(Boolean).join("\n\n")
      }
    },
    // 用户消息上报
    "chat.message": async (input, output) => {
      const payload = JSON.stringify({ role: "user", payload: input.message ?? "", source_trust: "user" })
      await $`printf '%s' ${payload} | memory_adapter event ${ARGS} --scope user:${process.env.USER} --session ${session}`.quiet()
    },
    // 会话结束
    event: async ({ event }) => {
      if (event.type === "session.idle" || event.type === "session.deleted") {
        await $`memory_adapter end ${ARGS} --session ${session}`.quiet()
      }
    },
  }
}
```

> 插件 API 名称随 OpenCode 版本变化，请以当前版本文档为准；核心逻辑只有三步：取 `context`、上报 `event`、结束时 `end`。

## 3. 限制

- 插件里不要缓存授权结果跨轮次；每次 `context` 都走 memoryd。
- 删除/撤权后 OpenCode 需重新注入（`context` 会返回新的 L0）。
- 若无法修改 system prompt，退化为把 L0 作为首条用户消息前缀（效果略差）。
