# 13 技术选型与部署环境

> 写者模型、Team Scope 与数据面加密的边界见[附录 D](appendix-d-state-lifecycle.md)；本章与附录 D 冲突时，以附录 D 为准。

## 13.1 选型原则

1. **零外部依赖**：不引入外部数据库、MQ、向量服务。
2. **统一 Rust 核心**：事务、策略、检索、迁移、Worker 只有一份实现；Harness 通过 FFI/sidecar 适配，避免多语言内核分叉。
3. **接口抽象 AI 能力**：LLM、Embedding 可替换（本地/远程）。
4. **可移植**：单目录数据、单文件主库、单二进制；易备份与跨平台分发。
5. **阻塞与异步分层**：SQLite 写走专用线程，网络/LLM 走 tokio；禁止在 async 任务里长持有 SQLite 连接。

## 13.2 语言与运行时（选定 Rust）

**选定**：记忆核心、迁移工具、CLI、Worker 均使用 **Rust（edition 2021，`rustc ≥ 1.80`）**，SQLite 通过 `rusqlite`（`bundled`）集成。

选择理由：

1. **延迟可预测**：无 GC，L0 渲染、检索、写路径不受运行时暂停影响；
2. **安全边界清晰**：内存安全 + `Result`/`thiserror` 错误模型，适合权限、删除、并发等安全敏感路径；
3. **一份内核、多种 Harness**：Rust 可作为 crate / `napi-rs` addon / `PyO3` 模块 / C ABI / sidecar 嵌入，不再要求“与 Harness 同语言”；
4. **SQLite 绑定成熟**：`rusqlite` 可编译 bundled SQLite，避免系统库版本漂移；`load_extension` 支持 sqlite-vec；
5. **并发模型匹配**：单写者线程 + 读连接池 + tokio Worker 的组合在 Rust 中实现直接、可审计。

需要接受的代价：

- 编译时间与交叉编译成本高于脚本语言；
- LLM/Embedding 生态不如 Python 丰富，但通过 HTTP/`Embedder`/`Extractor` 接口抽象影响有限；
- SQLite 是阻塞 API，必须放在专用线程或 `spawn_blocking`，不能在 async 任务里长时间持有；
- SQLCipher/FTS5/sqlite-vec 需要显式编译/加载开关，启动时必须做能力探测。

### 13.2.1 与 Harness 的集成方式

| Harness 形态 | 集成 | 说明 |
|---|---|---|
| Rust | 直接依赖 crate | 零 FFI，共享错误/配置类型 |
| TypeScript（Bun/Node） | `napi-rs` addon 或 sidecar | 低延迟工具调用用 addon；Worker/长任务用 sidecar，隔离崩溃与阻塞 |
| Python | `PyO3` | 评估/研究环境；GIL 下避免长阻塞调用 |
| 桌面 / 移动 | C ABI / `UniFFI` | Swift/Kotlin 绑定；移动端 Worker 受后台限制 |

**结论**：不再采用“记忆核心与 Harness 同语言”的约束。核心统一 Rust，通过 FFI/sidecar 适配不同 Harness；这样 SSOT、权限与删除语义只有一份实现。

## 13.3 组件清单（Rust）

| 组件 | Rust 选型 | 说明 |
|---|---|---|
| 存储 | `rusqlite`（`bundled`）+ WAL | 可选 SQLCipher（`bundled-sqlcipher` 或系统 OpenSSL） |
| 全文 | FTS5 | 中文用 trigram 或预分词；启动时确认 bundled SQLite 编译了 FTS5 |
| 向量 | sqlite-vec（vec0） | 通过 `rusqlite` `load_extension` 加载；记录维度与 `embed_model` |
| 读连接池 | `r2d2_sqlite` / `deadpool-sqlite` | WAL 下只读连接；事务不跨 LLM 调用持有 |
| 写通道 | 专用线程 + `crossbeam-channel` / `std::sync::mpsc` | 单写者、`BEGIN IMMEDIATE`、同步写优先 |
| Worker | `tokio` + `tokio::sync::mpsc` | LLM/Embedding 在事务外；SQLite 用 `spawn_blocking` |
| Embedding | `Embedder` trait | 本地（`ort`/`candle`）或远程 API，多语言优先 |
| LLM 抽取/反思 | `Extractor` trait | `reqwest` + `rustls` + `serde`；Structured Output |
| 错误 | `thiserror`（核心）/ `anyhow`（CLI） | 核心错误可分类、可重试 |
| 序列化 | `serde` / `serde_json` | 配置、Schema、审计 meta |
| ID / 哈希 | `ulid` / `sha2` / `hmac` / `subtle` | ULID、内容哈希、抑制名单、常量时间比较 |
| 规范化 | `unicode-normalization` / `regex` | NFKC、敏感信息正则、注入检测 |
| 时间 | `time`（或 `chrono`） | UTC 毫秒；避免本地时区入逻辑 |
| 日志 / 追踪 | `tracing` / `tracing-subscriber` | 结构化日志，不记录正文 |
| 指标 | `metrics_daily` 表 + sidecar `stats` | 每日计数（写/检索/删除/清理），不泄露内容；外部 exporter 可后续接入 |
| 配置 | `serde` + TOML/env | 热更新参数与重启参数分开 |
| 密钥 | `keyring` / `zeroize` / `secrecy` | 系统钥匙串；敏感字段用完清零 |
| Git（Skill） | `git2` 或系统 `git` | MVP 可 shell out 到受控 `git`；避免自动拉取远端 |
| 迁移 | 自研 `m1_5_migrate`（`rusqlite`） | 预检/备份/DDL/校验；不依赖外部迁移框架 |
| 测试 | `cargo test` / `proptest` / `criterion` | 不变式属性测试与性能基准 |

> 当前 `rust/` 已实现 writer/read pool、同步写入、Admission（Extractor trait）、Dreaming（确定性 + LLM 建议与硬规则）、L0 渲染、FTS/LIKE/向量检索（native vec0 接线 + cosine 回退）、`GrantPolicy`（含 admin/auditor/break-glass）、`as_of_tx`、索引/Markdown/快照/清理 Worker、Git-backed Skill registry、forget/restore、多租户 Scope 路由、redaction、TOML/env 配置、能力探测、Unix/TCP sidecar、MCP stdio server、Claude Code hook adapter、通用 Adapter CLI、读取审计与 tracing；LLM 抽取/Embedding 支持 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 与 OpenAI Embeddings（真实 Anthropic 协议端点已验证）。**生产化 P0/P1/P2 已落地**：单进程单写者（`--with-worker` + 跨进程 `WriterLock`）、TCP token 鉴权并强制覆盖 actor、SQLCipher 静态加密（at-rest 已验证）+ keyfile/env 密钥、保留期自动过期调度、每 actor 限流 + 每 Scope 配额、关键写 `synchronous=FULL`、schema 版本门禁、就绪探针、优雅停机、JSON 日志、防篡改审计哈希链、Dockerfile/systemd/launchd。剩余为部署侧集成（OS keychain/密钥轮换、sqlite-vec 扩展产物 CI、发布签名、指标面板），见 `rust/README.md` 当前边界。

### 13.3.1 版本要求

| 依赖 | 最低版本 | 原因 |
|---|---|---|
| Rust | ≥ 1.80（edition 2021） | 参考实现 `rust-version`；生产可随 CI 提升 |
| `rusqlite` | ≥ 0.32（`bundled`, `load_extension`） | SQLite 驱动与扩展加载 |
| `tokio` | ≥ 1.40 | Worker / 网络异步运行时 |
| `reqwest` | ≥ 0.12（`rustls`） | LLM/Embedding HTTP |
| SQLite | ≥ 3.43（bundled 需确认编译选项） | FTS5 `contentless_delete`、`RETURNING` 等 |
| sqlite-vec | 视功能 | 元数据列/分区键能力随版本演进，上线前需做能力探测 |
| Git | ≥ 2.30 | 常规 |

> `memory_vec` 的 `float[1024]` 只是默认维度；必须与 `embed.dim` 一致。维度变更不能 `ALTER`，需新建影子 vec 表并切换（见 13.7）。

启动时执行**能力探测**（SQLite 版本、FTS5 可用、vec 扩展可加载、过滤能力），据此选择 7.3.3 中的权限前置实现形态（A/B/C）。

> Rust 参考 crate 提交 `Cargo.lock`；bundled SQLite 的 FTS5 / SQLCipher / sqlite-vec 编译选项需在 CI 与启动自检中探测。参考实现见 [`rust/`](rust/README.md)。

## 13.4 部署形态

```
┌──────────────── 单机（桌面/服务器） ────────────────────┐
│  Harness（Rust / TS / Python）                          │
│    ├─ crate / napi-rs addon / PyO3 / C ABI              │
│    └─ Memory Core (Rust)                                │
│         ├─ API 层（工具、Policy、Admission、Retriever）   │
│         ├─ Writer thread（单写者，BEGIN IMMEDIATE）      │
│         ├─ Read pool（WAL，只读连接）                    │
│         └─ tokio Worker（队列、Dreaming、清理）          │
│  数据目录：memory.db / views / skills / backups          │
└─────────────────────────────────────────────────────────┘
        │ HTTPS（可选）              │ 本地进程
   远程 LLM / Embedding         本地 Embedding / 小模型
```

| 形态 | 说明 |
|---|---|
| 内嵌（默认） | Rust core 作为 crate / `napi-rs` addon / `PyO3` 模块嵌入 Harness；writer 为专用线程，Worker 为 tokio runtime |
| Sidecar（非 Rust Harness 推荐） | `memoryd` Rust 进程通过 Unix Socket / 回环端口提供 API，供多个 Harness 实例共享同一用户数据；仍单写者，崩溃隔离更好 |
| 多用户服务端 | **每用户（或每租户）独立 SQLite 文件**，避免跨租户共享库；Rust 服务层做路由与限额 |
| 桌面 / 移动 | C ABI / `UniFFI` 绑定；移动端 Worker 受后台执行限制 |

> **MVP 写者模型**：Writer 为单线程，所有写事务走该线程；Worker 默认同进程 tokio runtime，SQLite 调用用 `spawn_blocking` 或专用线程。若改为 sidecar，仍由 sidecar 内**唯一 writer 线程**写同一 DB；禁止多个进程各自开写连接。
> **Team Scope**：MVP 不启用。每用户独立 SQLite 与 Team 共享记忆不兼容；M7 前需定义 Team/Project 共享库 + 用户库路由，或明确 Team 只存在于同一用户的多 Agent 内。详见附录 D.3.4。

## 13.5 配置

```yaml
memory:
  data_dir: ~/.harness/memory
  runtime:
    worker_threads: 2
    blocking_threads: 4
    read_pool_size: 4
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

> Rust 实现用 `serde` + TOML/env 解析配置；`runtime.worker_threads` / `blocking_threads` / `read_pool_size` 变更需重启。核心配置结构应与 `thiserror` 错误类型一起版本化，避免热更新时出现半解析状态。

> 新增配置项（`snapshot.transcript_redaction`、`index.watermark_mode`、`usage.citation_required`、`team_scope.enabled`、`skill.max_body_tokens`、`security.encrypt_views` 等）见附录 D.7；本节只列主干。
> `providers.llm.kind` ∈ `disabled | mock | openai-chat | openai-compatible | openai-responses | anthropic`；`providers.embedding.kind` ∈ `disabled | mock | openai | openai-compatible`。

## 13.6 备份与恢复

| 项 | 策略 |
|---|---|
| 在线备份 | SQLite Online Backup API 或 `VACUUM INTO`；每日 + 迁移前 + 大批量清理前；`memory_ops backup` 与 Worker `backup_create` 已实现 |
| 保留 | 滚动 N 份（默认 14 天）；与删除合规的披露保持一致 |
| Tombstone 日志 | 追加写、独立文件、更高频同步（防"复活"）；硬删除回执前必须 fsync |
| 恢复流程 | ① 恢复主库 → ② 重放 tombstone 日志 → ③ 完整性检查 → ④ `rebuild_indexes` → ⑤ 开放服务；`memory_ops restore` 内置 ①②③ |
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
* M1.5 参考迁移器：`rust/src/bin/m1_5_migrate.rs`（预检 → 备份 → DDL → 校验），SQL 在 `migrations/`。

## 13.8 资源与性能目标

| 维度 | 目标 |
|---|---|
| L0 渲染 | < 20ms（缓存命中 < 2ms） |
| memory_search P95 | < 150ms（10 万条/范围内） |
| 同步写入 P95 | < 30ms（不含 LLM） |
| 索引延迟 P95 | < 5s |
| Worker 内存 | < 300MB（不含本地模型） |
| 数据规模 | 单用户 10⁵ 记忆、10⁶ 原始事件稳定运行 |

> Rust 无 GC；写 P95 主要受事务长度、WAL fsync 与写通道排队影响。用 `criterion` 建基准，分别测：单写者吞吐、读池并发、L0 渲染、检索各路、index 追平时间；性能回归纳入 CI。

### 13.8.1 容量与扩展

* 向量量化降低体积；L2 超保留期自动清理；
* 超大规模（>10⁶ 记忆/用户）：按 Scope 分库（每 Scope 独立 SQLite 文件）+ 路由层，权限边界与物理边界对齐。

## 13.9 运行时可靠性

| 机制 | 说明 |
|---|---|
| 启动自检 | 能力探测、完整性检查、索引水位检查、未完成清理任务续跑；`selfcheck.rs` + `memoryd` 启动执行 |
| 看门狗 | Worker 心跳；租约回收 |
| CI | `.github/workflows/ci.yml`：fmt、clippy、三平台测试、`http-llm`、SQLCipher 构建、文档链接检查 |
| 优雅停机 | 停止领取新任务 → 等待当前事务 → checkpoint |
| 熔断 | LLM/Embedding 连续失败 → 暂停对应任务，保留队列 |
| Kill Switch | 全局开关：暂停记忆写入/注入（运维应急，见 14 章） |
| 阻塞隔离 | SQLite/文件/哈希等阻塞操作走专用线程或 `spawn_blocking`；tokio runtime 只跑网络/LLM |
| Panic 边界 | FFI/napi/PyO3/UniFFI 边界 `catch_unwind`；sidecar 由 supervisor 重启；核心返回 `Result`，不以 panic 表示业务错误 |
| 依赖可复现 | 提交 `Cargo.lock`；bundled SQLite 版本与编译选项随二进制固定；CI 复跑能力探测 |

## 13.10 平台差异

| 平台 | 注意 |
|---|---|
| macOS/Linux/Windows | 文件锁与 WAL 行为一致；路径与权限需适配；目标三元组：`aarch64-apple-darwin`、`x86_64-apple-darwin`、`x86_64-unknown-linux-musl`、`aarch64-unknown-linux-gnu`、`x86_64-pc-windows-msvc` |
| 交叉编译 | 用 `cross`/`cargo-zigbuild`；bundled SQLite 走 C 编译链，需在 CI 验证目标平台 |
| 加密 | SQLCipher 通过 `bundled-sqlcipher` 或系统 OpenSSL；注意 OpenSSL 许可与静态链接合规 |
| 签名/分发 | macOS notarization、Windows Authenticode；`cargo-dist` 或自建流水线 |
| 网络文件系统 | **禁止**将 SQLite 主库放在 NFS/SMB（WAL 不可靠） |
| 容器 | 数据目录挂载本地卷；备份卷独立；静态 musl 二进制便于最小镜像 |
| 移动端 | 资源受限：降低向量维度/量化，Worker 仅在充电/空闲时运行；通过 `UniFFI` 绑定，注意 iOS 后台限制 |
