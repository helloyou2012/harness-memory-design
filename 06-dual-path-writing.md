# 06 双路径写入（Dual-path Writing）

> 状态迁移、删除传播、快照失效与幂等细节以[附录 D](appendix-d-state-lifecycle.md)为准；本章与附录 D 冲突时，以附录 D 为准。

## 6.1 目标

* **同步路径**：用户明确的保存/更正/删除，立即提交，用户即时可见。
* **异步路径**：普通会话由后台 Worker 持续积累，不阻塞主对话。
* 两条路径共享同一套"权限 → 过滤 → 冲突裁决 → 事务提交"内核，避免行为分叉。

## 6.2 统一写入意图（WriteIntent）

```json
{
  "op": "create | update | correct | confirm | delete | pin | unpin",
  "kind": "preference|fact|decision|domain|experience",
  "scope": {"type":"user","id":"u123"},
  "subject": "string", "attribute": "string",
  "content": "string", "summary": "string",
  "condition": {}, "valid_from": null, "valid_to": null,
  "provenance_class": "user_stated|external_observed|model_inferred",
  "evidence": [{"event_id":"...","span":[0,0]}],
  "origin": "sync_user | tool_call | async_worker | import | dreaming",
  "expected_row_version": null,
  "idem_key": "..."
}
```

`provenance_class` 与 `origin` 由 **Harness 判定并覆盖**，不信任模型自报。

## 6.3 同步路径

### 6.3.1 触发

1. 用户自然语言："记住…/以后…/不对，应该是…/忘掉…"，由意图识别判定。
2. UI 记忆中心的手动编辑。
3. Agent 调用 `memory_write` 且上一轮用户消息包含明确保存意图（Harness 比对）。

### 6.3.2 流程

```
1. 意图解析 → WriteIntent
2. Policy 检查（actor、scope、purpose、role）
3. 敏感过滤（block 时直接反馈用户原因）
4. 规范化、计算 content_hash / idem_key
5. BEGIN IMMEDIATE
   5.1 Tombstone/抑制名单检查（命中则拒绝，除非用户明确重新要求）
   5.2 幂等检查 idem_key
   5.3 冲突检测与裁决（6.5）
   5.4 写 memory_record / memory_version / evidence_link / memory_edge
   5.5 涉及 L0：bump l0_version；记录 snapshot 失效事件
   5.6 INSERT task_queue（index_upsert / markdown_render / snapshot_refresh）
   5.7 INSERT audit_log
6. COMMIT
7. 返回 {record_id, version, status, conflicts?}
8. Harness：必要时追加 memory_delta
```

### 6.3.3 同步路径 SLA

* 不含 LLM 调用时 P95 < 30ms；若需 LLM 做意图/冲突判定，在**事务外**先完成，事务内只做确定性裁决。
* 不等待索引：提交后 `memory_read` 立即可见（读主库）。

## 6.4 异步路径

### 6.4.1 触发条件

* 会话结束 / 空闲 > T 分钟 / 新增消息超过 N 条；
* 必须具备 `cross_session` 用途授权与留存授权。

### 6.4.2 流程

```
Session 事件 → enqueue extract_session (dedupe_key = session_id:watermark)
Worker lease → 授权复核 → 读取 cursor 之后的增量事件 → 第 4 章准入流水线
→ 对每个候选：路由(create/update/confirm) → 冲突裁决
→ 事务：Tombstone 复核 + 授权复核 + 写入 + 推进 cursor + 入队索引任务
```

### 6.4.3 批量与事务切分

* 每个会话增量一次事务；候选之间**独立裁决**，但同一事务提交，保证游标与结果原子。
* 单事务写入条数上限（如 50），超限切分并保证游标仅推进到已提交部分。

## 6.5 冲突检测与裁决

### 6.5.1 冲突识别键

```
conflict_key = (scope, subject, attribute)
判定冲突 = 同键 ∧ 条件(condition)有重叠 ∧ 有效时间(valid_*)有重叠 ∧ 内容语义不一致
```

条件不同（如开发/生产环境）不视为冲突，**共存**。

### 6.5.2 裁决顺序

| 序 | 规则 | 结果 |
|---|---|---|
| 1 | 用户显式更正（user_stated；同步或异步），且证据时间不早于现有版本 | 新版本胜出 |
| 2 | 来源等级：user_stated > external(high) > external(low) > model_inferred | 高者胜出 |
| 3 | 证据质量：独立证据组数、证据新鲜度 | 强者胜出 |
| 4 | 时间：更晚的 valid_from（不得覆盖更高来源等级） | 新者胜出 |
| 5 | 仍无法裁决 | 保留双方，状态 `disputed`，建立 `conflicts_with` |

> 同级 `user_stated` 时，**用户最新明确陈述优先于“证据组数”**；证据组数只用于推断/外部来源的裁决。迟到抽取的旧用户陈述（`evidence_time` 早于现有版本）不得覆盖新陈述。新事实替代旧事实（非更正）时，自动闭合旧版本的 `valid_to = 新版本 valid_from`。

### 6.5.3 伪代码

```text
def resolve(existing, incoming):
    if incoming.prov == 'user_stated':
        if incoming.evidence_time >= existing.evidence_time:   # 迟到抽取的旧陈述不得覆盖新陈述
            return Supersede(existing, incoming)
        return Reject(incoming, 'stale_user_statement')
    if rank(incoming.prov, incoming.trust) != rank(existing.prov, existing.trust):
        return Supersede(existing, incoming) if rank(incoming) > rank(existing) else Reject(incoming, 'lower_rank')
    ev_in, ev_ex = independent_groups(incoming), independent_groups(existing)
    if ev_in != ev_ex:
        return Supersede(existing, incoming) if ev_in > ev_ex else Reject(incoming, 'weaker_evidence')
    if incoming.valid_from and existing.valid_from and incoming.valid_from > existing.valid_from:
        return Supersede(existing, incoming)
    return Dispute(existing, incoming)           # 两个 record 并存，各自一个 current version
```

> `Dispute(existing, incoming)` 的语义是“existing record 与 incoming **新建 record** 就同一 `(scope, subject, attribute)` 存在未裁决冲突”，不是在同一 record 内保留两个 current version。每条争议 record 各自只有一个 `tx_to IS NULL` 版本；两 record 通过 `conflicts_with` 或 `dispute_group` 关联。`memory_confirm(record_id, version)` 用于选定胜者。

### 6.5.4 Supersede 的数据变化

```
旧版本：tx_to = now；record.status 保持 active（仅当整条 record 被另一条 record 取代时才置 superseded）
新版本：version = old+1；supersedes = 'rid:old'；tx_from = now；tx_to = NULL
record：current_version = new；row_version += 1；updated_at = now
evidence：新版本默认复制旧版本的 evidence_link（保留）
```

> 若 incoming 是同一 record 的新内容，Supersede 产生新版本（record 仍 active）；若 incoming 是新建 record，则旧 record 置 superseded 并写 `merged_into`。

### 6.5.5 Dispute 的后续

* 检索时同时返回争议双方并附 `flags=['disputed']`；
* Agent 应在合适时机向用户确认，确认结果以 `user_stated` 写入，自动结束争议；
* 超过 `dispute_ttl` 仍未解决 → Reflection 任务尝试回溯证据裁决。

## 6.6 并发控制

| 机制 | 作用 |
|---|---|
| 单写者 + `BEGIN IMMEDIATE` | 串行化写，避免写偏斜 |
| 幂等键 | 重复提交返回既有结果 |
| 乐观锁 `row_version` | 更新时 `WHERE id=? AND row_version=?`，0 行 → `CONFLICT` |
| 唯一约束 | `idem_key`、`(type,dedupe_key)` |

```sql
UPDATE memory_record
SET current_version=:nv, status=:st, row_version=row_version+1, updated_at=:now
WHERE id=:id AND row_version=:expected;      -- changes()==0 → 重读后重试（≤3 次）
```

幂等键构成：`sha256(scope | subject | attribute | normalize(content) | sorted(evidence_event_ids) | op)`。

> `memory_record.idem_key UNIQUE` 只承担 create 的幂等；update/confirm/forget/restore 的幂等由 `idempotency(key, request_hash, result_json, expires_at)` 表承担（附录 D.5/D.6）。同一 key 携带不同 payload 返回 `IDEMPOTENCY_MISMATCH`，不得静默复用旧结果。

## 6.7 Frozen Snapshot 机制

### 6.7.1 目的

会话内保持 L0 提示词**前缀稳定**（复用 Prompt Cache），同时让关键变更可传达，且删除/撤权必须真正生效。

### 6.7.2 规则

```
会话开始：snapshot = render_L0(policy 过滤, epoch=E) → 冻结，记录 snapshot_epoch=E
会话中：
  · 记忆写入：仅持久化，不改前缀
  · 需让模型感知的变化：追加 <memory_delta>（尾部增量，不破坏前缀缓存）
强制重建条件（下一次模型调用前）：
  ① 删除/撤权/隔离（policy_epoch 变化，或 status=quarantined）  ← 必须重建，不能只靠 delta 声明作废
  ② 受影响条目位于冻结前缀且为更正/争议（累计 delta 超阈值）
  ③ 上下文压缩/摘要时机（顺带重建）
  ④ sensitivity 升级为 high / 项目或 Scope 切换 / Skill active 版本变化
  ⑤ 任何①类变化还必须对历史工具结果做 span redaction（见附录 D.4）
```

### 6.7.3 为什么撤权不能用 delta

被撤权的内容**已在上下文中**，追加"请忽略该条"无法保证模型遗忘，且违反"撤权即时生效"。必须重建不含该内容的上下文。

### 6.7.4 memory_delta 格式

```
<memory_delta since_epoch="42" seq="3">
- [P-017] 已更正：回复语言偏好由「中文」改为「中英双语」。
- [X-031] 新增：评审时优先检查事务边界。
</memory_delta>
```

删除类变化**不进入 delta**，而触发重建（见 6.7.2 ①）。

delta 条目与 `<memory_core>` 同 ID 时，delta 优先；模板必须显式声明这一点，避免模型继续采用冻结前缀中的旧值。

### 6.7.5 重建成本控制

* 重建会使 Prompt Cache 失效：仅在强制条件下发生；
* 非强制变更累计到阈值（默认 5 条或 400 tokens）再合并重建；
* 重建时保持条目顺序稳定（按 ID 稳定排序区块内），减少与旧前缀的差异。

## 6.8 读取一致性

* 同步提交后，新读取开启新读事务，读到最新版本。
* 索引延迟窗口内的"近期写入补充召回"：对 `tx_from > last_indexed_watermark` 的记录做小范围主库扫描（关键词匹配 + 精确字段），合并入结果。
* 过时索引命中：回表替换为当前版本或丢弃，**绝不**将过时版本作为当前事实返回。

## 6.9 工具接口

```
memory_write(kind, content, scope?, subject?, attribute?, condition?, pin?, evidence_event_ids?)
  -> { record_id, version, status, conflicts?: [...] }
memory_update(record_id, patch, expected_row_version)
  -> { record_id, version, status }
memory_forget(target:{record_id|query|scope|session}, mode:"soft"|"hard")
  -> { tombstone_id, affected, cleanup_state }
memory_confirm(record_id)         -- 用户确认，candidate→active
```

模型调用写工具时的 Harness 规则：

| 情形 | 落库状态 |
|---|---|
| 紧随用户明确保存指令 | user_stated, active |
| 用户未明确要求 | model_inferred, candidate |
| 触发于外部/工具内容之后 | external_observed, candidate；且开启注入检测 |

> **内容 grounding 硬规则**：模型调用 `memory_write` 时，若写入内容无法在“触发本轮保存意图的用户消息”中定位到逐字/高相似证据 span，则不得标为 `user_stated`/`active`，只能 `candidate`（或按来源标 `external_observed`）。仅“上一轮包含保存意图”不足以授权写入任意内容。

## 6.10 错误与重试

| 错误 | 含义 | 客户端处理 |
|---|---|---|
| CONFLICT | 乐观锁失败 | 重读后重试（≤3） |
| DENIED | 权限/授权不足 | 不重试，提示 |
| BLOCKED_SENSITIVE | 敏感过滤拦截 | 反馈用户 |
| SUPPRESSED | 命中抑制名单（曾被删除） | 提示用户确认是否重新记住 |
| DUPLICATE | 幂等命中 | 返回既有记录 |
| BUDGET_EXCEEDED | L0 预算不足（置顶时） | 提示取舍 |
