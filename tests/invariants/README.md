# M1.5 不变式测试骨架

本目录是 [附录 D.8](../../appendix-d-state-lifecycle.md) 中 INV-9～15 的可执行参考测试。它验证**迁移后的 schema 与不变式查询**，不替代对真实服务代码的集成/属性测试。

## 文件

| 文件 | 作用 |
|---|---|
| [`invariants.sql`](invariants.sql) | 违例查询；每段以 `-- name:` 标记，返回行即表示违例 |
| [`../../rust/tests/invariants.rs`](../../rust/tests/invariants.rs) | Rust `#[test]`；内存 SQLite，应用 baseline fixture + M1.5 迁移 |
| [`../../rust/tests/migration.rs`](../../rust/tests/migration.rs) | 迁移二进制端到端测试（备份、预检中止、dry-run、重跑 no-op） |
| [`../fixtures/baseline.sql`](../fixtures/baseline.sql) | v0.3 基线 fixture（不含 FTS5 / sqlite-vec / Skill 表） |

## 运行

```bash
cargo test --manifest-path rust/Cargo.toml
```

使用 Rust + `rusqlite`（bundled SQLite）；测试不依赖外部数据库或服务。

## 覆盖矩阵

| 测试 | 不变式 / 机制 |
|---|---|
| `test_m1_5_schema_objects_exist` | M1.5 表/字段/`restored` 状态存在 |
| `test_inv1_single_current_version` | INV-1：每个 record 至多一个 `tx_to IS NULL` 版本 |
| `test_inv2_tombstoned_not_in_index` | INV-2：tombstoned/quarantined 不留在索引元数据 |
| `test_inv9_soft_restore_removes_suppression` | INV-9：soft restore 恢复状态、移除 suppression、标记 tombstone `restored` |
| `test_inv10_current_version_requires_evidence` | INV-10：current version 必须有证据（或 `user_confirm`） |
| `test_inv11_watermark_gap_detected` | INV-11：水位以下不能有未索引记录 |
| `test_inv13_user_stated_grounding` | INV-13：`user_stated` 证据必须来自 `role='user'` |
| `test_tombstone_partial_unique` | 同一 target+mode 只能有一个 pending/running tombstone |
| `test_index_meta_unique` | `index_meta(record_id, version)` 唯一 |
| `test_idempotency_mismatch` | D.5：同 key 不同 payload → `IDEMPOTENCY_MISMATCH` |
| `test_epoch_token_changes` | D.3：任一 scope epoch 变化 → token 变化；scope 顺序无关 |
| `test_pinned_budget_not_silently_evicted` | INV-15：pinned 优先装入；超预算显式 `BUDGET_EXCEEDED` |

迁移二进制另有 3 个端到端测试（`rust/tests/migration.rs`）：备份 + 迁移成功、重复 `index_meta` 预检中止且不落 DDL、`--dry-run` 不改库。

Memory Core 骨架另有 9 个测试（`rust/tests/core.rs`）：writer/read pool 可见性、并发写串行化、panic 回滚、redaction 倒序 span/失败回滚、幂等、worker lease/complete、tokio `spawn_blocking` 桥、读取审计。

同步写入与 L0 渲染另有 17 个测试（`rust/tests/write_path.rs`、`rust/tests/l0_render.rs`）：创建/幂等/grounding/更正/确认/低等级拒绝/同级争议/行版本冲突/缺失或 tombstoned 证据/非法 intent/推断 candidate、L0 pinned/预算/tombstone 排除/sensitivity high/scope 过滤/delta。

检索另有 10 个测试（`rust/tests/retrieval.rs`）：结构化 + 文本 + 向量回退检索、tombstone 过滤、Scope 隔离、近期写入补充召回、`memory_read` 证据引用/越权、kinds 过滤、`as_of_valid`、`as_of_tx` 历史版本、空查询拒绝、cosine 排序。

索引 Worker 另有 4 个测试（`rust/tests/worker_index.rs`）：`index_upsert`/`watermark_repair` 消费、非法 payload、未知任务类型、已删除记录任务 no-op complete。

Markdown/快照 Worker 另有 1 个测试（`rust/tests/views_worker.rs`）：写入后渲染单条 Markdown 与 Scope 级 `core.md`，并确认队列清空。

Policy 另有 5 个测试（`rust/tests/policy_grants.rs`）：reader 有 purpose grant 可读、缺失/撤回 grant、purpose 不匹配、reader 不可写/editor 可写、policy 与 actor 绑定。

Admission 另有 5 个测试（`rust/tests/admission.rs`）：注入/tombstoned 事件过滤、grounding 失败跳过、extractor 错误传播、已有摘要传递、policy 拒绝跳过。

LLM 抽取另有 8 个默认测试（`rust/tests/llm_extractor.rs`）：user_stated grounding、prompt 数据区/边界、错误 role/quote 跳过、非 JSON 拒绝、驱动 Admission、inferred candidate、transient retry、token budget。

异步准入另有 1 个默认测试（`rust/tests/worker_extract.rs`）：`memory_worker` 消费 `extract_session`，mock LlmExtractor 写入 active 记录。

Embedding 另有 1 个默认测试（`rust/tests/embedding.rs`）：MockEmbedder → `memory_embedding` → vector search。启用 `http-llm` 后另有 5 个 HTTP provider 测试（`rust/tests/http_provider.rs`）：OpenAI Chat、Chat error、OpenAI Embeddings、Anthropic Messages、OpenAI Responses。

Dreaming 另有 3 个测试（`rust/tests/dreaming.rs`）：精确重复合并、反思 supported/no-evidence/tombstoned、L1→L0 晋升与 L0→L1 降级。

Skill 另有 2 个测试（`rust/tests/skills.rs`）：register/activate/load、digest 篡改拒绝、单 active 切换、usage 记录。

配置另有 5 个测试（`rust/tests/config.rs`）：默认配置、TOML 加载、非法配置拒绝、`from_config` 创建数据目录、provider 协议 kind 校验。

Git Skill 另有 2 个测试（`rust/tests/git_skill.rs`）：commit/register/activate/load、旧 commit 可读、路径穿越拒绝。

Sidecar 另有 1 个测试（`rust/tests/sidecar.rs`）：Unix socket health/search/read/write。

MCP conformance 另有 1 个测试（`rust/tests/mcp_conformance.rs`）：initialize、tools/list、memory_context/search/read/write、MCP 写入 candidate、未知工具错误。

Claude Code hook 另有 1 个测试（`rust/tests/claude_hook.rs`）：SessionStart/UserPromptSubmit 注入 L0、delta、删除后全量刷新、显式“记住” user_stated 写入、PostToolUse 采集、Stop transcript 导入与 extract_session 入队。

能力探测另有 1 个单元测试（`rust/src/capability.rs`）：SQLite/FTS5 探测。

## 扩展方式

1. **新增不变量查询**：在 `invariants.sql` 加一段 `-- name: invN_xxx`，返回违例行。
2. **新增场景**：在 `rust/tests/invariants.rs` 中 seed 数据，调用 `violations(&conn, &queries, "invN_xxx")`。
3. **迁移变更**：先更新 `migrations/0000_baseline.sql` 与 `migrations/0001_m1_5_schema.sql`，再补测试；baseline 同时用于建库，权威 schema 仍是附录 B/B.3。

## 限制

- 使用内存 SQLite 与精简 fixture，不包含 FTS5、sqlite-vec、Skill 表；索引/向量一致性需在集成测试中覆盖。
- 不执行真实的 Admission/Writer/Retriever/Dreaming 代码；`user_stated` grounding、Reflection 护栏、transcript redaction 的端到端行为仍需服务层测试。
- `INV-14`（Reflection 不得单独降级 `user_stated`）是流程约束，当前测试骨架未覆盖；应在 Dreaming 任务的集成测试中实现。
- `test_pinned_budget_not_silently_evicted` / `test_idempotency_mismatch` 中的 `render_l0`、`put_idempotent` 是**参考算法**，用于固定语义；生产实现应在 Rust 核心模块中复用同一规则。

## 其它 Rust 测试

| 套件 | 覆盖 |
|---|---|
| `rust/tests/dreaming_llm.rs` | LLM 合并/反思的硬规则：新增事实拒绝、未知引用拒绝、user_stated 护栏、inferred 可失效 |
| `rust/tests/forget_cleanup.rs` | forget 立即阻断、指数/epoch、suppression、清理各阶段、soft restore、恢复窗口 |
| `rust/tests/storage_router.rs` | 多租户分库、写入不串库、group、bootstrap 幂等、路径不越界、成员同步 role_binding、跨库 fanout |
| `rust/tests/metrics.rs` | 写/候选/forget 计数、按 UTC 日聚合、累加语义 |
| `rust/tests/sqlite_vec_native.rs` | 加载真实 vec0 时的 KNN/删除（无扩展则跳过） |
| `rust/tests/backup_selfcheck.rs` | 备份一致性、恢复校验、tombstone 重放防复活、selfcheck/水位修复、fan-out 重试幂等、`memory_ops` CLI |
| `rust/tests/generic_adapter.rs` | `memory_adapter` 全流程（start/context/event/search/read/end）走 TCP |
| `rust/tests/embedding.rs` | MockEmbedder、`memory_embedding`、`FallbackIndex`、`SqliteVecIndex` 维度/缺失表 |
| `rust/tests/llm_extractor.rs` | grounded 抽取、重试、token 预算 |
| `rust/tests/http_provider.rs`（feature） | OpenAI Chat / Responses / Anthropic / Embeddings |
| `rust/tests/sidecar.rs` | Unix socket 与 TCP 传输 |

## 与设计文档的关系

- 不变式定义：附录 D.8，以及 [14-observability-testing.md](../../14-observability-testing.md) 的 14.6.2。
- 删除/恢复语义：附录 D.2/D.3。
- 幂等语义：附录 D.5。
- 落地顺序：附录 D.9（M1.5 → M2 → M3 → M4）。
