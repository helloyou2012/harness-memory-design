# 09 时序记忆与遗忘（Temporal Memory & Forgetting）

> 删除传播、软删除恢复、epoch 与 suppression 的权威语义见[附录 D](appendix-d-state-lifecycle.md)；本章与附录 D 冲突时，以附录 D 为准。

## 9.1 目标

1. 处理知识随时间演进：区分"事实何时为真"与"系统何时知道"。
2. 实现安全合规的删除：**同步阻断、异步清理、并发不复活**。

## 9.2 双时态模型（Bitemporal）

参考 Zep / Graphiti 的时序知识思想。

| 时态 | 字段 | 含义 | 示例 |
|---|---|---|---|
| Valid Time | `valid_from`, `valid_to` | 事实在现实中成立的区间 | "2024-03 至 2025-08 任职 A 公司" |
| Transaction Time | `tx_from`, `tx_to` | 系统持有该版本的区间 | "2025-09 录入；2026-01 被更正" |

### 9.2.1 四种典型变更

| 场景 | valid 区间 | tx 区间 | 做法 |
|---|---|---|---|
| 新事实替代旧事实（用户换工作） | 旧：`valid_to=换岗日`；新：`valid_from=换岗日` | 新增版本，旧版 `tx_to=now` 或保持（视是否错误） | 旧版标 `invalidated`（现实结束），新版 active |
| 更正录入错误 | 沿用**正确**的 valid | 旧版 `tx_to=now`，新版 `tx_from=now` | `supersedes` 指向旧版；`change_reason=correct` |
| 事实自然到期 | 设置 `valid_to` | 不变 | 状态转 `invalidated`（或 TTL 自动） |
| 补录历史事实 | 填写过去的 valid 区间 | `tx_from=now` | 不影响当前版本，仅可被历史查询命中 |

## 9.3 版本演进

* 版本不可变，append-only；任何"修改"都产生新版本。
* `supersedes` 形成版本链，可沿链追溯演进。
* 版本链完整性约束：同一 record 在任意时刻 `tx_to IS NULL` 的版本**至多一个**（触发器或事务内断言保证）。

```sql
-- 完整性断言（写事务内执行）
SELECT COUNT(*) FROM memory_version WHERE record_id=:id AND tx_to IS NULL;   -- 必须 = 1
```

## 9.4 时点查询

```sql
-- (a) 当前认知
SELECT * FROM memory_version WHERE record_id=:id AND tx_to IS NULL;

-- (b) 过去某时点系统"认为"的事实（as_of_tx）
SELECT * FROM memory_version
WHERE record_id=:id AND tx_from <= :t AND (tx_to IS NULL OR tx_to > :t);

-- (c) 现实中某时间有效的事实（as_of_valid），基于当前认知
SELECT * FROM memory_version
WHERE record_id=:id AND tx_to IS NULL
  AND (valid_from IS NULL OR valid_from <= :t) AND (valid_to IS NULL OR valid_to > :t);

-- (d) 双时态：当时系统认为的、在 t_valid 有效的事实
SELECT * FROM memory_version
WHERE record_id=:id AND tx_from <= :t_tx AND (tx_to IS NULL OR tx_to > :t_tx)
  AND (valid_from IS NULL OR valid_from <= :t_valid) AND (valid_to IS NULL OR valid_to > :t_valid);
```

### 9.4.1 关键约束：时态不影响权限

时态参数只选择**事实版本**。访问权限、用途授权、删除状态**始终以当前读取时刻**为准：

* 即使查询"去年的认知"，若该记忆现已被撤权/Tombstone，同样不可见；
* 授权现已撤销的用途，不能通过"回到过去"绕过。

## 9.5 衰减与失效

| 机制 | 作用 | 改变事实有效性？ | 实现 |
|---|---|---|---|
| Decay | 降低检索优先级 | 否 | `recency=exp(-λ_kind·Δt)`；仅影响排序 |
| Invalidation | 事实不再成立 | **是** | 设置 `valid_to` 或状态 `invalidated` |

| kind | λ（每天） | 说明 |
|---|---|---|
| preference / identity | ~0 或极小 | 稳定，不应因时间被遗忘 |
| decision / domain | 0.002 | 缓慢 |
| experience | 0.005 | 中等 |
| 临时状态（如"本周在做 X"） | 0.1 + TTL | 通过 `valid_to` 到期 |

触发 Invalidation 的来源：用户更正、Reflection、规则（项目归档、Scope 失效）、TTL 到期。

## 9.6 Tombstone 删除机制

### 9.6.1 删除对象与范围

| target_type | 含义 | 传播范围 |
|---|---|---|
| record | 单条记忆 | 全部版本、证据链接、索引、视图、缓存、派生记忆 |
| raw_event | 单个原始事件 | 依赖该事件的 evidence → 记忆降级/删除 |
| session | 整个会话 | 其全部 raw_event 与由此仅有证据支撑的记忆 |
| scope | 某 Scope 全部 | 该 Scope 下一切记忆、索引、视图 |
| user | 用户全部数据 | 以上全部 + 授权与审计（审计保留最小行） |

### 9.6.2 阶段一：同步阻断

```sql
BEGIN IMMEDIATE;
  INSERT INTO tombstone(id,target_type,target_id,mode,requested_by,created_at,recover_until,cleanup_state) VALUES(...);

  -- 1) 派生闭包：direct_ids 出发，沿 derived_from 反向（dst=源）递归
  WITH RECURSIVE affected(id) AS (
    SELECT id FROM memory_record WHERE id IN (:direct_ids)
    UNION
    SELECT e.src FROM memory_edge e JOIN affected a ON e.dst=a.id
     WHERE e.rel='derived_from'
  )
  UPDATE memory_record
     SET status='tombstoned', updated_at=:now, row_version=row_version+1
   WHERE id IN (SELECT id FROM affected);

  -- 2) raw_event 目标：先由 evidence_link 反查受影响 record，再纳入 affected 闭包
  -- 3) session 目标：先展开 raw_event(session_id)，再执行 2)
  -- 4) scope/user 目标：展开 record/event 集合，并收集所有受影响 scope
  UPDATE raw_event SET tombstoned=1 WHERE id IN (:event_ids);

  INSERT OR IGNORE INTO suppression(fingerprint,scope_type,scope_id,created_at,tombstone_id) VALUES(...);
  UPDATE policy_epoch
     SET epoch=epoch+1, updated_at=:now
   WHERE (scope_type, scope_id) IN (VALUES (:t1,:i1), (:t2,:i2) /* ... 所有受影响 scope */);
  INSERT INTO task_queue(type,payload,dedupe_key,priority,run_after,created_at) VALUES('tombstone_cleanup',:tid,:tid,0,:now,:now);
  INSERT INTO audit_log(...);
COMMIT;
```

> `raw_event` / `session` / `scope` / `user` 目标必须先解析为 `(R=record 集合, E=raw_event 集合, S=scope 集合)`，再执行上述事务；`:direct_ids` 不能只理解为 record ID。完整 target 解析、派生闭包、epoch 批量更新与 suppression 规则见附录 D.3。

提交后：新读取不返回；Harness 使快照/文件视图/检索缓存失效，下一次模型调用前重建上下文。

### 9.6.3 阶段二：异步清理（`tombstone_cleanup`）

| 步骤 | 对象 | 说明 |
|---|---|---|
| 1 | FTS5 / sqlite-vec | 删除对应 rowid（`index_meta` 同步清除） |
| 2 | Markdown 视图 / 导出文件 | 删除或重渲染不含该内容的视图 |
| 3 | 缓存 | 检索缓存、L0 缓存、Embedding 缓存 |
| 4 | 派生数据 | 含该来源的合并记忆/摘要/Skill：重生成或下线；无法证明脱敏的 Skill 下线 |
| 5 | 内容本体 | `memory_version.content/summary` 置空或物理删除；`evidence_link` 删除；L2 片段按策略物理删除（`mode=hard`） |
| 6 | 最小审计 | 保留 tombstone 行（ID、时间、操作者、范围，**不含内容**） |
| 7 | 备份残留 | 记录于残留清单，随备份轮转过期；严格合规下用"加密备份 + 密钥销毁" |

清理任务**分阶段幂等**，进度写入 `cleanup_progress`（JSON），失败重试；全部完成后 `cleanup_state='done'`。

### 9.6.4 删除覆盖范围声明

删除覆盖：记忆本体、全部版本、关联摘要、原始证据片段、索引、缓存、派生数据；备份受轮转策略约束（对外披露）。

## 9.7 并发防护：防止"旧任务在删除后以新 ID 写回"

### 9.7.1 场景

```
T1  Worker 读取源事件 E，开始 LLM 抽取（事务外）
T2  用户删除包含 E 的会话 → Tombstone 提交
T3  Worker 抽取完成，准备提交新记忆（新 ID）
```

若无防护，T3 会把已删除内容"复活"。

### 9.7.2 三道防线

| 防线 | 位置 | 做法 |
|---|---|---|
| ① 读取期校验 | 提取阶段 | 读取源时跳过 `tombstoned` 事件 |
| ② 提交期同事务校验 | **提交事务内** | `BEGIN IMMEDIATE` 后重新校验：源事件/记忆未 tombstoned；Scope 授权仍有效；`policy_epoch` 未变化或仍满足 |
| ③ 抑制名单 | 写入前 | 与 `suppression.fingerprint` 比对，命中拒绝（除非用户明确重新要求） |

**关键**：校验与写入必须在**同一事务**完成；不得"事务外校验、事务外写入"，否则存在 TOCTOU 窗口。

```text
def commit_extracted(plan):
    with write_tx() as tx:                         # 同一 BEGIN IMMEDIATE
        if tx.any_tombstoned(plan.source_event_ids): return Skip('source_deleted')
        if not policy.valid(plan.actor, plan.scope, since_epoch=plan.epoch): return Skip('revoked')
        for c in plan.candidates:
            if tx.suppressed(fingerprint(c)): continue
            tx.insert_memory(c)
        tx.advance_cursor(plan.cursor)
```

### 9.7.3 内容指纹

```
fingerprint = HMAC(salt, sha256(scope | subject | attribute | normalize(content)))
```

只存不可逆指纹；对"语义近似"的复活：使用近似指纹（SimHash）或向量近邻校验（阈值保守），命中则进入人工确认流程而非静默写入。

## 9.8 撤权与授权变更

| 事件 | 动作 |
|---|---|
| 撤销留存授权 | 该范围 L2 按 `on_revoke` 删除；依赖其的记忆降级/删除 |
| 撤销用途授权 | 该用途派生的记忆停用或删除；`policy_epoch++` |
| 角色解绑 | 立即失去该 Scope 读写；缓存/快照失效 |
| 项目归档 | Scope 内记忆置 `invalidated` 或按策略删除 |

## 9.9 用户可见的遗忘接口

```
memory_forget(target, mode)
  target: {record_id} | {query, scope} | {session_id} | {scope} | {all:true}
  mode:   soft（阻断读取，保留可恢复期） | hard（阻断 + 清理完成才确认）
-> { tombstone_id, affected_count, cleanup_state }
```

* `soft`：保留 N 天恢复窗口（可选）；窗口内可 `memory_restore`，到期自动转 hard。
* `hard`：直接进入清理；完成后回执"已彻底删除（备份将于 X 天内自然过期）"。
* 批量删除（query/scope/all）**必须二次确认**并展示影响范围预览。

### 9.9.1 软删除/恢复生命周期

1. `soft` 提交：写 tombstone（`recover_until=now+window`），`record.status='tombstoned'`，保存 `status_before_tombstone`，写 suppression（带 `tombstone_id`），`policy_epoch++`；**不立即清理内容**。
2. `recover_until` 前：`memory_restore` 仅允许 record 级；事务内恢复 `status_before_tombstone`/`current_version`/evidence，删除对应 suppression，置 `tombstone.cleanup_state='restored'`，入队 `index_upsert`，`policy_epoch++`。
3. 到期：调度 `soft_delete_expire` 将 mode 转 hard，入队 `tombstone_cleanup`；清理完成才回执“已彻底删除”。
4. `hard`：立即清理；不可 restore。session/scope/user 级删除默认 hard/不可恢复。

## 9.10 保留期与自动过期

| 数据 | 默认保留 | 过期动作 |
|---|---|---|
| raw_event (L2) | 90 天 | 物理删除；若为某记忆**唯一证据**则该记忆降级 candidate 或标 `stale`（授权允许时保留最小证据摘要） |
| candidate | 30 天 | 未验证则丢弃 |
| TTL 记忆 | 到期 | `invalidated` |
| soft 删除恢复窗口 | 14 天 | 转 hard |
| audit_log | 365 天 | 归档/删除（不含正文） |

> 保留/撤权事件对派生记忆、Skill、审计的动作矩阵见附录 D.3.4；本节只给默认保留期。硬删除回执前必须 fsync 独立 tombstone 日志（见 9.11），否则 `synchronous=NORMAL` 下断电可能丢失最后删除事务。

## 9.11 备份与"复活"风险

备份恢复可能把已删除内容带回：

1. Tombstone 与抑制名单的**独立持久日志**（追加写，轻量，与主库分开存放，可更频繁同步）。
2. 恢复流程：先恢复主库 → **重放 tombstone 日志** → 校验无 `tombstoned` 遗漏 → 才开放服务。
3. 严格合规场景：备份加密，删除请求触发对应密钥版本销毁或重加密。

## 9.12 一致性验收用例

| 用例 | 期望 |
|---|---|
| 删除后立即 `memory_search` | 不返回，即使索引仍有 |
| 删除后立即 `memory_read` | `NotFound` |
| 删除后下一次模型调用 Prompt | 不含该内容（快照已重建） |
| 提取中删除 | 不会以新 ID 写回 |
| 清理中途崩溃 | 重启后继续，最终完成 |
| 备份恢复 | 已删除内容不复活 |
| 时点查询过去版本 | 已删除记忆仍不可见 |
