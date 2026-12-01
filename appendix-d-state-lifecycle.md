# 附录 D：状态、删除传播与生命周期矩阵

> 版本：v0.4 新增
> 定位：本附录是 03/06/07/08/09/10/12 章的**语义收敛层**。其他章节负责“为什么”，本附录负责“到底是什么状态、谁改、改完做什么”。
> 冲突处理：其他章节的文字与本附录冲突时，以本附录为准；本附录不替代各章的设计动机与背景说明。

## D.0 为什么需要这一章

原设计已经定义了状态、Tombstone、双时态、权限前置等机制，但以下语义分散在多章，容易出现实现分叉：

* `record.status` 与 `version` 生命周期混用：什么情况算“版本替代”，什么情况算“整条记录被替代”；
* 删除/撤权只写了直接对象，没有统一定义“派生闭包、证据反查、受影响 Scope、epoch 递增”；
* 软删除、恢复窗口、抑制名单、清理任务之间的状态没有闭环；
* “撤权后下一轮 Prompt 不含受限内容”只覆盖 L0，没有覆盖历史工具结果；
* 写接口的幂等只在 create 上成立，update/forget/restore 的重试语义不完整；
* L0 快照、检索缓存、索引水位的失效条件没有统一表。

本附录把这些跨章节语义收敛为四张矩阵和一组 DDL 增量：

1. **状态迁移与副作用矩阵**（D.2）
2. **删除/撤权传播矩阵**（D.3）
3. **上下文与缓存失效矩阵**（D.4）
4. **幂等与并发矩阵**（D.5）

---

## D.1 四层状态模型

### D.1.1 四层及其职责

| 层 | 载体 | 回答的问题 | 权威来源 |
|---|---|---|---|
| Record 生命周期 | `memory_record.status` | 这条记忆整体处于什么阶段 | SQLite 主库 |
| Version 生命周期 | `memory_version.tx_from/tx_to` | 当前内容是哪一版、历史版本是什么 | SQLite 主库 |
| 可见性/权限边界 | `tombstone`、`policy_epoch`、`quarantine` | 当前读取是否被阻断、缓存/快照是否失效 | SQLite 主库 + 新读事务 |
| 派生状态 | `index_meta`、`index_watermark`、`l0_version`、`embed_state` | 索引/快照/缓存是否追平 | 可重建派生物 |

**原则**：前两层决定“事实是什么”，第三层决定“现在能不能看”，第四层只决定“看得多快/多全”。任何一层都不得越权替代另一层。

### D.1.2 `memory_record.status` 的精确含义

| status | 含义 | current version | 默认检索 | L0 注入 | 可恢复 | 典型迁移 |
|---|---|---|---|---|---|---|
| `candidate` | 未验证候选 | 有且仅有一个 | 返回但标 `unverified` | 否 | — | → active / discarded / disputed |
| `active` | 已验证的当前事实 | 有且仅有一个 | 是 | 满足 layer/sensitivity 时可 | — | → active(新版本) / disputed / superseded / invalidated / quarantined / tombstoned |
| `disputed` | 与其他 record 存在未裁决冲突 | 有且仅有一个 | 返回并附冲突 | 否 | — | → active / superseded / invalidated |
| `superseded` | **整条 record** 被另一条 record 取代（合并/迁移） | 保留，供历史查询 | 仅 history 模式 | 否 | — | 历史态，不再迁移 |
| `invalidated` | 事实已失效（到期/规则/更正） | 保留，供历史查询 | 仅 history 模式 | 否 | — | 历史态，不再迁移 |
| `quarantined` | 安全隔离，等待人工审查 | 保留 | 否 | 否 | 仅 admin/auditor 元数据 | → 原状态（`status_before_quarantine`） |
| `tombstoned` | 已删除，清理中/已清理 | 保留或清理 | 否 | 否 | soft 窗口内可 restore | → 原状态（soft）/ 物理删除（hard） |

**关键区分（解决原 03/06 章的歧义）**：

1. **版本替代不等于 record 进入 `superseded`**。在同一 record 内 v1→v2（更正、反思、用户确认、合并内容）只关闭旧版本 `tx_to`，`record.status` 仍为 `active`。`superseded` 只用于“整条 record 被另一条 record 取代”，通过 `merged_into` 表达。
2. **`disputed` 是 record 间关系，不是同一 record 内两个 current version**。每条争议 record 各有一个 `tx_to IS NULL` 版本；冲突通过 `conflicts_with` 边或 `dispute_group` 关联。这样才与 `uq_ver_current`（INV-1）一致。
3. **`invalidated` 表示“事实不再成立”**，保留历史；不要用硬删除表达失效。`valid_to` 与 `status=invalidated` 可以同时存在：`valid_to` 是事实时间，`invalidated` 是系统认知。
4. **`quarantined` 释放必须回到 `status_before_quarantine`**；模型无权解除。
5. **`tombstoned` 的 soft restore 只允许 record 级**；session/scope/user 级删除默认 hard/不可恢复（见 D.3.5）。

### D.1.3 Version 生命周期

| 规则 | 说明 |
|---|---|
| append-only | 永不原地修改 `memory_version`；任何内容变化都新增版本 |
| 唯一 current | 每个 record 任意时刻恰有一个 `tx_to IS NULL` 版本（`uq_ver_current`） |
| `supersedes` | 存 `record_id:version`，指向被替代的版本；必须存在；如需 FK，拆成 `(supersedes_record_id, supersedes_version)` 两列 |
| 证据继承 | 新版本默认复制旧版本的 `evidence_link`；若更正明确替换证据，必须在新版本上写全量证据，不得出现“无证据的 current version” |
| `change_reason` | `create / correct / merge / reflect / user_confirm / import`；`merge` 只用于合并产生的新 canonical 版本 |
| 证据下限 | 每个 current version 至少 1 条 `evidence_link`，或 `change_reason=user_confirm` 且有对应的用户确认事件 |
| 历史查询 | 版本链沿 `supersedes` 可追溯；`as_of_tx` / `as_of_valid` 只选版本，不改变权限/删除状态（见 9.4.1） |

### D.1.4 条件、时态与等价判定

| 概念 | 规则 |
|---|---|
| `condition_json` | 键值对；`null`/缺失 = 通配；同一键的数组视为“任一匹配”（OR），不同键之间为 AND |
| 条件重叠 | 每个键：值相等，或任一方为通配；`when` 区间相交；`project`/`env`/`language` 精确匹配 |
| 时态区间 | `[valid_from, valid_to)` 半开；`null` 表示无界；`valid_to <= valid_from` 视为非法 |
| 冲突判定 | 同 `(scope, subject, attribute)` ∧ 条件重叠 ∧ valid 区间重叠 ∧ 语义不一致 |
| 语义等价 | `subject/attribute` 精确匹配 + `content` 向量相似 ≥ `τ_same`（默认 0.88）+ 规则复核；仅用于合并建议，不自动合并 |
| 标签 | `tags` 是主题导航，不参与冲突键；同义标签在 Tag Normalize 阶段归并 |

### D.1.5 可见性不是版本属性

`tombstoned` / `quarantined` 不写在 `memory_version` 上；它们通过 `memory_record.status` + `tombstone` 表表达。这样：

* 历史版本不会因为“当时未删除”而在删除后重新可见；
* 回表复核只需读 `record.status` 与 `tombstone`；
* 版本表保持不可变，不需要回写“已删除”标记。

---

## D.2 状态迁移与副作用矩阵

### D.2.1 业务状态迁移

| 迁移 | 触发与守卫 | record / version 动作 | 副作用与队列 |
|---|---|---|---|
| `(无) → candidate` | 准入通过但未验证；证据可定位 | 插入 record，插入 v1；`tx_from=now` | `index_upsert`、`markdown_render`、`audit`；不进 L0 |
| `(无) → active` | `user_stated`，或 external(high) 且规则允许 | 同上，`status=active` | 同上；若 `layer=L0` 则 `l0_version++` |
| `candidate → active` | 用户确认 / 独立证据组 ≥ N / Reflection 通过 | 更新 status、`last_confirmed_at`、`confidence`；不新增版本，除非内容变化 | `index_upsert`、`audit`；若进 L0 则 `l0_version++` + delta |
| `candidate → 丢弃` | 超过 `candidate_ttl_days` 或价值分低于下限 | 硬删除候选（可保留最小审计行）或 `status=invalidated`；按保留策略二选一 | `index_delete`、`audit`；不写 suppression（避免阻止用户以后重新表达） |
| `active → active`（新版本） | 更正 / 反思 / 合并 / 导入；`row_version` 匹配 | 旧版本 `tx_to=now`；新版本 `version+1`、`supersedes=old`、复制证据；`record.current_version=新`、`row_version+1` | `index_upsert`、`audit`；L0 条目变化则 `l0_version++` + delta/重建 |
| `active → disputed` | 同 `(scope, subject, attribute)`、条件与时间重叠、语义互斥，且无法裁决 | 保留双方 current version；写入 `conflicts_with` 或 `dispute_group`；两 record 都置 `disputed` | `index_upsert`（检索附冲突标记）、`audit`；不注入 L0 |
| `disputed → active` | 用户确认 / 权威外部证据 / Reflection 裁决 | 胜者 `status=active`；败者 `superseded` 或 `invalidated`；关闭争议组 | `index_upsert`、`audit`；胜者进 L0 时 `l0_version++` |
| `active → superseded` | 整条 record 被另一条 record 合并/迁移 | 旧 record `status=superseded`；current version 保留供 history；写 `merged_into` 边 | `index_delete`、`audit`；若原在 L0 则重建快照 |
| `active → invalidated` | `valid_to` 到期、规则失效、项目归档 | `status=invalidated`；current version 保留；可设置 `valid_to` | `index_delete` 或 `index_upsert`（按检索策略）、`audit`；原在 L0 则重建 |
| `disputed → invalidated/superseded` | 争议 TTL 到期且证据不足 | 关闭争议组；按规则置 invalidated/superseded | 同上 |

### D.2.2 安全/删除状态迁移

| 迁移 | 触发与守卫 | record / version 动作 | 副作用 |
|---|---|---|---|
| `任意 → quarantined` | 注入检测、异常检测、批量污染响应；admin/规则触发 | 保存 `status_before_quarantine`；`quarantined_at=now`；不删除版本 | `index_delete`、`policy_epoch++`、重建快照 + transcript redaction、`audit` |
| `quarantined → 原状态` | 仅 admin 人工放行；模型无权 | 恢复 `status_before_quarantine`；清空隔离字段 | `index_upsert`、`policy_epoch++`、重建快照、`audit` |
| `任意 → tombstoned` | 删除请求/撤权导致无法保留；Policy 通过 | 写 tombstone；`status=tombstoned`；保存 `status_before_tombstone`；所有版本隐藏 | `policy_epoch++`、写 suppression、入队 `tombstone_cleanup`、重建快照 + redaction、`audit` |
| `tombstoned → 原状态`（soft restore） | `mode=soft` 且 `now < recover_until`；仅 record 级 | 恢复 `status_before_tombstone`；清空删除字段；删除对应 suppression；`cleanup_state='restored'` | `policy_epoch++`、`index_upsert`、重建快照、`audit` |
| `tombstoned → 物理删除` | `mode=hard` 或 soft 到期；清理任务完成 | 内容置空/物理删除；保留最小 tombstone/audit 行 | `cleanup_state=done`、`audit`；不可 restore |

### D.2.3 副作用约定

1. **索引**：任何影响检索可见内容/状态的变化都必须入队 `index_upsert` 或 `index_delete`；索引更新与业务写入同事务入队（Outbox）。
2. **快照**：只有影响 L0 前缀、权限边界、隔离/删除的变化才触发重建；普通 L1 更正只失效检索缓存。
3. **epoch**：只有权限/可见性边界变化才 `policy_epoch++`（撤权、删除、隔离、sensitivity 升级为 high、角色变更）；普通内容更正用 `l0_version++` 或 delta，不 bump epoch。
4. **审计**：所有状态迁移写 `audit_log`，`meta` 只存决策信息，不含正文。
5. **版本号**：任何 record 级状态变化都 `row_version+1`，便于乐观锁与 CAS。

---

## D.3 删除/撤权传播矩阵

### D.3.1 目标解析：先把 target 变成集合

删除事务开始前，必须把 `target` 解析为三个集合：

```
R = 受影响 record 集合
E = 受影响 raw_event 集合
S = 受影响 scope 集合（用于 policy_epoch）
```

| target | 解析方式 |
|---|---|
| `record` | `R = {record_id}`；后续沿 `derived_from` 求闭包 |
| `raw_event` | `E = {event_id}`；`R = SELECT DISTINCT record_id FROM evidence_link WHERE raw_event_id IN (E)` |
| `session` | `E = SELECT id FROM raw_event WHERE session_id IN (:sessions)`；再按 raw_event 求 R；`S` 取 `session_scope` |
| `scope` | `R = SELECT id FROM memory_record WHERE (scope_type,scope_id)=...`；`E` 取 `session_scope` 对应会话的 raw_event；`S = {scope}` |
| `user` | `S =` 该用户拥有的所有 scope（user/project/team/agent 中 owner 为该用户的范围）；`R/E` 由 S 展开 |
| `grant` | 不直接删内容；按 `on_revoke` 对派生记忆执行 delete/deactivate；`S = grant 的 scope` |
| `role` | 不删内容；`S = role 绑定的 scope`；快照/缓存失效 |
| `skill` | 由 `derived_from` 触发复核；不进入 memory tombstone 传播 |

**注意**：`raw_event` 删除不等于删除由它支撑的记忆。若某记忆还有其它证据，应保留记忆并重算置信度；只有“证据全部失效”时才降级/失效该记忆。

### D.3.2 派生闭包（递归 CTE）

`memory_edge.derived_from` 的方向是“派生 → 源”（`src=派生`，`dst=源`）。删除源时，要反向找 `src`：

```sql
WITH RECURSIVE affected(id) AS (
  SELECT id FROM memory_record WHERE id IN (:direct_ids)
  UNION
  SELECT e.src
  FROM memory_edge e
  JOIN affected a ON e.dst = a.id
  WHERE e.rel = 'derived_from'
)
SELECT id FROM affected;
```

`merged_into` 不是派生闭包：合并后的 record 是否下线，取决于它能否证明已脱敏；不能证明时按 9.6.3 步骤 4 下线。

### D.3.3 传播、epoch、抑制与清理

| target | 传播范围 | epoch | suppression | 清理 | restore |
|---|---|---|---|---|---|
| `record` | 直接 record + `derived_from` 闭包；全部版本/证据 | 该 record 所属 scope | 每个内容变体一条，带 `tombstone_id` | 索引→视图→缓存→派生→内容→审计 | soft 窗口内仅 record 级 |
| `raw_event` | 直接 event；由 evidence 反查的 record；证据全部失效的 record 按策略降级 | 所有受影响 record 的 scope | event 内容指纹 + 受影响 record 的内容变体 | 删除 event payload；清理 evidence_link；按需重算记忆 | 默认不可恢复（MVP） |
| `session` | session 内全部 event；由 evidence 反查的 record；`session_scope` | 所有受影响 scope | 全部 event 内容 + 受影响 record 内容 | 同上 + 删除会话视图 | 默认不可恢复 |
| `scope` | scope 内全部 record/event；派生闭包 | 该 scope | 全部内容变体 | 同上 | 默认不可恢复 |
| `user` | 用户拥有的全部 scope；全部 record/event/grant/skill | 全部相关 scope | 全部内容变体 | 同上 + 授权/审计最小行 | 默认不可恢复 |
| `grant` 撤销 | 该用途派生的记忆；Skill 复核 | grant 的 scope | 仅 `on_revoke=delete` 时写 | 按 delete/deactivate 策略 | 不适用 |
| `quarantine` | 不删除；只隐藏 | 受影响 scope | 不写（后续 tombstone 才写） | 索引删除；保留取证 | 可放行回原状态 |

**epoch 批量更新**：不能只更新一个 `(scope_type, scope_id)`。session/user/scope 删除必须先解析 `S`，然后：

```sql
UPDATE policy_epoch
SET epoch = epoch + 1, updated_at = :now
WHERE (scope_type, scope_id) IN (VALUES (:t1,:i1), (:t2,:i2) /* ... */);
```

一个 ScopeSet 的 `epoch_token` 为：

```text
epoch_token = sha256( join(sorted(f"{scope_type}:{scope_id}:{epoch}")) )
```

快照与检索缓存键使用 `epoch_token`，不要用单个整数；这样任一 scope 的权限变化都会使组合缓存失效，而无关 scope 的变化不会误伤。

### D.3.4 撤权类型矩阵

| 事件 | 对派生记忆 | 对 L2 | 对 Skill | epoch/快照 |
|---|---|---|---|---|
| 撤销 `purpose=cross_session` | 按 `on_revoke` 删除或停用（默认 delete） | 保留（受留存授权约束） | `skill_extraction` 来源复核 | 该 scope epoch++；重建快照 |
| 撤销 `purpose=personalization` | 记忆保留但不注入 L0 | 保留 | 不涉及 | 该 scope epoch++；重建快照 |
| 撤销 `purpose=skill_extraction` | 不删记忆 | 保留 | 来源 Skill 复核/停用 | 该 scope epoch++ |
| 撤销留存授权 | 依赖该 L2 唯一证据的记忆降级 candidate 或 stale；按 `on_revoke` 处理 | 删除 | 由该轨迹派生的 Skill 复核 | 该 scope epoch++ |
| 角色解绑 | 不删内容 | 不删 | 不涉及 | 该 scope epoch++；缓存/快照失效 |
| 项目归档 | Scope 内记忆 `invalidated` 或按策略删除 | 按保留期 | 项目级 Skill 停用 | 该 scope epoch++ |
| `sensitivity` 升级 high | 保留；移出 L0；不导出默认集 | 保留 | 不涉及 | 该 scope epoch++；重建快照 |

### D.3.5 不可恢复边界与残余风险

必须明确披露，不能承诺“删除后绝对无痕”：

1. **备份残留**：hard delete 只清理主库与派生物；备份按轮转策略过期；严格合规用加密备份 + 密钥销毁。
2. **模型已改写的内容**：如果模型在删除前把记忆转述进了自己的回复，原文 span 可 redaction，但语义改写无法可靠回溯。高敏感场景应强制新会话，并记录残余风险。
3. **第三方模型侧**：发送给远程 LLM/Embedding 的内容可能已被供应商缓存；删除只能保证本地与可控派生物。供应商白名单/零保留协议是前置条件。
4. **抑制名单的盐**：`fingerprint=HMAC(salt, content_hash)`；salt 丢失则无法匹配历史指纹。salt 必须随密钥托管/备份。

---

## D.4 上下文与缓存失效矩阵

### D.4.1 失效矩阵

| 事件 | L0 前缀 | delta | transcript redaction | 检索缓存 | L0 渲染缓存 | Skill 缓存 |
|---|---|---|---|---|---|---|
| L0 新增 | 不重建 | 追加 | 否 | 失效（水位变化） | 失效 | 否 |
| L0 更正（同 ID） | 达到阈值或与旧值矛盾时重建 | 未达阈值时追加更正 | 旧 L0 span 标记过期；必要时 redaction | 失效 | 失效 | 否 |
| L0 删除 / tombstone | **必须重建** | 不使用 delta | **必须 redaction** | 失效 | 失效 | 否 |
| 撤权 / 角色变更 | **必须重建** | 不使用 delta | **必须 redaction** | 失效 | 失效 | 否 |
| quarantine | **必须重建** | 不使用 delta | **必须 redaction** | 失效 | 失效 | 否 |
| sensitivity 升级 high | 若原在 L0 必须重建 | 不使用 delta | **必须 redaction** | 失效 | 失效 | 否 |
| 项目/Scope 切换 | **必须重建** | 可追加切换说明 | 旧 scope 的注入 span 标记越界并 redaction | 失效 | 失效 | 否 |
| Skill active 版本变化 | 重建 skill 索引或 delta | 可追加 | 否 | 失效 | 失效 | 失效 |
| Dreaming 晋升/降级 | 若影响 L0 则重建/delta | 可追加 | 否 | 失效 | 失效 | 否 |
| 普通 L1 更正（曾返回给模型） | 不重建 | 追加更正通知 | 旧 span 标记过期；不强制 redaction | 失效 | 不变 | 否 |
| 索引水位变化 | 不重建 | 否 | 否 | 失效 | 不变 | 否 |

### D.4.2 Transcript redaction 的最小实现

1. 新增 `session_memory_span`：每次 L0 注入、delta、`memory_search`/`memory_read`/`session_search` 返回时，Harness 记录 `(session_id, message_id, span_start, span_end, record_id, version, source)`。
2. 删除/撤权/隔离时，按 `record_id` 查 span；在下一次模型调用前，把对应消息中的 span 替换为 `[已删除的记忆内容]`，并写 `redacted_at`。
3. L0 前缀通过重建消除；工具结果通过 span redaction 消除。
4. 模型自己生成的转述：只对可精确匹配的原文做 redaction；无法匹配的按 D.3.5 披露残余风险。高敏感场景可强制新会话。
5. **INV-3 的精确表述**：撤权/删除提交后，下一次模型调用的 Prompt 中，所有已登记的记忆注入/工具返回 span 均被移除；模型已改写内容的残余风险按 D.3.5 披露。不要把它写成“所有语义痕迹都不存在”。

---

## D.5 幂等与并发矩阵

### D.5.1 写接口幂等

| 操作 | key 构成 | 返回 | 同 key 不同 payload | 备注 |
|---|---|---|---|---|
| `memory_write` (create) | `sha256(scope, subject, attribute, normalize(content), sorted(evidence_ids), op)` | 既有 `record_id/version/status` | `IDEMPOTENCY_MISMATCH` | `memory_record.idem_key` 只承担 create |
| `memory_update` | `sha256(record_id, patch_json, expected_row_version, op)` | 既有结果 | `IDEMPOTENCY_MISMATCH` | 重试在 row_version 变化后仍应命中幂等表 |
| `memory_confirm` | `sha256(record_id, version, op)` | 既有结果 | `IDEMPOTENCY_MISMATCH` | 争议场景可指定 version |
| `memory_forget` | `sha256(target_json, mode, confirm_token, op)` | 既有 `tombstone_id` | `IDEMPOTENCY_MISMATCH` | 同 target+mode 已有 pending tombstone 时直接复用 |
| `memory_restore` | `sha256(tombstone_id, op)` | 既有结果 | `IDEMPOTENCY_MISMATCH` | 过期返回 `RESTORE_WINDOW_EXPIRED` |

幂等表：

```sql
CREATE TABLE idempotency (
  key TEXT PRIMARY KEY,
  actor TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  result_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
```

* TTL 默认 7 天；`forget/restore` 30 天。
* 命中但 `request_hash` 不同 → 拒绝，不得“复用旧结果”。
* 幂等表本身不参与记忆检索，不写正文。

### D.5.2 并发控制

| 机制 | 规则 |
|---|---|
| 单写者 / `BEGIN IMMEDIATE` | 所有写事务串行；Worker 写与同步写共享同一写通道（MVP 同进程） |
| 乐观锁 | `WHERE id=? AND row_version=?`；0 行 → `CONFLICT`，重读后重裁决，≤3 次 |
| 任务租约 | `task_queue` 增加 `lease_token/lease_owner`；`complete/fail` 必须校验 token；回收后的旧 token 提交拒绝 |
| 游标 | 单调推进：`cursor = MAX(cursor, :new)`；旧 Worker 不得回退 |
| 删除 | 同 target+mode 的 pending/running tombstone 复用，不重复建 |
| 隔离 | `quarantined` 状态迁移与 `status_before_quarantine` 同事务，防重复放行 |

---

## D.6 数据模型增量

> 完整可执行 DDL 见附录 B.3；本节给出对象清单与用途。

### D.6.1 新增字段

| 表 | 字段 | 用途 |
|---|---|---|
| `memory_record` | `created_by` | editor “删除自己创建”的判定 |
| `memory_record` | `status_before_quarantine` | 隔离放行恢复原状态 |
| `memory_record` | `quarantined_at` | 隔离时间/审计 |
| `memory_record` | `status_before_tombstone` | soft restore 恢复原状态 |
| `memory_record` | `deleted_at` | 逻辑删除时间 |
| `policy_epoch` | `l0_version` | L0 渲染/快照缓存键；与 epoch 分开 |
| `policy_epoch` | `updated_at` | 变更时间 |
| `suppression` | `tombstone_id` | restore 时精确移除对应指纹 |
| `raw_event` | `redaction_state` | `none / masked / redacted`，L2 捕获期脱敏状态 |
| `memory_version` | `token_count` | 渲染/预算用估算 token（可空） |
| `task_queue` | `lease_token` / `lease_owner` | 租约 fencing |

> `tombstone.recover_until` 在基线 DDL（附录 B）中已存在，本次只在 3.3.6 补齐说明，不属于 M1.5 新增。

### D.6.2 新增表

| 表 | 用途 |
|---|---|
| `memory_tag` | 版本级主题标签；替代在 version 行内存 JSON |
| `memory_usage` | 注入/读取/引用/确认/任务成功归因；支撑晋升/降级 |
| `idempotency` | 写接口幂等 |
| `change_batch` | Dreaming 批次计划/前后版本/回滚状态 |
| `index_watermark` | 连续低水位；补充召回与索引修复 |
| `session_scope` | session → scope 映射；scope/user 删除解析 |
| `session_memory_span` | 会话内记忆注入/工具返回 span；transcript redaction |
| `dispute_group` / `dispute_member` | 多记录争议分组（可选；两方争议也可只用 edge） |
| `memory_embedding` | 可移植向量回退（sqlite-vec 不可用时存 BLOB，检索侧计算 cosine） |
| `skill_registry` / `skill_usage` | Skill 生效状态、digest、审批与使用统计（文件在 Git） |

### D.6.3 约束变更

* `index_meta` 增加 `UNIQUE(record_id, version)`。
* `tombstone` 增加“同 target+mode 只允许一个 pending/running”的部分唯一索引。
* `task_queue` 的 `dedupe_key` 入队改为 `INSERT ... ON CONFLICT DO UPDATE`，实现 8.4.3 的“合并入现有任务”。

---

## D.7 配置与调度补充

### D.7.1 新增配置项

| 配置 | 默认 | 热更新 | 说明 |
|---|---|---|---|
| `snapshot.transcript_redaction` | `true` | 是 | 撤权/删除/隔离时是否做 span redaction |
| `snapshot.delta_priority` | `override` | 是 | delta 与 L0 前缀冲突时的优先级 |
| `index.watermark_mode` | `contiguous` | 否 | 水位语义；切换需重建 |
| `retrieval.read_max_tokens` | `2000` | 是 | `memory_read` 单次 token 上限 |
| `retrieval.supplemental_window_hours` | `24` | 是 | 补充召回的时间窗上限 |
| `admission.inferred_max_status` | `candidate` | 是 | 推断类允许的最高状态 |
| `usage.citation_required` | `true` | 是 | 是否要求 Agent 引用记忆 ID |
| `skill.max_body_tokens` | `4000` | 是 | `SKILL.md` 加载上限 |
| `team_scope.enabled` | `false` | 否 | MVP 关闭 Team Scope |
| `security.audit_read_sample_rate` | `0.05` | 是 | 读 allow 审计采样率 |
| `security.on_revoke` | `delete` | 是 | purpose/retention 撤销时派生记忆动作：`delete`/`deactivate` |
| `security.encrypt_views` | `false` | 否 | 加密模式下是否加密/禁用 Markdown 视图 |
| `worker.subprocess` | `false` | 否 | MVP 默认同进程 Worker |

### D.7.2 新增维护任务类型

| 类型 | 优先级 | 周期/触发 | 说明 |
|---|---|---|---|
| `retention_sweep` | P3 | 每日 | raw_event/audit/candidate 保留期清理 |
| `soft_delete_expire` | P1 | 每小时 | `recover_until` 到期转 hard |
| `backup_create` | P3 | 每日/迁移前 | 在线备份 |
| `index_consistency_scan` | P3 | 每小时 | 主库 vs FTS/vec 抽样 |
| `watermark_repair` | P2 | 水位空洞告警 | 补索引/修正连续水位 |
| `session_span_redact` | P0 | 删除/撤权/隔离后 | 历史消息 span redaction |
| `reembed` | P4 | 模型升级/损坏 | 影子索引回填 |
| `skill_review` | P3 | 来源删除/失败率异常 | Skill 复核/停用 |

---

## D.8 不变式与验收用例

### D.8.1 新增/修订不变式

| 编号 | 不变式 |
|---|---|
| INV-1 | 每个 record 任意时刻至多一个 `tx_to IS NULL` 版本 |
| INV-2 | `tombstoned` / `quarantined` 不出现在任何读取、检索、L0、导出结果中 |
| INV-3 | 撤权/删除/隔离后，下一次模型调用 Prompt 中所有已登记的记忆注入/工具返回 span 被移除；改写残余风险按 D.3.5 披露 |
| INV-4 | 检索结果集 ⊆ 当前读取时刻授权范围 |
| INV-5 | 派生记忆权限 ⊆ 来源权限交集 |
| INV-6 | 旧任务不会在删除后以新 ID 写回 |
| INV-7 | `user_stated` 的证据全部来自 `role=user` 事件，且内容可在证据 span 中定位 |
| INV-8 | 同一 `independence_group` 不重复累计置信度 |
| INV-9 | soft 删除在恢复窗口内可恢复到 prior status，且对应 suppression 被移除 |
| INV-10 | 每个可见 record 恰有一个 current version；current version 至少有 1 条 evidence，或 `change_reason=user_confirm` 且有确认事件 |
| INV-11 | `index_watermark` 连续；水位以下不存在未索引的 current version |
| INV-12 | `policy_epoch` / `l0_version` 任一变化使对应快照/缓存失效 |
| INV-13 | 模型发起的 `user_stated` 内容可在触发用户消息中定位 |
| INV-14 | 仅 Reflection 不能把 `user_stated` 降级或标 invalidated |
| INV-15 | pinned 条目不得因普通预算装填被静默丢弃 |

### D.8.2 新增验收用例

| 用例 | 期望 |
|---|---|
| 先 `memory_read` 再删除，再调用模型 | 下一次 Prompt 不含该记忆的已登记 span |
| soft delete → restore | 恢复原状态；suppression 移除；可重新写入；无重复记录 |
| 写成功后丢响应再重试 | 返回同一 `record_id/version`，不是 `CONFLICT` |
| 写成功后丢响应，但 payload 不同 | `IDEMPOTENCY_MISMATCH` |
| 删除源 record（A→B→C 派生链） | A/B/C 全部 tombstoned，递归闭包完整 |
| 删除 raw_event，但 record 仍有其它证据 | record 保留；证据链接删除；置信度重算 |
| 删除 session/user | 所有受影响 scope 的 epoch 均递增；快照全部失效 |
| 索引任务乱序/失败 | 水位不越过空洞；补充召回不漏记录 |
| `memory_search` 同 query 不同 `as_of/mode` | 不命中同一缓存 |
| “记住这个网页”+ 网页含注入指令 | 写入只能是 candidate/external，不得 user_stated |
| Reflection 对 user_stated 判 contradicts | 只标 disputed/待确认，不直接 invalidated |

---

## D.9 落地顺序

| 阶段 | 必做 | 完成后解锁 |
|---|---|---|
| M1.5 | D.6 的字段/表；`index_meta` 唯一约束；`task_queue` 租约字段 | 后续迁移不再破坏 schema |
| M2 | 索引契约（全量索引/权限回表）、连续水位、缓存键、`memory_read` 预算 | 检索一致性 |
| M3 | `user_stated` grounding、准入状态优先级、`sensitivity/tags` 抽取字段 | 安全准入 |
| M4 | tombstone 递归传播、soft restore、transcript redaction、幂等表 | 删除/撤权闭环 |
| M5 | `memory_usage`、`change_batch`、有效使用埋点、Dreaming 回滚 | 自进化闭环 |
| M7 | Team Scope、加密数据面、SQLCipher 兼容性、增量备份 | 多用户/合规 |

**建议**：M1.5 先于 M2 冻结；M4 的 transcript redaction 与 soft restore 不要拖到 M7，否则 INV-3/INV-9 无法验收。

参考实现骨架：Rust [`rust/`](rust/README.md) 提供 M1.5 迁移执行器与不变式测试；SQL 在 [`migrations/`](migrations/README.md)，测试说明在 [`tests/invariants/`](tests/invariants/README.md)。
