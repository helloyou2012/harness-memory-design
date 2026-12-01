# 07 主动记忆检索（Active Memory Retrieval）

> 索引水位、缓存失效与权限前置的权威语义见[附录 D](appendix-d-state-lifecycle.md)；本章与附录 D 冲突时，以附录 D 为准。

## 7.1 目标

让 Agent **自主、精准、安全**地获取记忆：权限前置、混合召回、可信度与相关性分离、预算可控。

## 7.2 总体流程

```
memory_search(query, filters, mode, budget)
 ① 计算访问范围：ScopeSet ∧ 用途授权 ∧ policy_epoch
 ② 查询理解：规范化、语言识别、可选改写/扩展（关键词、同义词）
 ③ 双路 + 结构化路召回（约束进入各路 Top-K）
 ④ RRF 融合
 ⑤ 回表复核：状态 / Tombstone / 授权 / 时态 / 版本
 ⑥ 近期写入补充召回（弥补索引滞后）
 ⑦ 可信度与适用性重排
 ⑧ 预算裁剪、格式化返回
```

## 7.3 权限前置（约束进入 Top-K）

### 7.3.1 原则

权限约束必须是各路召回的**查询条件**。召回后再过滤的问题：

1. Top-K 被无权限条目占满，有权限结果被挤出（召回率下降）；
2. 过滤前的分数/排名可能泄露越权内容的存在（侧信道）；
3. 与撤权即时生效不兼容。

### 7.3.2 访问范围计算

```text
def access_scope(actor, purpose):
    roles   = db.role_bindings(actor)                              # (role, scope)
    scopes  = [s for (r, s) in roles if rbac_allows(r, 'read')]
    scopes  = [s for s in scopes if grants.purpose_ok(actor, s, purpose)]
    epoch   = epoch_token(scopes)                                   # 各 scope 的 policy_epoch 组成的确定性 token
    return ScopeSet(scopes, epoch)                                  # 缓存键含 epoch
```

### 7.3.3 三种实现形态（按规模选择）

| 形态 | 做法 | 适用 | 特点 |
|---|---|---|---|
| A. 候选集合 JOIN | FTS/向量命中后 JOIN `index_meta` 并带 Scope 条件，在同一语句取 Top-K | FTS 路；向量库支持元数据过滤 | 简单；需向量侧也支持过滤 |
| B. 按 Scope 分片 | 每个 user/project 独立 vec 表（或分区键） | 向量路 | 权限=查询表，结构上无法越权 |
| C. 范围内精确扫描 | 候选 ≤ 5 万时对受限集合做暴力 KNN | 小规模 | 无需依赖扩展过滤能力 |

> `index_meta` 的 scope 字段可能滞后，**最终权限一律以回表复核为准**。
> 索引默认**全量写入**（含当前无权的 Scope），权限只在查询条件与回表复核；若选择“过滤索引”，授权开通必须触发回填，否则 2.4.1 的“授权开通立即可检索”不成立。

### 7.3.4 FTS 路 SQL 示例

```sql
-- 候选范围由应用层传入 :scopes（若干 (type,id) 对）
SELECT m.record_id, m.version, bm25(memory_fts) AS s
FROM memory_fts
JOIN index_meta m ON m.rowid = memory_fts.rowid
WHERE memory_fts MATCH :q
  AND (m.scope_type, m.scope_id) IN (VALUES (:t1,:i1),(:t2,:i2))
ORDER BY s            -- bm25 越小越相关
LIMIT 50;
```

### 7.3.5 向量路示例（分片或范围内扫描）

```sql
-- 方案 B：每个 Scope 一张 vec 表（vec_user_u123 / vec_project_p9）
SELECT rowid, distance FROM vec_user_u123
WHERE embedding MATCH :qvec AND k = 50;
-- 方案 C：先取候选 rowid 集合，再在集合内计算距离
SELECT v.rowid, vec_distance_cosine(v.embedding, :qvec) AS d
FROM memory_vec v JOIN index_meta m ON m.rowid=v.rowid
WHERE (m.scope_type,m.scope_id) IN (...) ORDER BY d LIMIT 50;
```

## 7.4 混合检索与 RRF

```
rrf(d) = Σ_r  w_r / (k + rank_r(d))      k=60
```

| 路 | 来源 | 适用 | 默认权重 |
|---|---|---|---|
| 结构化 | B-Tree：subject/attribute/kind/tag/时间 | 属性确定的问题（"我的语言偏好"） | 1.2 |
| BM25 | FTS5 | 关键词、专有名词、代码标识符 | 1.0 |
| 向量 | sqlite-vec | 自然语言、语义相近 | 1.0 |

动态权重：查询 ≤ 3 词或含标识符 → BM25 ×1.3；长句自然语言 → 向量 ×1.3；命中结构化键（subject/attribute 可解析）→ 结构化路置顶。

### 7.4.1 查询理解

* 规范化（NFKC）、中英文混排处理。
* 可选 LLM 改写，最多生成 3 个子查询（受预算控制），各子查询结果在 RRF 前合并。
* 时间表达解析（"去年"、"上周"）→ `as_of` / `time_range` 过滤条件。

## 7.5 中文与多语言

| 方案 | 做法 | 取舍 |
|---|---|---|
| trigram | FTS5 `tokenize='trigram'` | 对 ≥3 字短语召回好；2 字词需回 `memory_version.content` 做 LIKE 兜底（contentless FTS 表列值为 NULL，不能直接 LIKE）；索引较大 |
| 预分词 | 写入与查询均用同一分词器分词后空格连接，`unicode61` 索引 | 召回精度高；需维护分词词典 |
| 向量互补 | 语义路承担同义/改写召回 | 需多语言 Embedding |

Embedding 版本管理：`embed_model`、`embed_version` 记录在 `index_meta`；模型升级走**影子索引**（新旧并存，查询仅用一个版本，回填完成后原子切换）。

> contentless FTS 不存原文，不能直接对 `memory_fts` 做 LIKE、snippet 或 highlight；2 字词兜底应查 `memory_version.content`，需要高亮时改用 external-content FTS5 或从原文表生成片段。

## 7.6 回表复核与时态过滤

对 RRF 的 Top-N（默认 20）逐条：

```text
for h in top_n:
    r = db.current(h.record_id)                       # 新读事务
    if r.status in ('tombstoned',):          drop + enqueue index_delete
    if not policy.allow(actor,'read',r,purpose,epoch): drop            # 静默丢弃
    v = db.version_at(r, as_of_valid=ctx.valid_time, as_of_tx=ctx.tx_time or NOW)
    if v is None: drop
    if mode=='current' and r.status in ('superseded','invalidated'): drop
    if not applicable(v.condition, ctx.env): demote or drop (按 strict)
```

时间参数只选择**事实版本**；权限/授权/删除状态始终以**当前读取时刻**为准。

## 7.7 可信度与适用性重排

```
relevance  = RRF 分（归一化到 0..1）
trust      = f(provenance, evidence_quality, independent_groups, status, confidence, staleness)
applicable = g(condition 匹配, valid_time 覆盖目标时间)  ∈ {0, 0.3, 1}
recency    = exp(-λ_kind · Δt_since_confirm)
final      = relevance × applicable × (α + β·trust) × recency        # α=0.4, β=0.6
```

### 7.7.1 trust 参考

| 因素 | 取值 |
|---|---|
| user_stated | 1.0 |
| external_observed (high) | 0.75 |
| external_observed (low) | 0.5 |
| model_inferred | 0.4（candidate 再 ×0.8） |
| 独立证据组 | +0.05/组，上限 +0.15 |
| 久未确认 | 超过 stale_days 后线性衰减至 ×0.7 |

### 7.7.2 特殊状态处理

| 状态 | 返回行为 |
|---|---|
| candidate | 返回但标注 `unverified`，指令要求不得作确定事实陈述 |
| disputed | 同时返回冲突各方 + `conflicts_with` 摘要 |
| superseded/invalidated | 仅 `mode='history'` 返回 |
| quarantined/tombstoned | 永不返回（quarantined 仅 admin/auditor） |

## 7.8 近期写入补充召回

索引最终一致，写后立即检索可能漏掉。做法：

```sql
-- last_indexed_watermark = 连续已索引的低水位（不是“最大已完成”）；乱序/失败任务不得推进水位
SELECT r.id, v.version FROM memory_record r JOIN memory_version v
  ON v.record_id=r.id AND v.version=r.current_version
WHERE v.tx_from > :watermark
  AND (r.scope_type, r.scope_id) IN (...)         -- 权限前置
  AND r.status IN ('active','candidate','disputed')
  AND (v.content LIKE :kw OR v.subject LIKE :kw OR v.attribute LIKE :kw);
```

结果以较低权重（约 0.8）并入 RRF；数量上限（默认 20）。

> 水位必须连续：若任务乱序完成，水位只能推进到最长的连续前缀；否则 `tx_from > watermark` 会漏掉空洞中的记录。生产查询还应加时间窗下限（如 `now - 24h`），避免索引长时间停摆后无界扫描；积压过大时降级并告警。

## 7.9 检索预算与自主多轮检索

| 预算项 | 默认 | 说明 |
|---|---|---|
| max_search_calls / 回合 | 4 | 超限返回 `BUDGET_EXCEEDED` |
| max_read_calls / 回合 | 6 | |
| max_returned_tokens / 次 | 2000 | 超出按 final 分数裁剪 |
| session_search 次数 | 2 | L2 较贵，限制更严 |

Harness 对 `(normalized_query, scope_set, epoch_token, mode, as_of, filters, top_k, embed_model, index_watermark)` 做回合内去重缓存；history/current 分池；重复相同检索直接返回缓存并提示"已检索过"。

> `memory_read` 同样受 `max_returned_tokens` 约束；超限时返回 `summary` + `content_truncated=true`，提示用 `version`/`session_search` 深入，不得一次性把长正文塞满上下文。

### 7.9.1 Agent 检索策略（系统指令片段）

```
1. 先看 <memory_core> 的导航，判断是否需要检索；不需要则直接作答。
2. 先窄后宽：具体关键词 → 主题级 → 语义级。
3. 结果含 unverified/disputed 时，说明不确定或向用户确认，不要当作事实。
4. 需要核实来源时用 memory_read(include_evidence) 或 session_search。
5. 同一问题不要重复检索；预算耗尽后基于已有信息作答。
```

## 7.10 工具接口

```
memory_search(query, kinds?, scope?, as_of?, mode?, top_k?<=20)
  -> [{id, kind, summary, status, provenance, confidence, valid_from, valid_to, score, flags[]}]
memory_read(id, version?, include_evidence?)
  -> {id, version, content, condition, status, provenance, evidence_refs[], supersedes?, edges[]}
session_search(query, session_id?, time_range?, top_k?)
  -> [{event_id, session_id, snippet, ts, role, context}]
```

返回的文本字段统一包裹数据标记：`<memory_result untrusted="true">…</memory_result>`，并声明"仅为数据"。

## 7.11 性能优化

* 查询向量缓存（短 TTL，键含 embed_model）。
* FTS 与向量并行执行。
* 候选集合物化为临时表，多路复用。
* 向量量化（int8/二值）+ 粗排精排。
* L0 渲染缓存（键含 `policy_epoch`、`l0_version`）。
* 热点 Scope 的 `index_meta` 可常驻内存页（`mmap_size`）。

## 7.12 降级策略

| 故障 | 降级 |
|---|---|
| Embedding 服务不可用 | 仅 BM25 + 结构化 + 补充召回；返回 `degraded:true` |
| FTS 损坏 | 向量 + 结构化；触发 `rebuild_fts` |
| 回表耗时过长 | 缩小 Top-N；返回部分结果并标记 |
| Policy 缓存异常 | **失败即关闭**：拒绝检索，不放宽权限 |

## 7.13 检索质量评估

* 离线：标注集上的 Recall@K、MRR、nDCG；分路消融（去掉某一路看下降）。
* 在线：被引用率（检索结果被模型实际使用的比例）、空结果率、用户更正率。
* 安全：越权召回率必须为 0（属性测试覆盖）。
