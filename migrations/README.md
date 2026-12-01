# M1.5 迁移脚本

本目录是 [附录 D.9](../appendix-d-state-lifecycle.md) 中 **M1.5 语义增量**的迁移 SQL 与说明，对应 [附录 B.3](../appendix-b-ddl.md) 的增量 DDL。Rust 执行器见 [`../rust/src/bin/m1_5_migrate.rs`](../rust/src/bin/m1_5_migrate.rs)。

## 文件

| 文件 | 作用 |
|---|---|
| `0000_baseline.sql` | v0.3 基线 schema；新租户/新 Scope 建库时先行应用 |
| `0001_m1_5_schema.sql` | 字段/表增量、`tombstone` 重建（加入 `restored`）、唯一索引 |
| `0001_m1_5_backfill.sql` | `created_by` 回填、`policy_epoch.updated_at`、初始水位、维护任务 |
| `0002_m1_5_validation.sql` | 迁移后校验查询（INV-1/10/11、重复索引、重复 tombstone 等） |
| [`../rust/src/bin/m1_5_migrate.rs`](../rust/src/bin/m1_5_migrate.rs) | 迁移执行器（Rust + `rusqlite` bundled SQLite） |

## 前置条件

1. 数据库是 **v0.3 基线**（存在 `schema_version`，版本为 1）。
2. 停止所有写入进程（API、Worker、Harness）。
3. 建议先做备份；`--backup` 会用 `VACUUM INTO` 生成同目录备份。
4. 迁移前会做两项预检；任一失败会**在 DDL 之前中止**：
   - `index_meta` 是否存在重复 `(record_id, version)`；
   - `tombstone` 是否存在同一 `(target_type, target_id, mode)` 的多个 `pending/running`。

   如失败：索引重复先执行 `index.rebuild`；tombstone 重复需人工确认保留哪一条。

## 执行

```bash
cargo run --manifest-path rust/Cargo.toml --release --bin m1_5_migrate -- \
  --db ~/.harness/memory/memory.db --backup
```

或先构建再运行：

```bash
cargo build --manifest-path rust/Cargo.toml --release --bin m1_5_migrate
./rust/target/release/m1_5_migrate --db ~/.harness/memory/memory.db --backup
```

只看 SQL、不改库：

```bash
cargo run --manifest-path rust/Cargo.toml --bin m1_5_migrate -- \
  --db ~/.harness/memory/memory.db --dry-run
```

已迁移的库会直接返回 `already at schema version 2; nothing to do`。

## 迁移做了什么

1. 增加 `memory_record` 的生命周期字段（`created_by`、`status_before_*`、`deleted_at`）。
2. `policy_epoch` 增加 `l0_version` 与 `updated_at`，把权限 epoch 与 L0 渲染版本分开。
3. `suppression` 增加 `tombstone_id`，支持 soft restore 精确移除指纹。
4. `raw_event` 增加 `redaction_state`；`memory_version` 增加 `token_count`。
5. `task_queue` 增加 `lease_token` / `lease_owner`，支持租约 fencing。
6. 重建 `tombstone` 表，把 `cleanup_state` 扩展到 `restored`（SQLite 不能原地修改 CHECK）。
7. 创建 `memory_tag`、`memory_usage`、`idempotency`、`change_batch`、`index_watermark`、`session_scope`、`session_memory_span`、`dispute_group` / `dispute_member`。
8. 建立 `index_meta(record_id, version)` 唯一索引与 tombstone 活跃唯一索引。
9. 创建 `memory_embedding` 可移植向量回退表、`skill_registry` / `skill_usage` Skill 生效与使用统计表。
10. 回填 `created_by`（取首条证据事件的 `owner_user`）、`policy_epoch.updated_at`，初始化 `index_watermark=0`，并投递 `watermark_repair` / `tag_normalize` 任务。

## 迁移后

```bash
# 执行器在迁移后自动跑 0002_m1_5_validation.sql；也可手动执行：
sqlite3 ~/.harness/memory/memory.db < migrations/0002_m1_5_validation.sql

# Rust 不变式测试
cargo test --manifest-path rust/Cargo.toml
```

然后启动服务，确认：

- `watermark_repair` 任务完成，`index_watermark` 变为连续低水位；
- `tag_normalize` 任务按计划生成/归并 `memory_tag`；
- 启动自检通过（索引水位、唯一当前版本、tombstone 残留）。

## 回滚

SQLite 的 `ALTER TABLE`/表重建无法原地回滚。**回滚 = 停止服务、恢复迁移前备份**。因此：

- 生产库必须使用 `--backup`；
- 若迁移后校验失败，`m1_5_migrate` 会保留已提交的迁移并提示恢复备份；不要在同一库上反复重试。

## 已知限制

- 迁移前已 `tombstoned` 的记录没有可靠的 `status_before_tombstone`，默认不可 soft restore；需要恢复时人工确认原状态。
- `created_by` 只能尽力回填；无证据记录的 `created_by` 为 `NULL`，editor “删除自己创建”的判定对这类历史记录不可用。
- `index_watermark` 初始为 0，`watermark_repair` 完成前补充召回可能扫描较多记录；这是保守的可用性选择。
- `memory_tag` 不在迁移中从历史文本反推，统一交给 `tag_normalize`。
- 若基线库的 `tombstone`/`index_meta` 已有重复数据，迁移会中止而不是猜测合并策略。

## 与设计文档的关系

- 状态/删除/恢复语义：附录 D.2、D.3。
- 幂等与并发：附录 D.5。
- 数据模型增量：附录 D.6。
- 落地顺序：附录 D.9。
