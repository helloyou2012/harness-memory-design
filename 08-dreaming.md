# 08 后台记忆整合（Dreaming）

> 状态迁移、有效使用埋点与批次回滚的权威语义见[附录 D](appendix-d-state-lifecycle.md)；本章与附录 D 冲突时，以附录 D 为准。

## 8.1 目标

借鉴 Sleep-time Compute，在空闲时异步整理、校正、进化记忆，保持记忆**精炼、准确、可用**，同时避免自我强化与成本失控。

## 8.2 任务总览

| 任务 | 触发 | 目的 | 输出 |
|---|---|---|---|
| Consolidation | 新增量/阈值/定时 | 合并重复、整理关联 | 新版本 + `merged_into` |
| Reflection | 低置信/争议/被纠正/定时 | 回溯证据，修正错误归纳 | 修正版本或降级 |
| Promotion | 定时/L0 有余量 | 稳定高价值记忆晋升 L0 | `layer=L0` |
| Demotion | L0 超预算/长期未用 | 低价值移出 L0 | `layer=L1` |
| Tag Normalize | 定时 | 主题标签规范化 | 导航索引更新 |
| Staleness Scan | 定时 | 标记久未确认/过期 | `flags=stale` 或 `invalidated` |

## 8.3 架构

```
Cron/阈值/事务内入队 ─► task_queue ─► Worker 池（lease）
                                         ├─ 读取增量（cursor）
                                         ├─ 取证据/上下文（读事务）
                                         ├─ LLM 调用（事务外）
                                         ├─ 规则复核
                                         └─ 提交（Tombstone/授权复核 + 写入 + cursor 推进）
```

## 8.4 任务队列

### 8.4.1 任务类型与优先级

| 优先级 | 类型 |
|---|---|
| P0 | `tombstone_cleanup`、`index_delete` |
| P1 | `index_upsert`、`snapshot_refresh`、`markdown_render` |
| P2 | `extract_session` |
| P3 | `consolidate_scope`、`reflect_record`、`promote_scan`、`demote_scan` |
| P4 | `skill_extract`、`embed_rebuild`、`tag_normalize` |

### 8.4.2 租约与重试

```sql
-- 领取（原子）
UPDATE task_queue SET state='leased', lease_until=:now+:lease, attempts=attempts+1
WHERE id = (SELECT id FROM task_queue
            WHERE state='ready' AND run_after<=:now
            ORDER BY priority, id LIMIT 1)
RETURNING *;
-- 回收过期租约
UPDATE task_queue SET state='ready' WHERE state='leased' AND lease_until<:now;
```

* 重试退避：`run_after = now + base·2^attempts + jitter`，`attempts ≥ max_attempts` → `dead`，告警并保留现场。
* `complete/fail` 必须携带 `lease_token`；租约回收后旧 token 的提交应拒绝，防止僵尸 Worker 双写。
* 处理函数**必须幂等**（由 `idem_key`、`content_hash`、版本号保障）。

### 8.4.3 去重与合并

`dedupe_key` 使同一 Scope 的 `consolidate_scope` 在排队/运行期只存在一个；后续触发合并入该任务（更新其 `payload.hint`）。

## 8.5 增量游标

```
worker_cursor(name='consolidate:<scope>', cursor='<tx_from|rowid>')
```

* 只处理 cursor 之后的变更；**游标推进与处理结果在同一事务**。
* 崩溃后从上一次游标继续，天然幂等。
* 全量扫描仅用于：索引重建、Embedding 升级、策略大改、迁移。
* 游标推进必须单调：`cursor = MAX(cursor, new_cursor)`；旧 Worker 不得回退游标。

## 8.6 Consolidation（合并）

### 8.6.1 流程

```
1. 取游标后受影响的 Scope 与记录集合 S
2. 聚类：先 (subject, attribute) 精确分组；再在 Scope 内按向量近邻（≥0.88）+ 标签聚簇
3. 每个簇（≥2 条）：LLM 生成合并建议 {keep, merged_content, conflicts, drop[]}
4. 规则复核（见 8.6.2）
5. 事务提交：新版本 + merged_into 边 + 旧记录 superseded + 入队索引/快照任务
```

### 8.6.2 复核规则（硬约束，代码执行）

| 规则 | 说明 |
|---|---|
| 不提升来源等级 | 合并结果的 provenance = 构成中**最低**等级；user_stated 部分的证据单独保留 |
| 证据并集 | 保留所有来源 evidence 与 independence_group |
| 不跨 Scope 合并 | 除非显式策略 |
| 权限取交集 | 合并结果权限 = 各来源权限交集（最严格） |
| 内容不得新增事实 | 合并文本中的断言必须能在来源文本中找到支撑（可用 LLM 校验 + 字面覆盖率） |
| 冲突不吞并 | 簇内存在互斥取值 → 保持 `disputed`，不强行合并 |

> 合并时优先保留 `user_stated` 记录作为 canonical record，其他来源作为证据/别名并入。若只能新建合并记录，其 provenance 取最低，但必须保留 `user_stated` 原文与证据，且不能因合并丢失“是否可进 L0”所需的来源信息。

### 8.6.3 合并建议 Schema

```json
{ "cluster_id":"c1", "action":"merge|keep_separate|dispute",
  "keep_id":"F-102", "drop_ids":["F-088"],
  "merged_content":"...", "rationale":"...",
  "unsupported_claims":[] }
```

`unsupported_claims` 非空 → 拒绝合并并记录。

## 8.7 Reflection（反思）

### 8.7.1 选取对象

低置信度；`disputed`；被用户更正过 ≥ 2 次的属性；candidate 超过半 TTL；被频繁引用但从未确认。

### 8.7.2 流程

```
1. 读取记忆及其 evidence_link → 取 L2 片段（仅限授权内、未 tombstoned）
2. LLM 在"仅依据证据"约束下判定：supports | contradicts | insufficient
3. 结果：
   supports      → confidence↑，last_confirmed_at=now，candidate 可升 active
   contradicts   → 生成修正版本（或标 invalidated），关联证据
   insufficient  → 降级为 candidate 或标 stale，并建议向用户确认
4. 若证据已被 Tombstone：记忆失去支撑 → 降级/标待删，按策略处理
5. **user_stated 护栏**：`contradicts` 不得仅凭模型判断把 `user_stated` 降级或标 invalidated；必须由用户确认，或有权威外部证据并标记 disputed。模型只能提出“待用户确认”的建议。
```

### 8.7.3 反思防幻觉

* 提示词只提供证据片段，不提供原记忆文本之外的先验；
* 判定必须引用片段 ID；引用不存在则判定无效；
* 对高影响变更（影响 L0 条目）需**双次独立判定一致**才提交。

## 8.8 Promotion（晋升）

```
promote(r) ⇔
    r.status='active'
  ∧ r.provenance ∈ {user_stated, 已验证推断}
  ∧ r.sensitivity ≠ 'high'
  ∧ independent_groups(r) ≥ N                    # 按 independence_group 去重
  ∧ cross_session_reuse(r) ≥ M                   # 不同会话/任务中被"有效使用"
  ∧ stable_days(r) ≥ T                           # 近 T 天未被更正/冲突
  ∧ net_benefit(r) > 0                           # 预期收益 > Token 成本
  ∧ L0 预算内可容纳（或可替换更低优先级条目）
```

`net_benefit = reuse_rate × avg_saved_tokens − token_cost`。

**注意**：晋升依据"证据支持 + 复用需求"，**不是**单纯召回次数。

## 8.9 Demotion（降级）

触发：L0 超预算；条目 `T_idle` 天无有效使用；被新版本替代；用户取消置顶；敏感度升级。

动作：`layer: L0→L1`，保留 ID；导航索引补主题入口；记录 `demoted_at` 防止短期内反复晋升（冷却期 `cooldown_days`）。

## 8.10 "有效使用"信号

只将下列视为使用信号：

1. Agent 回复/决策中显式引用记忆 ID；
2. 用户确认/采纳；
3. 任务成功后回溯认定与该记忆相关。

**单纯被注入 L0 或被检索返回不计入使用**，避免"越被展示越重要"的自强化。

> 上述信号需要 `memory_usage` 埋点与 Agent 输出中的 ID 引用解析（附录 C.7 第 8 条 / D.6）；没有埋点时 `cross_session_reuse` 恒为 0，晋升条件无法满足。

## 8.11 防召回反馈环

### 8.11.1 问题

记忆被注入会话 → 会话内容被抽取为"新证据" → 置信度自增 → 更频繁注入。

### 8.11.2 对策

| 措施 | 做法 |
|---|---|
| 注入区排除 | `injected_region=1` 的事件不参与抽取 |
| Provenance Tracking | 证据带 `independence_group`；由某记忆衍生的内容继承该记忆的 group |
| 独立计数 | 置信度/晋升按 **group 数**统计，同源重复仅刷新 `last_confirmed_at` |
| 引用剥离 | 抽取前移除 `<memory_core>`/`<memory_result>` 块 |
| 回声检测 | 新候选与现有记忆近乎一致且证据全落在注入区附近 → 视为回声，丢弃 |

### 8.11.3 independence_group 生成

```
group = hash( source_identity | derived_from_group_if_any )
# source_identity:
#   user_stated        → user:<uid>（可选再拼 subject|attribute）
#   external_observed  → normalized_url | document_id | tool:<tool>+resource_id
#   model_inferred     → 继承其证据来源的 group（无来源则 parent_group）
# 禁止把 session_id / session_origin 放入 group

同一网页/同一文档/同一用户在不同会话的复述 → 同一 group，不得计为独立证据
```

## 8.12 事务与容错

* 记忆变更与队列操作同事务（Outbox）。
* LLM 调用**绝不**在写事务内。
* 提交前复核（事务内）：源事件/记忆未 tombstoned；Scope 授权仍有效（`policy_epoch` 未变或仍满足）；目标记录 `row_version` 未变。任一不满足 → 放弃本次提交，任务标 `skipped`。
* Worker 异常退出 → 租约过期 → 重领 → 从游标恢复。

```text
def commit_dreaming(plan):
    with write_tx() as tx:                                    # BEGIN IMMEDIATE
        if tx.any_tombstoned(plan.source_ids): return Skip('tombstoned')
        if not policy.still_valid(plan.actor, plan.scope, plan.epoch): return Skip('revoked')
        if tx.row_version(plan.target) != plan.expected_rv: return Retry()
        tx.apply(plan.changes); tx.advance_cursor(plan.cursor)
        tx.enqueue('index_upsert', ...); tx.enqueue('snapshot_refresh', ...)
```

## 8.13 资源与成本控制

| 控制 | 默认 |
|---|---|
| 每 Scope 并发整合任务 | 1 |
| 日 LLM token 预算 | 可配置，用尽则暂停 P3/P4 |
| 单次变更条数上限 | 50（超限分批） |
| 空闲检测 | 主会话活跃时降低 Worker 优先级/暂停 LLM 密集任务 |
| 成本熔断 | 连续失败或成本异常 → 暂停并告警 |

## 8.14 调度策略

| 任务 | 周期 |
|---|---|
| consolidate_scope | 增量触发 + 每日一次兜底 |
| reflect_record | 每日（夜间空闲） |
| promote_scan / demote_scan | 每日 / L0 超预算即时 |
| staleness_scan | 每周 |
| tag_normalize | 每周 |

## 8.15 可观测与回滚

* 每次 Dreaming 变更生成 `change_batch_id`，记录前后版本；
* 支持按批次**回滚**（以新版本恢复旧内容，保持 append-only）；
* 指标：合并/晋升/降级数量、被用户更正比例（衡量整合质量）、成本、失败率。

> 批次计划、前后版本与回滚状态存 `change_batch` 表（附录 D.6/B.3）；`memory_version.change_batch_id` 只是关联键。
