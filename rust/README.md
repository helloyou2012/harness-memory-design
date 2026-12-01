# Rust 参考实现（M1.5 + Memory Core 骨架）

本 crate 是 [13-tech-deployment.md](../13-tech-deployment.md) 选定 **Rust** 后的参考实现，目前覆盖：

- `m1_5_migrate`：M1.5 迁移执行器（预检 → 备份 → 迁移 → 校验）。
- `src/db.rs`：单 writer 线程（同步写优先）+ 只读连接池。
- `src/write.rs`：同步写入内核（策略 → 证据 grounding → 幂等 → 冲突裁决 → 事务 + 索引/审计/队列）。
- `src/admission.rs`：事件选择（排除 injected/tombstoned）+ `Extractor` trait + 逐候选写入。
- `src/dreaming.rs` / `src/dreaming_llm.rs`：确定性整合 + LLM 建议（硬规则复核、user_stated 护栏）。
- `src/providers/`：`ChatModel`/`Embedder` 抽象、`MockChatModel`/`MockEmbedder`、`LlmExtractor`；可选 `http-llm` feature 提供 OpenAI Chat Completions、OpenAI Responses、Anthropic Messages 三种 chat 协议 + OpenAI embeddings。
- `src/dreaming.rs`：精确重复合并、证据反思、L1→L0 晋升、L0→L1 降级。
- `src/model.rs` / `src/policy.rs`：WriteIntent、Scope、Provenance、`LocalOwnerPolicy`、`GrantPolicy`（role_binding + purpose grant 快照）。
- `src/l0.rs`：pinned 保底 + priority 装填 + L0/delta 渲染。
- `src/index.rs`：`index_meta` 维护 + 可选 FTS5 upsert。
- `src/retrieval.rs`：结构化/文本（FTS 或 LIKE）/向量回退检索、RRF、kinds/as_of_valid/as_of_tx、读取侧 Policy、回表复核、`memory_read`。
- `src/vector.rs`：`VectorIndex` 抽象；`SqliteVecIndex`（原生 vec0）+ `FallbackIndex`（cosine 回退）。
- `src/views.rs`：Markdown 单条视图 + 按 Scope 的 L0 快照渲染 + 删除。
- `src/forget.rs` / `src/cleanup.rs`：`memory_forget`（同步阻断 + epoch + suppression）与异步清理（索引/向量/视图/内容），含 soft restore。
- `src/fanout.rs`：租户内跨库操作（用户数据删除、成员移除），带幂等重试。
- `src/backup.rs`：`VACUUM INTO` 在线备份、校验后恢复、tombstone 日志重放。
- `src/selfcheck.rs`：启动/巡检完整性检查（INV-1/2/10/11）+ 水位缺口自动修复入队。
- `src/metrics.rs`：`metrics_daily` 每日计数（write/search/read/forget/cleanup），sidecar `stats` 暴露。
- `src/storage.rs`：多租户 Scope 路由（用户库 / 共享 Project·Team 库）+ 新库 bootstrap + 成员管理（`tenant_member` → `role_binding`）。
- `src/client.rs`：`memoryd` 客户端（Unix socket 或 TCP）。
- `src/skill.rs`：SKILL.md + SQLite 生效状态/digest/usage；`git_skill.rs` 用系统 `git` 做 commit/show/checkout。
- `src/config.rs`：TOML + env 配置，校验并映射到 `DbConfig`。
- `src/capability.rs`：SQLite 版本、FTS5、load_extension、SQLCipher、sqlite-vec 探测。
- `src/retention.rs`：**P0** 保留期自动过期（raw_event 90d / candidate 30d / TTL / soft→hard / audit 365d），分批删除、sole-evidence 降级。
- `src/ratelimit.rs`：**P1** 每 actor 令牌桶限流 + 每 Scope 存储配额。
- `src/audit.rs`：**P2** 防篡改审计哈希链（append + verify_chain）。
- `src/keys.rs`：**P0** SQLCipher 密钥解析（keyfile 0600 优先于 env）+ 随机密钥生成。
- `src/bin/memoryd.rs`：Unix socket / TCP JSON-lines sidecar。**P0** token 鉴权并强制覆盖 actor（防伪造）；**P1** 限流/配额、`ready` 就绪探针、schema 版本门禁、优雅停机（SIGTERM→WAL checkpoint）、JSON 日志；`--with-worker` 单进程单写者。
- `src/bin/memoryd-mcp.rs`：MCP stdio server（initialize/tools/list/tools/call；`memory_context/search/read/write`）。
- `src/bin/claude_hook.rs`：Claude Code hook adapter（SessionStart/UserPromptSubmit/PreCompact/PostToolUse/Stop；epoch/delta + transcript）。
- `src/bin/memory_worker.rs`：队列 Worker；消费 index/render/extract_session/tombstone_cleanup/retention_sweep/backup；跨进程 `WriterLock`。
- `src/bin/memory_adapter.rs`：通用 Adapter CLI（context/start/event/end/search/read），供 Codex/OpenCode/Pi 或 shell wrapper 使用。
- `src/bin/memory_ops.rs`：运维 CLI（backup / restore / check / pending）。
- `protocol/memory-protocol-v1.md`：多框架 Memory Protocol v1 + MCP profile。
- `src/idempotency.rs`：写接口幂等表 helper。
- `src/redaction.rs`：`session_memory_span` 记录与 transcript redaction（倒序 span 处理）。
- `src/worker.rs`：统一任务分发器（lease→work→complete 分离事务，避免嵌套死锁）、`run_worker_loop`、`WriterLock`、tokio `spawn_blocking` 桥。
- 读写路径带 `tracing` span；审计写入哈希链 `audit_log`。
- `deploy/`：Dockerfile、systemd unit、launchd plist。
- `tests/*`：默认 **157** 个测试；`http-llm` **164**；`sqlcipher` **159**。
  含 retention(5)、ratelimit/ready/quota/schema-gating(4)、audit-chain(2)、keys(3)、SQLCipher 加密(2)、in-process worker(3)、真实 LLM 集成(2，env 门控)。

`cargo clippy --all-targets` 为 0 warning；CI 见 `.github/workflows/ci.yml`。

**P0/P1/P2 生产化已落地**（详见文末“当前边界”）。真实 LLM 集成已对 Anthropic 协议端点验证通过（env 门控，密钥不入库）。

## 目录

```
rust/
├── Cargo.toml
├── Cargo.lock                 # 参考应用，提交锁文件
├── src/
│   ├── lib.rs                 # 模块导出
│   ├── error.rs               # MemoryError / Result
│   ├── util.rs                # now_ms / sha256_hex
│   ├── config.rs              # TOML/env config + validation
│   ├── capability.rs          # SQLite/FTS5/SQLCipher/sqlite-vec probes
│   ├── model.rs               # Kind/Provenance/Scope/WriteIntent/CommitResult
│   ├── policy.rs              # Policy trait + LocalOwnerPolicy + GrantPolicy
│   ├── db.rs                  # writer thread + read pool + audit_read
│   ├── write.rs               # synchronous MemoryWriter kernel
│   ├── admission.rs           # event selection + Extractor trait
│   ├── dreaming_llm.rs        # LLM merge/reflect + hard-rule checks
│   ├── forget.rs              # memory_forget + soft restore
│   ├── cleanup.rs             # tombstone cleanup phases
│   ├── storage.rs             # multi-tenant scope router + membership + bootstrap
│   ├── fanout.rs              # cross-DB tenant operations (retrying)
│   ├── backup.rs              # VACUUM INTO backup + tombstone-replayed restore
│   ├── selfcheck.rs           # integrity checks + watermark repair
│   ├── metrics.rs             # metrics_daily counters
│   ├── client.rs              # memoryd client (unix/tcp)
│   ├── providers/             # ChatModel/Embedder + LlmExtractor + optional HTTP
│   │   ├── chat.rs            # ChatModel + MockChatModel
│   │   ├── embedding.rs       # Embedder + MockEmbedder
│   │   ├── extractor.rs       # LlmExtractor
│   │   └── http.rs            # OpenAI Chat/Responses + Anthropic + embeddings
│   ├── dreaming.rs            # consolidate/reflect/promote/demote
│   ├── l0.rs                  # pinned reserve + L0/delta render
│   ├── index.rs               # index_meta + optional FTS5 upsert
│   ├── retrieval.rs           # search + RRF + finalize + memory_read
│   ├── vector.rs              # portable cosine fallback table
│   ├── views.rs               # Markdown record view + L0 snapshot
│   ├── skill.rs               # Skill registry + digest + usage
│   ├── git_skill.rs           # system-git commit/show/checkout
│   ├── idempotency.rs         # idempotency table helper
│   ├── redaction.rs           # memory span + transcript redaction
│   ├── worker.rs              # queue processing + tokio bridge
│   ├── bin/m1_5_migrate.rs    # 迁移执行器
│   ├── bin/memoryd.rs         # Unix socket sidecar
│   ├── bin/memoryd-mcp.rs     # MCP stdio server
│   ├── bin/claude_hook.rs     # Claude Code hook adapter
│   ├── bin/memory_worker.rs   # queue/admission/cleanup worker
│   ├── bin/memory_adapter.rs  # generic adapter CLI
│   └── bin/memory_ops.rs      # backup/restore/check CLI
├── tests/
│   ├── common/mod.rs          # 测试 fixture / event / intent helpers
│   ├── config.rs              # TOML/env validation
│   ├── core.rs                # writer/read pool/redaction/worker/audit
│   ├── write_path.rs          # create/idempotency/grounding/conflict
│   ├── admission.rs           # event filtering + extractor delegation
│   ├── llm_extractor.rs       # grounded LLM extraction + retry/budget
│   ├── embedding.rs           # mock embedding -> vector fallback
│   ├── http_provider.rs       # OpenAI-compatible chat/embeddings (feature http-llm)
│   ├── dreaming.rs            # consolidate/reflect/promote/demote
│   ├── l0_render.rs           # L0 render + budget + tombstone
│   ├── retrieval.rs           # structured/text/vector/RRF/read
│   ├── policy_grants.rs       # role_binding + purpose grant policy
│   ├── git_skill.rs           # commit/register/load + path traversal
│   ├── mcp_conformance.rs     # initialize/tools/context/search/read/write
│   ├── claude_hook.rs         # SessionStart/UserPromptSubmit/PostToolUse/Stop
│   ├── sidecar.rs             # Unix socket health/search/read/write
│   ├── worker_index.rs        # queue → index/watermark
│   ├── worker_extract.rs      # extract_session → LlmExtractor
│   ├── dreaming_llm.rs        # merge/reflect hard rules + guardrail
│   ├── forget_cleanup.rs      # forget/restore/cleanup phases
│   ├── storage_router.rs      # tenant/scope routing + membership + fanout
│   ├── metrics.rs             # daily counters + snapshot
│   ├── backup_selfcheck.rs    # backup/restore/selfcheck/ops/fanout retry
│   ├── sqlite_vec_native.rs   # opt-in real vec0 KNN (env-gated)
│   ├── generic_adapter.rs     # adapter CLI over TCP
│   ├── views_worker.rs        # Markdown/snapshot render worker
│   ├── skills.rs              # activate/load/digest/usage
│   ├── invariants.rs          # INV-1/2/9/10/11/13/15
│   └── migration.rs           # 迁移二进制端到端
└── README.md
```

迁移 SQL 在 [`../migrations/`](../migrations/README.md)；`0000_baseline.sql` 同时用于测试和新租户建库。Rust 通过 `include_str!` 把 SQL 编进二进制，运行时不依赖仓库路径。

## 依赖

| crate | 用途 |
|---|---|
| `rusqlite`（`bundled`） | SQLite 驱动；编译内置 SQLite，避免系统库版本漂移 |
| `rusqlite`（`load_extension`） | `capability` 探测/加载 sqlite-vec |
| `crossbeam-channel` | writer 的 sync/background 优先队列 |
| `thiserror` | `MemoryError` |
| `tokio`（`rt`/`macros`/`time`） | Worker 的 `spawn_blocking` 桥；后续接入网络/LLM |
| `serde` / `serde_json` | WriteIntent/CommitResult、幂等结果、任务 payload、sidecar |
| `sha2` / `hex` | 内容哈希、幂等请求哈希、quote hash、skill digest |
| `ulid` | 记忆 ID（`P-`/`F-`/... + ULID） |
| `toml` | 配置文件解析 |
| `tracing` / `tracing-subscriber` | 写入/检索/Worker span 与 sidecar 日志 |
| `anyhow` | 迁移 CLI / sidecar / 测试错误上下文 |
| `reqwest`（optional，`http-llm`） | OpenAI-compatible chat completions |
| 系统 `git` | Skill 仓库 commit/show/checkout |

`Cargo.toml` 的 `rust-version = "1.80"`、`edition = "2021"`。生产核心建议在此基础上增加：

| 领域 | 建议 crate |
|---|---|
| HTTP/LLM | `reqwest` + `rustls` |
| 规范化 | `unicode-normalization` / `regex` |
| 密钥 | `keyring` / `zeroize` / `secrecy` |
| 属性测试 | `proptest` |
| 基准 | `criterion` |

## 构建与运行

```bash
# 迁移
cargo run --manifest-path rust/Cargo.toml --release --bin m1_5_migrate -- \
  --db ~/.harness/memory/memory.db --backup

# 只看 SQL
cargo run --manifest-path rust/Cargo.toml --bin m1_5_migrate -- \
  --db ~/.harness/memory/memory.db --dry-run

# 本地 sidecar（Unix socket，JSON lines）
cargo run --manifest-path rust/Cargo.toml --release --bin memoryd -- \
  --db ~/.harness/memory/memory.db --socket ~/.harness/memory/memoryd.sock

# MCP stdio server（供 Claude Code / Codex / OpenCode 等 MCP 客户端启动）
cargo run --manifest-path rust/Cargo.toml --release --bin memoryd-mcp -- \
  --db ~/.harness/memory/memory.db --actor u1 --scope user:u1 --policy local

# 运维：备份 / 恢复 / 巡检
cargo run --manifest-path rust/Cargo.toml --release --bin memory_ops -- \
  backup --db ~/.harness/memory/memory.db --to ~/.harness/memory/backups/manual.db
cargo run --manifest-path rust/Cargo.toml --release --bin memory_ops -- \
  check --db ~/.harness/memory/memory.db --repair

# 队列/异步准入 Worker
cargo run --manifest-path rust/Cargo.toml --release --bin memory_worker -- \
  --db ~/.harness/memory/memory.db --config ~/.harness/memory/memory.toml

# 测试（默认）
cargo test --manifest-path rust/Cargo.toml

# 测试 HTTP provider
cargo test --manifest-path rust/Cargo.toml --features http-llm
```

## 与设计文档的对应

| 设计点 | 实现/说明 |
|---|---|
| 13.2 语言与运行时 | 本 crate 为 Rust 参考实现 |
| 13.3 组件清单 | `rusqlite`/`crossbeam-channel`/`tokio`/`thiserror` 已接入；`reqwest`/`tracing` 待接入 |
| 13.4 部署形态 | 迁移 CLI 可独立运行；Memory Core 可作为 crate / napi-rs / sidecar |
| 04 准入 grounding | `write.rs`：`user_stated` 要求 `role=user` 且 quote 可在 payload 定位 |
| 05 L0 | `l0.rs`：pinned 保底 + priority 装填 + `<memory_core>`/`<memory_delta>` 渲染 |
| 06 同步写入 | `write.rs`：LocalOwnerPolicy → 证据校验 → 幂等 → 冲突裁决 → 事务 + 队列/审计 |
| 06 幂等 | `idempotency.rs` + `write.rs`：同 key 不同 payload → `IdempotencyMismatch` |
| 06 冲突 | `write.rs`：同内容 confirm、用户更正 supersede、同级 dispute、低等级 `LowerRank` |
| 03/07 索引 | `index.rs`：`index_meta` + 可选 FTS5；无 FTS 时检索回退 LIKE |
| 07 检索 | `retrieval.rs`：结构化 + 文本 + 向量回退 + RRF + kinds/as_of_valid + 回表复核 + 近期写入补充召回 |
| 07 历史 | `as_of_tx` 选择 `tx_from <= t < tx_to` 的版本；`memory_read` 可指定 version |
| 07 向量 | `vector.rs`：`memory_embedding` BLOB + Rust cosine；`providers/embedding.rs` + `vector::embed_record` |
| 07 读取 | `retrieval::memory_read`：当前/指定版本、读取侧 Policy、证据引用、关系边 |
| 04 准入 | `admission.rs`：排除 injected/tombstoned；`Extractor` trait；逐候选写入，Grounding/LowerRank/Denied 跳过 |
| 04 LLM 抽取 | `providers/extractor.rs`：随机边界数据区、JSON Schema、quote/role 二次 grounding、retry/预算；`providers/http.rs` 支持 OpenAI Chat Completions / OpenAI Responses / Anthropic Messages |
| 08 Dreaming | `dreaming.rs`：精确重复合并、证据反思、L1→L0 晋升、L0→L1 降级 |
| 11 Skill | `skill.rs`：SKILL.md digest、active/disabled 切换、加载校验、使用统计 |
| 10 读取/写入 Policy | `policy.rs`：`GrantPolicy` 从 `role_binding` + `grant_record` 加载快照；purpose 不匹配/撤回即拒绝 |
| 02/05 Markdown 视图 | `views.rs`：单条 Markdown + 按 Scope 的 L0 快照；Worker 原子写入 |
| 08 索引/渲染 Worker | `worker.rs`：`process_one`/`process_all` 消费 `index_upsert`、`watermark_repair`、`markdown_render`、`snapshot_refresh` |
| 08 异步准入 Worker | `bin/memory_worker.rs`：消费 `extract_session`、`tombstone_cleanup`；lease/complete/fail 分离事务 |
| 09 删除/恢复 | `forget.rs`：同步 tombstone + suppression + epoch；`restore` 走恢复窗口 |
| 09 清理 | `cleanup.rs`：索引/向量/视图/内容分阶段，幂等可续跑 |
| 13.4 多租户 | `storage.rs`：用户库按用户、Project/Team 按 Scope 分库；新库 bootstrap |
| 多框架接入 | `bin/memory_adapter.rs` + `client.rs`：Unix socket / TCP；context/event/end/search/read |
| 11 SQLCipher | `--features sqlcipher` + `sqlite.encryption` + `HARNESS_MEMORY_DB_KEY` |
| 13/14 指标 | `metrics.rs` + sidecar `stats`；CI 见 `.github/workflows/ci.yml` |
| 13.6 备份/恢复 | `backup.rs`：`VACUUM INTO`、integrity_check、tombstone 日志重放、`memory_ops` |
| 13.9 启动自检 | `selfcheck.rs`：INV-1/2/10/11 计数 + 水位修复入队；`memoryd` 启动时执行 |
| 12/13 恢复防复活 | `pending_revivals` + `restore` 重放；备份含删除记录时阻断复活 |
| 多租户成员 | `storage.rs` `tenant_member` ↔ `role_binding`；`fanout.rs` 跨库删除/移除 |
| 06/09/10 transcript redaction | `redaction.rs` + `session_memory_span`，倒序 span 处理 |
| 08 任务队列 | `worker.rs`：lease/complete/fail + tokio bridge |
| 13.5 配置 | `config.rs`：TOML/env、校验、`DbConfig`/views/skills 派生路径 |
| 13.3/13.9 能力探测 | `capability.rs`：SQLite/FTS5/load_extension/SQLCipher/sqlite-vec |
| 13.4 部署 | `bin/memoryd.rs`：Unix socket sidecar；health/search/read/write/l0 |
| 多框架接入 | `protocol/memory-protocol-v1.md` + `bin/memoryd-mcp.rs`：MCP tools/tools call；MCP 写入固定 candidate |
| Claude Code | `adapters/claude-code/` + `bin/claude_hook.rs`：SessionStart/UserPromptSubmit 注入 L0，PostToolUse 采集，Stop 入队抽取 |
| 11 Skill Git | `git_skill.rs`：系统 git commit/show/checkout；SkillRegistry 从 commit 注册 |
| 10/14 审计 | `MemoryDb::audit_read` + sidecar 读取审计；写入路径已有 audit_log |
| 14 可观测性 | `tracing` span 覆盖写入/检索/Worker；sidecar 初始化 subscriber |
| 附录 D.9 M1.5 | `m1_5_migrate` + `tests/invariants.rs` |
| 附录 B.3 | SQL 在 `../migrations/`，由 `include_str!` 嵌入 |

## 并发模型（生产实现约定）

- **单写者线程**：`db.rs` 的 writer 线程 + sync/background 两个有界通道；writer 先清空 sync 队列，再处理 background。
- **读连接池**：`db.rs` 的 `ReadPool` 复用只读连接；读事务不跨 LLM 调用持有。
- **tokio 只负责网络/LLM/Embedding**：`worker::lease_task_async` 用 `tokio::task::spawn_blocking` 调 SQLite，避免阻塞 async runtime。
- **Worker**：`worker.rs` 实现 lease/complete/fail；同进程 tokio 任务或独立 `memoryd` sidecar；若 sidecar，必须保持“单 writer 进程 + IPC 队列”。

## 说明

- 本 crate 是参考骨架，不是完整服务；生产实现应把 SQL 迁移、状态机、幂等与 invariant 检查纳入同一核心库。
- `Cargo.lock` 建议提交，保证迁移工具的依赖可复现。
- `rusqlite` bundled SQLite 的 FTS5/SQLCipher/sqlite-vec 能力需在启动时做能力探测；`load_extension` feature 已开启，但 sqlite-vec 的实际加载与版本兼容仍需验证。

## 当前边界（v0.6 · 生产化）

已实现并有测试覆盖：

| 领域 | 状态 |
|---|---|
| 存储 / 单写者 / 读池 / 审计哈希链 | ✅ |
| 同步写入 / 冲突 / 幂等 / grounding | ✅ |
| Admission（trait + LLM extractor） | ✅（mock/HTTP，真实端点已验证） |
| Dreaming（确定性 + LLM 建议与硬规则） | ✅ |
| L0 渲染 / delta / 冻结 | ✅ |
| 检索（结构化/BM25/FTS/LIKE/向量回退/native vec0 接线） | ✅ |
| 读取 Policy（role_binding + purpose grant + admin/auditor/break-glass） | ✅ |
| Forget / cleanup / soft restore | ✅ |
| Markdown 视图 / 快照渲染与删除 | ✅ |
| Skill registry + Git | ✅ |
| 多租户 Scope 路由 + 成员管理 + 跨库 fan-out（幂等重试） | ✅ |
| Sidecar（Unix + TCP）/ MCP / Claude hook / 通用 Adapter | ✅ |
| 配置 / 能力探测 / tracing / JSON 日志 | ✅ |
| **P0 单进程单写者**（`--with-worker` + `WriterLock`） | ✅ |
| **P0 传输鉴权 + actor 强制覆盖**（TCP 必须 token） | ✅ |
| **P0 SQLCipher 静态加密**（构建 + at-rest 验证 + keyfile/env 密钥） | ✅ |
| **P0 保留期自动过期**（retention_sweep 调度） | ✅ |
| **P1 限流 / 每 Scope 配额 / 就绪探针 / schema 门禁 / 优雅停机 / 关键写 FULL 持久化** | ✅ |
| **P2 审计哈希链 / 真实 LLM 集成 / Dockerfile·systemd·launchd** | ✅ |

仍需真实环境或产品决策（不阻塞单机生产）：

- **SQLCipher + FTS5 + sqlite-vec 组合 CI**：SQLCipher 已单独构建并通过 at-rest 测试；三者组合的 CI 矩阵需在具备 OpenSSL/扩展产物的 runner 上跑。
- **原生 sqlite-vec 真实 KNN**：`SqliteVecIndex` 已实现；`sqlite_vec_native` 测试在提供 `HARNESS_SQLITE_VEC_PATH` 时运行。
- **密钥轮换 / OS keychain 托管**：`keys.rs` 支持 keyfile/env；接 OS keychain/KMS 属部署侧集成。
- **Codex / OpenCode 原生插件**：目前用通用 `memory_adapter` + MCP 覆盖（见 `adapters/`）。
- **发布签名 / 交叉编译产物**：CI 已建矩阵；签名/notarization 属发布流水线。
- **指标面板 / 成本告警**：`metrics_daily` + `stats` 已暴露；Grafana/告警规则属运维侧。
