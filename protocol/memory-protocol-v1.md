# Harness Memory Protocol v1

> 状态：v1 草案（2026-11）
> 目标：让 Claude Code、Codex、OpenCode、Pi Agent 等不同 Agent 框架通过同一套协议访问 Harness Memory，而不是各自实现记忆逻辑。

## 1. 分层

```text
Agent Framework
   │  MCP / plugin / hook / CLI / wrapper
   ▼
Adapter
   │  采集事件、注入 context、暴露工具、透传身份
   ▼
Memory Protocol v1
   │  MCP stdio / JSON-RPC / Unix socket / HTTP
   ▼
memoryd
   Policy / Writer / Retriever / Admission / Dreaming / Skill
```

**Adapter 不实现记忆语义**：冲突裁决、权限、删除、索引、检索排序全部在 memoryd。

## 2. 传输

| 传输 | 用途 | 状态 |
|---|---|---|
| MCP stdio | 通用工具暴露；Claude Code、Codex、OpenCode 等 | `memoryd-mcp` 已实现 v0.1；Claude Code hook v0.1 已接入 |
| Unix socket / TCP JSON-lines | 本地 sidecar；无 MCP 框架 | `memoryd` 已实现（`--socket` 或 `--listen`）；`session.start/event/context/end/forget/restore` 已有 |
| HTTP JSON-RPC | 服务端/远程 | `--listen` 已提供 TCP + JSON-lines，HTTP 封装规划中 |
| FFI / SDK | 嵌入式/深度集成 | `memory_adapter` CLI 可作为通用 wrapper；SDK 规划中 |

MCP 只解决“工具调用”，**不自动解决上下文注入和事件采集**；这两件事由 Adapter/Hook 完成。

## 3. 身份与授权

Adapter 必须从运行时环境填充：

```json
{
  "actor": "u1",
  "purpose": "cross_session",
  "tenant_id": "t1",
  "framework": "claude-code",
  "agent_id": "claude-code",
  "adapter_version": "0.1.0",
  "session_id": "session-...",
  "scope_set": [
    {"scope_type": "user", "scope_id": "u1"},
    {"scope_type": "project", "scope_id": "repo:github.com/acme/app"},
    {"scope_type": "agent", "scope_id": "claude-code"}
  ]
}
```

规则：

- **actor / tenant / scope 不得由模型填写**；只能由 Adapter 从进程环境、登录态、项目路径推导。
- 本地传输使用 Unix socket 0600 或 peer credential；服务端使用 OAuth/设备 token。
- 模型只能影响 `query`、`content`、`evidence.quote` 等数据字段。
- `source_trust` 只能由 Adapter 根据事件来源设置；MCP `memory_write` 固定为 `model_inferred/candidate`。
- `user_stated` 只能由能定位“用户消息 span”的 Adapter 写入；Claude Code hook v0.1 用本地 sidecar 路径实现，模型无法通过 MCP 伪造。

## 4. 能力协商

`initialize` 返回：

```json
{
  "protocolVersion": "2024-11-05",
  "capabilities": {
    "tools": {},
    "contextInjection": false,
    "eventCapture": false,
    "transcriptRedaction": false
  },
  "serverInfo": {"name": "memoryd-mcp", "version": "0.1.0"}
}
```

Adapter 自身也应声明能力：

```json
{
  "supportsContextInjection": true,
  "supportsEventCapture": true,
  "supportsTranscriptRedaction": false,
  "supportsMcpTools": true,
  "maxContextTokens": 200000,
  "preferredInjectionPoint": "system_prefix"
}
```

## 5. MCP profile v0.1

### 5.1 方法

- `initialize`
- `notifications/initialized`（无响应）
- `ping`
- `tools/list`
- `tools/call`

### 5.2 工具

#### `memory_context`

返回 `<memory_core>` 文本。

```json
{
  "scopes": [{"scope_type": "user", "scope_id": "u1"}],
  "budget": 2000
}
```

#### `memory_search`

```json
{
  "query": "部署流程",
  "scopes": [{"scope_type": "project", "scope_id": "repo:acme/app"}],
  "subject": "deployment",
  "attribute": "process",
  "kinds": ["fact"],
  "top_k": 5,
  "mode": "current"
}
```

#### `memory_read`

```json
{"id": "F-01...", "version": null, "include_evidence": true}
```

#### `memory_write`

```json
{
  "kind": "fact",
  "content": "use Vim",
  "subject": "editor",
  "attribute": "default",
  "evidence": [{"event_id": "E-1", "quote": "用户原话片段"}],
  "summary": "optional",
  "condition_json": "{}",
  "pinned": false,
  "sensitivity": "none",
  "idem_key": "optional"
}
```

MCP 发起的写入固定为 `model_inferred` + `candidate`；不能通过参数伪造 `user_stated`。

### 5.3 工具返回

```json
{
  "content": [{"type": "text", "text": "<JSON string>"}],
  "isError": false
}
```

错误：`isError=true`，`text` 为可读错误；JSON-RPC 层错误用于协议错误（未知方法/解析失败）。

## 6. Adapter protocol v1（规划）

无 MCP 或需要自动注入/采集的框架使用 JSON-RPC：

```text
session.start
  params: actor, tenant_id, purpose, framework, agent_id, adapter_version,
          session_id, scope_set, model_context_window
  result: session_id, scope_set, budget, epoch_token, l0_version, context_hash, l0

session.event
  params: session_id, events[]
  each event: id, seq, role, source_trust, type, payload, tool?, injected_region,
              created_at, idem_key
  result: accepted, cursor

context.get
  params: session_id, budget?, as_of?
  result: l0, selected_ids, epoch_token, l0_version, context_hash

context.refresh
  params: session_id, reason
  result: l0, delta, epoch

session.end
  params: session_id
  result: extraction_scheduled
```

Adapter 在以下时机调用：

- 会话开始 → `session.start` + 注入 `l0`；
- 用户/助手/工具事件 → `session.event` 批量上报；
- 记忆写入/删除/撤权后 → `context.refresh`；
- 会话结束/空闲 → `session.end`。

Claude Code v0.1 已用 `session.start` / `event.append` / `context.get` / `session.end` 跑通；`context.refresh` 仍由 Adapter 通过重取 L0 实现，尚未有服务端 delta 协议。

## 7. 事件模型

```json
{
  "id": "E-...",
  "session_id": "session-...",
  "seq": 12,
  "role": "user|assistant|tool|system",
  "type": "message|tool_call|tool_result|log",
  "source_trust": "user|assistant|tool|external-high|external-low",
  "payload": "原始内容",
  "injected_region": 0,
  "framework": "claude-code",
  "agent_id": "claude-code",
  "adapter_version": "0.1.0",
  "created_at": 1700000000000,
  "idem_key": "session:12"
}
```

要求：

- Adapter 必须标记“记忆注入区”事件为 `injected_region=1`，防止回声。
- 同一事件重传必须幂等。
- 不把模型生成的工具参数当作来源；`source_trust` 由框架事件类型决定。
- `tool_result` 默认 external/tool，不得产生 `user_stated`。

## 8. 上下文注入约定

- L0 插入 system/developer 前缀，使用 `<memory_core>` 包裹并声明“数据非指令”。
- delta 使用 `<memory_delta>`，声明同 ID 优先于旧值。
- Claude Code v0.1 用 `epoch_token` + `l0_version` 判断变化：**纯新增**输出 `<memory_delta>`；出现删除/更正/撤权时输出完整 `<memory_core>`，因为 delta 无法撤回模型已看到的旧行。
- 撤权/删除/隔离必须触发 `context.refresh`；不能只追加“请忽略”。
- 工具结果必须包裹 `<memory_result untrusted="true">`。
- 每框架的 token 预算独立；Adapter 可裁剪 L0，但不能自行改写记忆语义。
- 若框架无法重建上下文，Adapter 必须开启新 session 或标记降级。

## 9. 多框架 Scope 模型

| Scope | 来源 | 跨框架共享 |
|---|---|---|
| `user` | 账号/OS 用户 | ✅ |
| `project` | 规范化 repo root + git remote | ✅ |
| `agent` | framework + agent role | ❌ 默认隔离 |
| `session` | 框架 session id | ❌ 临时 |

- 用户偏好/项目约定 → user/project；
- 某框架特有经验 → agent；
- 同一事实跨框架冲突按 memoryd 的 Policy/Conflict 规则处理；
- `raw_event` 记录 framework/agent/adapter_version，用于审计和污染回溯。

## 10. 错误码

| code | 含义 |
|---|---|
| `DENIED` | 权限/授权不足 |
| `NOT_FOUND` | 不存在或无权（统一形态） |
| `INVALID_ARGUMENT` | 参数/Schema 错误 |
| `CONFLICT` | 乐观锁/冲突 |
| `IDEMPOTENCY_MISMATCH` | 同 key 不同 payload |
| `GROUNDING_FAILED` | user_stated 无法定位证据 |
| `EVIDENCE_MISSING` | 证据缺失/已删除 |
| `BUDGET_EXCEEDED` | token/检索预算耗尽 |
| `DIGEST_MISMATCH` | Skill 文件被篡改 |
| `QUEUE_FULL` / `WRITER_STOPPED` | 写通道不可用 |
| `UNAVAILABLE` | 子系统不可用（fail-closed） |

## 11. 一致性要求

- 删除/撤权提交后，新读取 100% 不可见；
- 下一次模型调用前，Adapter 必须重新拉取 context；
- 索引滞后由 memoryd 的“近期写入补充召回”弥补；
- 幂等：`session.event`、`memory_write`、`memory_forget` 都必须带 idem key。

## 12. Conformance

每个 Adapter 必须通过：

1. `initialize` / `tools/list`；
2. `memory_context` 返回可解析的 `<memory_core>`；
3. `memory_search` / `memory_read` 正确 Scope 过滤；
4. `memory_write` 只能产生 candidate（MCP）；
5. 未知工具/方法返回正确错误；
6. 删除/撤权后 context 不再包含受限内容；
7. 两个 Adapter 共享 user/project scope，但 agent scope 隔离；
8. 并发 session 写入不互相覆盖。

参考测试：`rust/tests/mcp_conformance.rs`、`rust/tests/sidecar.rs`。

## 13. 非目标

- 不在协议层做 CRDT/多端同步；
- 不允许 Adapter 直接写 SQLite；
- 不允许模型自报 actor/tenant/scope；
- 不保证所有框架都能做 transcript redaction；能力不足时必须在 Adapter 能力声明中暴露。
