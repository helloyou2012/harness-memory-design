# 13 技术选型与部署环境

## 13.1 选型原则

1. **零外部依赖**：不引入外部数据库、MQ、向量服务。
2. **与 Harness 同栈优先**：降低进程/语言边界成本与序列化开销。
3. **接口抽象 AI 能力**：LLM、Embedding 可替换（本地/远程）。
4. **可移植**：单目录数据、单文件主库，易备份与迁移。

## 13.2 语言与运行时

原设计推荐 Python / Go。对比如下：

| 方案 | 优点 | 注意点 | 适用 |
|---|---|---|---|
| Go | 并发 Worker、守护进程成熟；单二进制部署 | 加载 SQLite 扩展需 CGO 或可加载扩展 | 独立记忆服务 |
| Python | LLM/Embedding 生态最丰富，迭代快 | GIL 与打包体积；高并发需多进程 | 原型、研究、评估 |
| Rust | 内存安全、性能高，适合内嵌桌面/本地 Harness | 开发成本高；需绑定 sqlite-vec | 嵌入式核心 |
| TypeScript（Bun/Node） | 与 Agent 运行时同栈，工具层集成简单 | 扩展加载、长时 Worker 稳定性需验证 | Harness 同进程模块 |

**建议**：记忆核心（事务、策略、检索）与 Harness 同语言；若 Harness 为 TS/Bun，可将核心实现为 Harness 内嵌模块，Worker 以独立子进程运行；性能热点（向量扫描、哈希）按需下沉到 Rust/原生扩展。

## 13.3 组件清单

| 组件 | 选型 | 说明 |
|---|---|---|
| 存储 | SQLite（WAL） | 可选 SQLCipher 加密 |
| 全文 | FTS5 | 中文用 trigram 或预分词 |
| 向量 | sqlite-vec（vec0） | 记录维度与 `embed_model`；视版本使用分区键/元数据列 |
| Embedding | `Embedder` 接口 | 本地模型或远程 API，多语言优先 |
| LLM 抽取/反思 | `Extractor` 接口 | 需 Structured Output；小模型优先控成本 |
| 版本控制 | Git（本地） | 仅 Skill |
| 任务队列 | SQLite 表 | Outbox + 租约 |
| 调度 | 进程内调度器 | 定时入队、防抖 |
| 分词 | 可选（jieba 类） | 预分词方案时使用 |

### 13.3.1 版本要求

| 依赖 | 最低版本 | 原因 |
|---|---|---|
| SQLite | ≥ 3.43 | FTS5 `contentless_delete`、`RETURNING` 等 |
| sqlite-vec | 视功能 | 元数据列/分区键能力随版本演进，上线前需做能力探测 |
| Git | ≥ 2.30 | 常规 |

启动时执行**能力探测**（SQLite 版本、FTS5 可用、vec 扩展可加载、过滤能力），据此选择 7.3.3 中的权限前置实现形态（A/B/C）。

## 13.4 部署形态

```
┌──────────────── 单机（桌面/服务器） ────────────────┐
│  harness 主进程                                      │
│    ├─ API 层（工具、Policy、Admission、Retriever）     │
│    ├─ Core 记忆层（写通道、读池）                      │
│    └─ Worker 子进程/线程池（队列、Dreaming、清理）      │
│  数据目录：memory.db / views / skills / backups        │
└────────────────────────────────────────────────────┘
        │ HTTPS（可选）              │ 本地进程
   远程 LLM / Embedding         本地 Embedding / 小模型
```

| 形态 | 说明 |
|---|---|
| 内嵌（默认） | 记忆模块随 Harness 同进程，Worker 为子进程 |
| 独立服务（可选） | 本地 Unix Socket / 回环端口提供 API，供多个 Harness 实例共享同一用户数据；仍单写者 |
| 多用户服务端 | **每用户（或每租户）独立 SQLite 文件**，避免跨租户共享库；服务层做路由与限额 |

## 13.5 配置

```yaml
memory:
  data_dir: ~/.harness/memory
  sqlite:
    journal_mode: WAL
    synchronous: NORMAL
    busy_timeout_ms: 5000
    mmap_size_mb: 256
    encryption: {enabled: false, key_source: keychain}
  l0:
    token_budget: 2000
    delta_rebuild_threshold: {items: 5, tokens: 400}
  retrieval:
    top_k_per_route: 50
    top_n_rerank: 20
    rrf_k: 60
    max_search_calls_per_turn: 4
    max_read_calls_per_turn: 6
    max_returned_tokens: 2000
  admission:
    thresholds: {admit: 0.55, candidate: 0.35, preference: 0.45, inferred: 0.70}
    candidate_ttl_days: 30
  worker:
    concurrency: 2
    lease_seconds: 120
    max_attempts: 8
    llm_daily_token_budget: 2000000
  retention:
    raw_event_days: 90
    soft_delete_recovery_days: 14
    audit_days: 365
  embed: {model: configurable, dim: 1024, normalize: true}
  skills: {max_loaded_per_task: 3, auto_activate_low_risk: false}
  security:
    sensitive_default_action: drop
    quarantine_on_injection: true
    admin_body_read: false
```

配置变更分类：**热更新**（预算、阈值）与**需重启/重建**（Embedding 维度、tokenizer）。后者触发影子索引重建。

## 13.6 备份与恢复

| 项 | 策略 |
|---|---|
| 在线备份 | SQLite Online Backup API 或 `VACUUM INTO`；每日 + 迁移前 + 大批量清理前 |
| 保留 | 滚动 N 份（默认 14 天）；与删除合规的披露保持一致 |
| Tombstone 日志 | 追加写、独立文件、更高频同步（防"复活"） |
| 恢复流程 | ① 恢复主库 → ② 重放 tombstone 日志 → ③ 完整性检查 → ④ `rebuild_indexes` → ⑤ 开放服务 |
| 加密 | 备份独立密钥；支持轮换与销毁 |

### 13.6.1 完整性检查

```sql
PRAGMA integrity_check;
PRAGMA foreign_key_check;
-- 业务检查：每个 record 恰有一个 tx_to IS NULL 版本；无 tombstoned 记录出现在 index_meta 中
```

## 13.7 迁移与升级

* `schema_version` 有序迁移，单事务、幂等；破坏性变更两步走。
* **Embedding 升级**：影子索引（`memory_vec_v2`）后台回填 → 校验召回回归 → 原子切换指针 → 删除旧索引。
* **Tokenizer 变更**：同理重建 FTS。
* 迁移前自动备份；失败自动回滚到备份。

## 13.8 资源与性能目标

| 维度 | 目标 |
|---|---|
| L0 渲染 | < 20ms（缓存命中 < 2ms） |
| memory_search P95 | < 150ms（10 万条/范围内） |
| 同步写入 P95 | < 30ms（不含 LLM） |
| 索引延迟 P95 | < 5s |
| Worker 内存 | < 300MB（不含本地模型） |
| 数据规模 | 单用户 10⁵ 记忆、10⁶ 原始事件稳定运行 |

### 13.8.1 容量与扩展

* 向量量化降低体积；L2 超保留期自动清理；
* 超大规模（>10⁶ 记忆/用户）：按 Scope 分库（每 Scope 独立 SQLite 文件）+ 路由层，权限边界与物理边界对齐。

## 13.9 运行时可靠性

| 机制 | 说明 |
|---|---|
| 启动自检 | 能力探测、完整性检查、索引水位检查、未完成清理任务续跑 |
| 看门狗 | Worker 心跳；租约回收 |
| 优雅停机 | 停止领取新任务 → 等待当前事务 → checkpoint |
| 熔断 | LLM/Embedding 连续失败 → 暂停对应任务，保留队列 |
| Kill Switch | 全局开关：暂停记忆写入/注入（运维应急，见 14 章） |

## 13.10 平台差异

| 平台 | 注意 |
|---|---|
| macOS/Linux/Windows | 文件锁与 WAL 行为一致；路径与权限需适配 |
| 网络文件系统 | **禁止**将 SQLite 主库放在 NFS/SMB（WAL 不可靠） |
| 容器 | 数据目录挂载本地卷；备份卷独立 |
| 移动端 | 资源受限：降低向量维度/量化，Worker 仅在充电/空闲时运行 |
