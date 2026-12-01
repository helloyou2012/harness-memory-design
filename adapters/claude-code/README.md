# Claude Code Adapter（v0.1）

把 Claude Code 接到 Harness Memory 的最小适配器：

- **MCP**：`memoryd-mcp` 暴露 `memory_context / memory_search / memory_read / memory_write`。
- **Hooks**：`claude_hook` 采集事件、在 SessionStart / UserPromptSubmit 注入 L0。

## 1. 构建

```bash
cargo build --manifest-path rust/Cargo.toml --release \
  --bin memoryd --bin memoryd-mcp --bin claude_hook
```

## 2. 启动 memoryd

```bash
./rust/target/release/memoryd \
  --db ~/.harness/memory/memory.db \
  --socket ~/.harness/memory/memoryd.sock
```

`claude_hook` 通过这个 Unix socket 访问记忆。`memoryd-mcp` 可以直接打开同一个 DB，但**不要同时让多个进程各自打开写连接**；MCP 与 hook 同时使用时，推荐 hook 都走 `memoryd`，MCP 只用于工具调用（SQLite 单写者会串行化，但优先级/审计更清晰）。

## 3. MCP 配置

示例见 [`.mcp.json.example`](.mcp.json.example)：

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

也可以用：

```bash
claude mcp add harness-memory -- /absolute/path/to/memoryd-mcp \
  --db ~/.harness/memory/memory.db --actor u1 --scope user:u1 --policy local
```

## 4. Hooks 配置

示例见 [`settings.example.json`](settings.example.json)。把命令替换为绝对路径：

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/claude_hook --socket /Users/you/.harness/memory/memoryd.sock --actor u1 --scope user:u1 --policy local"
          }
        ]
      }
    ],
    "UserPromptSubmit": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/claude_hook --socket /Users/you/.harness/memory/memoryd.sock --actor u1 --scope user:u1 --policy local"
          }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": ".*",
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/claude_hook --socket /Users/you/.harness/memory/memoryd.sock --actor u1 --scope user:u1 --policy local"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "/absolute/path/to/claude_hook --socket /Users/you/.harness/memory/memoryd.sock --actor u1 --scope user:u1 --policy local --ingest-transcript"
          }
        ]
      }
    ]
  }
}
```

把这段合并到 Claude Code 的 settings（项目 `.claude/settings.json` 或用户 settings），不要覆盖已有 hooks。

## 5. 行为

| Hook | 动作 | 输出 |
|---|---|---|
| `SessionStart` | `session.start`，写 session 状态 | `hookSpecificOutput.additionalContext = L0` |
| `UserPromptSubmit` | `event.append(user message)`；可选 user_stated 写入；`context.get` | 仅新增条目输出 `<memory_delta>`；有删除/变更输出完整 L0 |
| `PostToolUse` | `event.append(tool_result)` | 无 |
| `PreCompact` | `context.get` 并写回状态 | 重新注入 `<memory_core>`，避免压缩丢记忆 |
| `Stop` | `session.end`（入队 `extract_session`）；可选导入 transcript | 无（由 `memory_worker` 异步抽取） |

- session 状态默认写到 `~/.harness/memory/sessions/<session_id>.json`，记录 `epoch_token`、`l0_version`、L0 文本；可用 `--state-dir` 覆盖。
- 变化判断优先看 `epoch_token`/`l0_version`，再比较 L0 内容；`generated` 时间戳被忽略。
- 仅新增 L0 条目时输出 `<memory_delta since_epoch=...>`；出现删除/更正/撤权时输出完整 `<memory_core>`（因为 delta 无法撤回模型已看到的旧行）。
- `Stop` 入队的 `extract_session` 需要 `memory_worker` 消费；Worker 使用 `providers.llm` 配置的 `LlmExtractor`（mock 或 openai-compatible）跑 Admission。
- `--ingest-transcript` 开启后，`Stop` 会读取 payload 中的 `transcript_path`，按 best-effort JSONL 解析并批量 `event.append`；事件 ID 使用 `tr-<uuid>`，重复导入幂等。
- 默认启用 user_stated 写入（可用 `--no-user-write` 关闭）：`UserPromptSubmit` 中若检测到明确的“记住/remember/以后都/更正”等前缀，Adapter 会用用户消息作为 quote 写一条 `user_stated` 记忆。该写入走本地 sidecar，不经过模型可调用的 MCP 工具。
- 用户写入前的敏感信息预过滤是保守规则（密钥前缀、密码/身份证/银行卡关键词、超长数字串）；命中则跳过并只写 stderr。
- 所有 memory 工具结果都应以 `<memory_result untrusted="true">` 方式对待；MCP 工具结果由 memoryd 包装。
- `PostToolUse` 中 `tool_name` 含 `memory_` 或 `harness-memory` 时标记 `injected_region=1`，防止回声。
- Hook 失败只写 stderr 并退出 0，不阻塞 Claude Code。

## 6. 当前限制

- **MCP `memory_write` 固定 `model_inferred/candidate`**。Claude 不能通过 MCP 工具把内容标成 `user_stated`。
- Adapter 的 `user_stated` 写入是**启发式**的：只识别少量前缀，subject/attribute 使用 `note` + 内容 hash，不是完整 Admission/LLM 抽取。
- 没有 `forget/correct` 的完整用户写入路径；“更正/忘掉”目前仍依赖后续 Admission/Dreaming 或手动工具。
- 敏感信息预过滤是保守规则，不是完整 DLP；高敏感场景应关闭 `--user-write` 或接完整过滤。
- delta 只覆盖“纯新增”场景；删除/更正/撤权仍注入完整 L0。
- state 文件保存 L0 文本（用于 diff），权限 0600；高敏感场景需评估是否接受本地明文状态。
- transcript 导入是 best-effort：不同 Claude Code 版本的 JSONL 字段可能变化；未识别行会被跳过。
- `PreCompact` 已实现为“重取 L0 并注入”；若版本同时触发 `SessionStart(source=compact)`，会再注入一次（幂等，只是多一段重复文本）。
- Token 预算为 CLI 参数（`--budget`），未按模型上下文自动选择。
- Hook 状态文件按 session 保存；session 清理/复用策略需要按 Claude Code 实际行为调整。

## 7. 下一步

1. 用真实 Claude Code 跑 conformance：L0 注入、delta、工具调用、删除后 context 刷新、transcript 导入、user_stated 写入。
2. 把启发式 user_stated 替换为完整 Admission/LLM 抽取（subject/attribute/tags/sensitivity）。
3. 增加“更正/忘掉”的用户写入路径。
4. 验证 `SessionStart(source=compact)` 与 `PreCompact` 是否重复触发，按需去重。
5. 用真实 transcript 样本回归 JSONL 解析。
