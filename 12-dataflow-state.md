# 12 关键数据流与状态流转

> 状态迁移、删除传播与幂等矩阵以[附录 D](appendix-d-state-lifecycle.md)为准；本章与附录 D 冲突时，以附录 D 为准。

本章以时序视角串联前述模块，给出各关键流程的端到端步骤、一致性点与失败处理。

## 12.1 同步写入流程

```
用户："请记住：我们项目用 Bun。"
 Harness ──► 意图识别(保存) ──► WriteIntent(origin=sync_user, prov=user_stated)
 API     ──► Policy.check(write)                    ─ 拒绝 → DENIED
         ──► 敏感过滤                                ─ 命中 → BLOCKED_SENSITIVE
         ──► 规范化 + idem_key
 Core    ──► BEGIN IMMEDIATE
              抑制名单/Tombstone 检查
              幂等检查
              冲突裁决
              写 record/version/evidence/edge
              涉及 L0 → l0_version++
              入队 index_upsert / markdown_render / snapshot_refresh
              写 audit_log
            COMMIT
 Harness ◄── {record_id, version, status}
 Harness ──► 若会话已冻结且涉及 L0 → 追加 memory_delta
 Worker  ──► 更新 FTS5 / vec / Markdown（最终一致）
```

| 一致性点 | 保证 |
|---|---|
| COMMIT 后 | 主库状态强一致，`memory_read` 立即可见 |
| 索引更新前 | 通过近期写入补充召回可被检索 |

## 12.2 异步写入流程

```
会话结束/空闲 ──► enqueue extract_session(dedupe_key=session_id:watermark)
Worker lease ──► 授权复核(留存∧用途)
             ──► 读取 cursor 后的增量事件（排除 injected_region / tombstoned）
             ──► 敏感预过滤 ──► LLM 抽取(事务外) ──► Schema/证据校验 ──► 后过滤
             ──► 定性分级 ──► 评分 ──► 路由(create/update/confirm) ──► 冲突裁决
             ──► BEGIN IMMEDIATE：Tombstone/授权/epoch 复核 → 写入 → 推进 cursor → 入队索引 → COMMIT
```

失败处理：LLM 失败/超时 → 重试；校验失败 → 丢弃该项；提交前复核不通过 → `skipped`，游标仅推进已处理部分。

## 12.3 检索流程

```
Agent ──► memory_search
 API   ──► access_scope(actor,purpose)  (含 policy_epoch)
       ──► 查询理解
       ──► [结构化 ∥ BM25 ∥ 向量]（权限约束进入 Top-K）
       ──► RRF
       ──► 回表复核(状态/Tombstone/授权/时态/版本)
       ──► 近期写入补充召回
       ──► 可信度×适用性重排 ──► 预算裁剪
 Agent ◄── 摘要列表（含 flags）
 Agent ──► memory_read(id) / session_search(…) 按需深入
```

## 12.4 删除/撤权流程

```
用户："忘掉这条/这个会话"
 API  ──► Policy.check(delete)
      ──► BEGIN IMMEDIATE
           tombstone + 状态置 tombstoned(沿 derived_from 传播)
           raw_event.tombstoned=1（若涉及）
           suppression 指纹
           policy_epoch++
           入队 tombstone_cleanup(P0)
           audit
          COMMIT
 Harness ──► 废弃 epoch 旧的快照/视图/检索缓存
         ──► 下一次模型调用前重建上下文
 Worker  ──► 清理：索引 → 视图 → 缓存 → 派生 → 内容本体 → 残留清单
         ──► cleanup_state=done ──► 回执
```

> 撤权/删除/隔离后，除重建 L0 外，还必须对该会话历史中已注入的记忆 span 做 redaction；传播闭包、epoch、soft restore 细节见附录 D.3/D.4。

## 12.5 Dreaming 流程

```
Cron/阈值/增量触发 ─► enqueue consolidate_scope(dedupe)
Worker ─► 读 cursor ─► 候选簇 ─► LLM 建议(事务外) ─► 硬规则复核
       ─► BEGIN IMMEDIATE：Tombstone/授权/row_version 复核 → 写新版本+边 → 推进 cursor → 入队索引/快照 → COMMIT
Harness ─► 下次会话开始渲染新 L0（会话内不破坏冻结前缀，除非强制条件）
```

## 12.6 会话生命周期与快照

```
Session Start ─► snapshot = render_L0(epoch=E)；冻结
Turn N        ─► 工具调用(search/read/write/forget)；写入产生 delta（非删除）
              ─► 若 policy_epoch > E（删除/撤权）：重建 snapshot，E=新 epoch
              ─► 若 delta 累计超阈值：重建
Session End   ─► enqueue extract_session
```

## 12.7 记忆记录状态流转（汇总）

```
(抽取) ─► candidate ─确认/独立证据/反思─► active ─冲突无法裁决─► disputed ─裁决─► active
                                           │                       
                                           ├─被新版本替代─► superseded
                                           ├─失效─────────► invalidated
                                           └─注入/异常────► quarantined ─放行─► 原状态
任意 ─删除/撤权─► tombstoned ─清理完成─► (物理删除，保留最小审计)
```

## 12.8 并发时序示例

### 12.8.1 删除与提取并发

```
Worker              DB                         User
  │ 读取事件E(未删)                              │
  │ LLM 抽取...                                 │ 删除会话S(含E)
  │                  Tombstone 提交 ◄───────────│
  │ 准备提交                                     │
  │ BEGIN IMMEDIATE                              │
  │ 校验 E.tombstoned=1 → Skip                   │
  │ (不写入、不推进该事件对应游标)                  │
```

### 12.8.2 两个会话同时更正同一属性

```
Writer 串行化：先到者先提交 → 版本 v2；后到者 expected_row_version 不匹配
→ CONFLICT → 重读 v2 → 重新裁决（用户显式更正者胜；同级则按时间/争议）
```

### 12.8.3 撤权与检索并发

```
T1 检索开始：access_scope(epoch=41)
T2 撤权提交：epoch=42
T3 回表复核：策略以当前 epoch=42 判定 → 该条被拦截
结论：即使 T1 的范围已计算，回表复核保证撤权后的读取不返回受限内容
```

## 12.9 幂等与重试矩阵

| 操作 | 幂等手段 | 重复执行效果 |
|---|---|---|
| 同步写入 | idem_key | 返回既有记录 |
| extract_session | dedupe_key + cursor | 不重复抽取已处理事件 |
| index_upsert | (record_id, version) 覆盖写 | 结果相同 |
| index_delete | 按 rowid 删除（不存在则忽略） | 无副作用 |
| tombstone_cleanup | 分阶段进度 | 已完成阶段跳过 |
| memory_update / confirm / forget / restore | idempotency 表（request_hash） | 同 key 返回既有结果；不同 payload → IDEMPOTENCY_MISMATCH |
| consolidate | row_version 校验 + 版本号 | 冲突则重试/放弃 |
| Skill 生效切换 | 唯一 active 索引 | 单事务切换 |

## 12.10 端到端失败注入点（供测试）

| 注入点 | 期望 |
|---|---|
| 同步写入 COMMIT 前崩溃 | 无半成品，客户端重试得到相同结果（幂等） |
| COMMIT 后、返回前崩溃 | 重试命中幂等，返回既有记录 |
| Worker 在 LLM 调用中崩溃 | 租约过期重领，无重复写入 |
| Worker 在提交事务中崩溃 | 事务回滚，游标未推进，重做 |
| 清理任务中途崩溃 | 重启续做，最终一致 |
| 索引与主库不一致 | 回表复核拦截，修复任务补齐 |
