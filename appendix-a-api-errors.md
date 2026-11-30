# 附录 A：API 与错误码

## A.1 通用约定

* 所有调用携带 `ActorContext`：`actor`、`session_id`、`trace_id`、`purpose`、`policy_epoch`（由 Harness 填充，不可由模型伪造）。
* 响应统一结构：

```json
{ "ok": true, "data": {}, "meta": {"trace_id":"...", "epoch":42, "degraded":false} }
{ "ok": false, "error": {"code":"DENIED","message":"...","retryable":false}, "meta": {...} }
```

* 文本类返回字段包裹数据标记 `<memory_result untrusted="true">…</memory_result>`。
* 越权与不存在统一为 `NOT_FOUND_OR_DENIED`，避免存在性探测。

## A.2 工具接口

### memory_search

| 参数 | 类型 | 说明 |
|---|---|---|
| query | string | 必填 |
| kinds | string[] | 过滤类型 |
| scope | object | 限定 Scope（必须 ⊆ 授权范围） |
| as_of | {valid?:ts, tx?:ts} | 时点 |
| mode | "current"\|"history" | 默认 current |
| top_k | int ≤ 20 | 默认 10 |

返回：`[{id, kind, summary, status, provenance, confidence, valid_from, valid_to, score, flags[]}]`

### memory_read

| 参数 | 说明 |
|---|---|
| id | 记忆 ID |
| version | 可选，指定版本（历史） |
| include_evidence | 是否返回证据引用（不含 L2 原文） |

返回：`{id, version, content, condition, status, provenance, confidence, valid_from, valid_to, evidence_refs[], supersedes, edges[]}`

### session_search

参数：`query, session_id?, time_range?, top_k?`；返回：`[{event_id, session_id, snippet, ts, role, context}]`。受留存授权约束；工具结果事件默认仅返回摘要。

### memory_write / memory_update / memory_confirm / memory_forget / memory_restore

```
memory_write({kind, content, scope?, subject?, attribute?, condition?, pin?, evidence_event_ids?})
  -> {record_id, version, status, conflicts?:[{id, relation}]}
memory_update({record_id, patch, expected_row_version}) -> {record_id, version, status}
memory_confirm({record_id}) -> {record_id, status:"active"}
memory_forget({target:{record_id|query+scope|session_id|scope|all}, mode:"soft"|"hard", confirm_token?})
  -> {tombstone_id, affected_count, cleanup_state}
memory_restore({tombstone_id}) -> {restored_count}      // 仅 soft 恢复窗口内
```

### skill_load / skill_read

```
skill_load({name}) -> {name, version, commit_sha, body, requires, risk_level}
skill_read({name, path}) -> {path, content}        // scripts/references/assets 按需
```

## A.3 管理接口（非模型可调用）

| 接口 | 说明 |
|---|---|
| grant.set / grant.revoke | 授权变更（触发 `policy_epoch++`） |
| role.bind / role.unbind | 角色绑定 |
| quarantine.apply / release | 隔离/放行（admin） |
| export.request | 导出（经 Policy，带水印） |
| index.rebuild | 重建 FTS/向量（影子切换） |
| backup.create / restore | 备份与恢复（恢复含 Tombstone 重放） |
| killswitch.set | 应急开关 |

## A.4 错误码

| 码 | HTTP 类比 | 含义 | retryable | 客户端处理 |
|---|---|---|---|---|
| OK | 200 | 成功 | — | — |
| INVALID_ARGUMENT | 400 | 参数/Schema 不合法 | 否 | 修正参数 |
| DENIED | 403 | 权限/授权不足 | 否 | 提示用户或放弃 |
| NOT_FOUND_OR_DENIED | 404 | 不存在或无权（统一形态） | 否 | 视为不存在 |
| CONFLICT | 409 | 乐观锁冲突 | 是（≤3） | 重读后重试 |
| DUPLICATE | 200/409 | 幂等命中 | — | 使用既有结果 |
| BLOCKED_SENSITIVE | 422 | 敏感过滤拦截 | 否 | 向用户说明 |
| SUPPRESSED | 409 | 命中抑制名单（曾被删除） | 否 | 询问是否重新记住 |
| INJECTION_SUSPECTED | 422 | 疑似注入，已隔离 | 否 | 不重试；审计 |
| BUDGET_EXCEEDED | 429 | 检索/L0 预算用尽 | 否 | 收敛并作答 |
| RATE_LIMITED | 429 | 限速 | 是（退避） | 退避重试 |
| DEGRADED | 200 | 降级结果（如无向量路） | — | 可用但标注 |
| UNAVAILABLE | 503 | 子系统不可用（失败即关闭） | 是 | 稍后重试/降级 |
| INTERNAL | 500 | 内部错误 | 视情况 | 记录 trace |

## A.5 幂等与重试指引

* 写接口客户端应提供 `idem_key`（缺省由服务端按 6.6 规则生成）。
* `CONFLICT`：重读后重新裁决，最多 3 次，指数退避。
* `RATE_LIMITED`/`UNAVAILABLE`：退避重试；同步用户写入超时应明确反馈用户，不得静默丢弃。
