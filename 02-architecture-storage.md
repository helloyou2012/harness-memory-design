# 02 总体架构与存储设计

> 状态、删除传播、快照失效与幂等的权威语义见[附录 D](appendix-d-state-lifecycle.md)；本章与附录 D 冲突时，以附录 D 为准。

## 2.1 逻辑架构

```
┌────────────────────────────── Harness（Agent 运行时）──────────────────────────────┐
│  Prompt 组装器 (L0 快照 + delta)     工具层 (memory_* / session_search / skill_load) │
└───────────────┬─────────────────────────────────────┬──────────────────────────────┘
                │ 渲染/注入                             │ 工具调用
┌───────────────▼─────────────────────────────────────▼──────────────────────────────┐
│                      Memory API 层（统一入口 + Policy Engine 网关）                  │
│   Admission │ Writer │ Retriever │ Governor(隔离/审计) │ SnapshotManager │ SkillMgr  │
└───────────────┬─────────────────────────────────────┬──────────────────────────────┘
                │ 同步事务                              │ 入队
┌───────────────▼─────────────────┐       ┌───────────▼──────────────────────────────┐
│ Core 记忆层                      │       │ Memory Worker 守护进程                    │
│ 事务 / 版本 / 冲突 / 状态机       │◄─────►│ 索引 / Dreaming / Tombstone 清理 /        │
└───────────────┬─────────────────┘ 队列  │ Skill 提取 / Markdown 渲染 / Embedding    │
                │                         └───────────┬──────────────────────────────┘
┌───────────────▼─────────────────────────────────────▼──────────────────────────────┐
│ SQLite(WAL)：record / version / evidence / raw_event / grant / tombstone / queue    │
│ FTS5 虚拟表 · sqlite-vec 虚拟表 · Markdown 视图目录 · Git(Skills)                     │
└────────────────────────────────────────────────────────────────────────────────────┘
```

## 2.2 组件职责

| 组件 | 职责 | 对外接口 | 是否持有状态 |
|---|---|---|---|
| Policy Engine | 统一判定 RBAC + Scope + 用途授权 + Tombstone | `check(actor, action, resource, purpose)` | 读 `grant_record`、`policy_epoch`（带缓存） |
| Admission | 抽取、过滤、定性、评分、去重 | `admit(events) → candidates` | 无 |
| Writer | 冲突裁决、事务提交、入队 | `commit(intent)` | 写连接单例 |
| Retriever | 受限混合检索、回表复核、重排 | `search / read / session_search` | 读连接池 |
| SnapshotManager | L0 渲染、冻结、delta、重建 | `snapshot(session)` | 会话级缓存 |
| Governor | 审计、隔离、异常检测、导出 | `audit / quarantine / export` | 写审计表 |
| Worker | 消费队列、Dreaming、清理 | 队列驱动 | 游标、租约 |
| SkillMgr | Skill 提取、审查、生效、加载 | `skill_*` | Git + `skill_registry` |

## 2.3 存储组件与可重建性

| 组件 | 角色 | 权威 | 丢失后的恢复 |
|---|---|---|---|
| SQLite 主库 | 记忆、版本、权限、状态、队列 | **是** | 只能从备份恢复 |
| FTS5 | BM25 | 否 | `rebuild_fts` 全量重建 |
| sqlite-vec | 向量 | 否 | `embed_rebuild` 重算 |
| Markdown 视图 | 人读/导出 | 否 | `render_views` |
| Git 仓库 | Skill 文件与历史 | 文件权威；生效状态不权威 | 远端/备份 |
| 缓存 | 查询/快照 | 否 | 直接丢弃 |

## 2.4 一致性模型

三个层面：

1. **强一致（写路径）**：记忆本体、版本、作用域、授权、状态、Tombstone、任务入队，在同一 SQLite 事务提交。
2. **最终一致（派生视图）**：FTS5 / sqlite-vec / Markdown 由 Worker 异步更新，秒级滞后。
3. **读时校验（读路径）**：索引命中的结果必须回主库核对 `status`、Tombstone、授权与版本，过时命中直接丢弃。

### 2.4.1 一致性矩阵

| 操作 | 提交后立即可见（读主库） | 立即可检索（索引） | 说明 |
|---|---|---|---|
| 创建/更新 | ✅ | ⏳ 最终一致 | 通过"近期写入补充召回"弥补（见第 7 章） |
| 更正（新版本） | ✅ | ⏳ | 旧版本索引命中会被回表替换为当前版本 |
| 删除 / Tombstone | ✅ 立即不可见 | ✅ 立即不可返回 | 回表复核拦截；索引异步清理 |
| 撤权 | ✅ | ✅ | `policy_epoch++`，缓存与快照失效 |
| 授权开通 | ✅ | ✅（全量索引）/ ⏳（过滤索引） | 索引默认全量写入，授权后回表即可读；若采用过滤索引，必须触发回填 |

### 2.4.2 读事务规则

* 每次 `memory_*` 调用获取**新的读事务**，不复用上一次事务或授权结果。
* 授权判定缓存键必须包含 scope 级 `policy_epoch` 组成的 `epoch_token`；任一 scope 的 epoch 变化即视为缓存失效。
* 禁止在同一 Agent 回合内将"权限范围"缓存到下一回合。

### 2.4.3 回表复核伪代码

```text
def finalize(hits, ctx):                       # hits: 索引返回的 (record_id, version, score)
    rows = db.read_tx(lambda tx: tx.fetch_current(hits.ids))   # 新读事务
    out = []
    for h in hits:
        r = rows.get(h.record_id)
        if r is None or r.status in ('tombstoned',):           # 已删除
            queue.enqueue('index_delete', h.record_id); continue
        if not policy.allow(ctx.actor, 'read', r, ctx.purpose, ctx.epoch):
            continue                                            # 权限复核不通过：静默丢弃
        if r.current_version != h.version:                      # 索引过时：改用当前版本
            h = h.with_version(r.current_version)
            queue.enqueue('index_upsert', r.id)
        out.append(h)
    return out
```

## 2.5 SQLite 运行配置

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;        -- 关键事务（Tombstone、授权变更）可临时 FULL
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA wal_autocheckpoint = 1000;
PRAGMA temp_store = MEMORY;
PRAGMA mmap_size = 268435456;       -- 256MB，视部署调整
```

### 连接模型

| 连接 | 数量 | 事务类型 | 说明 |
|---|---|---|---|
| 写连接 | 1（单例，互斥） | `BEGIN IMMEDIATE` | 串行化写，避免写写冲突与 `SQLITE_BUSY` 抖动 |
| 读连接 | N（连接池，只读） | `BEGIN`（deferred） | WAL 下读不阻塞写 |
| Worker 写 | 复用写连接通道 | `BEGIN IMMEDIATE` | 通过写队列与 API 写入公平排队 |

写通道采用"单写协程/线程 + 有界队列"：同步写入优先级高于 Worker 写入，Worker 事务应保持短小（批量 ≤ 100 行或 ≤ 50ms）。

### Checkpoint 策略

* WAL 过大（> 128MB）时在空闲期执行 `PRAGMA wal_checkpoint(TRUNCATE)`。
* 长读事务会阻碍 checkpoint：读事务应限定在单次检索内，不跨 LLM 调用持有。

## 2.6 目录与文件布局

```
<harness_home>/memory/
├── memory.db                 # 主库
├── memory.db-wal / -shm
├── views/                    # Markdown 派生视图
│   ├── user/<user_id>/core.md
│   ├── user/<user_id>/topics/<topic>.md
│   ├── project/<project_id>/...
│   └── index.md
├── skills/                   # Git 仓库
│   └── <skill>/SKILL.md, scripts/, references/
├── exports/                  # 用户导出（临时，带水印、短保留）
├── backups/                  # 定时快照
└── tmp/
```

## 2.7 Markdown 视图的生成与回写

* 视图是**只读派生物**。人工在 Markdown 中编辑**不会**直接生效。
* 如需支持"编辑视图后回写"：通过"导入"流程解析 diff，转换为 `memory_update` 意图，走同步路径（经准入、授权、冲突裁决）。
* 渲染文件头包含 `source_epoch` 与 `generated_at`，用于判断视图是否过期。
* 删除/撤权时，视图文件由 Tombstone 清理任务删除或重渲染；视图在被清理前**不得**被 Harness 作为上下文来源读取（Harness 仅从 SQLite 渲染 L0，不读取视图文件）。

```markdown
<!-- generated_by: harness-memory; source_epoch: 42; generated_at: 2026-11-30T10:00:00Z -->
# 用户核心记忆
## 偏好
- [P-017] 回复使用中文；代码注释使用英文。 `user_stated` · 确认于 2026-11-20
```

## 2.8 内部模块接口（语言无关）

```text
interface MemoryCore {
  commit(intent: WriteIntent, ctx: ActorContext): CommitResult
  read(id, version?, ctx): MemoryView | NotFound | Denied
  search(q: SearchQuery, ctx): SearchResult
  forget(target: ForgetTarget, ctx): TombstoneReceipt
  snapshot(session, ctx): Snapshot
}
interface Policy {
  check(actor, action, resource, purpose): Decision{allow, reason, epoch}
  scopes(actor, purpose): ScopeSet
}
interface Queue {
  enqueue(type, payload, dedupe_key?, run_after?)       // 必须在调用方事务内
  lease(types[], lease_s): Task | None
  complete(task_id) / fail(task_id, err, retry_at?)
}
interface Embedder { embed(texts[]): float[][]; model_id(): string; dim(): int }
interface Extractor { extract(events, schema): StructuredResult }
```

`Queue.enqueue` 必须接受外部事务句柄：**任务入队与业务写入同事务**，这是"不丢任务、不重复漏处理"的基础（Outbox 模式）。

## 2.8.1 Outbox 模式

```
写事务：  INSERT/UPDATE 业务表  +  INSERT task_queue   ─ 同一 COMMIT
Worker：  lease → 幂等处理 → (处理结果 + complete) 同一事务
```

* 业务写入成功而入队失败的情况**不会出现**（同事务）。
* Worker 崩溃：租约超时后重新领取；处理函数幂等，故重复执行无副作用。

## 2.9 并发与线程模型

| 线程/协程 | 职责 | 备注 |
|---|---|---|
| API 线程池 | 处理 Harness 调用 | 读走读池，写走写通道 |
| 写通道 | 串行执行写事务 | 优先级：同步用户写 > Tombstone > Worker 写 |
| Worker 池 | 执行队列任务 | LLM/Embedding 调用在事务外进行 |
| 调度器 | 定时入队（Dreaming、清理、备份） | 防抖 + `dedupe_key` |

死锁预防：写事务内**禁止**调用 LLM/网络；读事务内**禁止**等待写通道。

> MVP 默认 Worker 与 API 同进程（线程池），共享写通道；若把 Worker 放子进程，必须改为“单 writer 进程 + IPC 队列”，否则无法保证同步写优先级（见 13.4）。

## 2.10 故障与恢复

| 故障 | 影响 | 恢复 |
|---|---|---|
| 进程崩溃（事务中） | 未提交事务回滚 | WAL 恢复；无半成品 |
| 进程崩溃（任务中） | 任务租约未释放 | 租约过期 → 重新领取 |
| 索引损坏 | 检索异常 | `rebuild_fts` / `embed_rebuild` |
| 主库损坏 | 严重 | 从备份恢复 + 应用 tombstone 日志（见 13 章） |
| 磁盘满 | 写失败 | 写通道降级为只读；告警；停止 Worker |
| Embedding 服务不可用 | 向量索引停滞 | 退化为 BM25 + 结构化检索；任务重试 |
