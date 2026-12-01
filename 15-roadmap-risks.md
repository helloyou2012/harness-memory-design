# 15 演进路线、风险与决策记录

## 15.1 里程碑

| 阶段 | 范围 | 主要交付 | 验收标准 |
|---|---|---|---|
| M1 基础 | SQLite Schema、同步写入、L0 渲染与冻结、`memory_read`、Markdown 视图 | 核心表、写通道、Policy 雏形、快照、Rust 同步写入/L0 渲染 | 写读一致性、幂等、INV-1/2 通过 |
| M1.5 语义增量 | 附录 D.6/B.3 的字段/表；`index_meta` 唯一；任务租约；`idempotency`；`session_memory_span` | 增量迁移、回填脚本、Rust 执行器、writer/read pool/redaction 骨架与测试 | 迁移可回滚；INV-9/10/11/13 可测 |
| M2 检索 | FTS5 + sqlite-vec、RRF、权限前置、回表复核、补充召回、工具接口 | `memory_search`、索引/渲染 Worker、Rust FTS/LIKE/向量回退 + Embedding provider + RRF + kinds/as_of_valid/as_of_tx + `GrantPolicy` + `memory_read` 骨架 | 检索基线达标；INV-4 通过；越权矩阵通过 |
| M3 准入与异步 | 异步抽取、敏感过滤、定性分级、冲突裁决、candidate、授权分离 | Admission、extract_session、Rust Admission/Extractor + LlmExtractor/HTTP provider + memory_worker 异步准入 | 准入评估达标；INV-7 通过 |
| M4 时序与遗忘 | 双时态、Tombstone 全流程、并发防护、撤权与快照重建、抑制名单、transcript redaction | 清理任务、memory_forget、Rust forget/cleanup/restore | INV-2/3/6 通过；崩溃注入通过 |
| M5 Dreaming | 合并/反思/晋升/降级、游标、防反馈环、成本控制 | 整合任务、回滚批次、Rust consolidate/reflect/promote/demote + LLM 建议与硬规则 | INV-8 通过；自强化检测通过 |
| M6 程序性记忆 | Skill 提取/审查/Git+SQLite 双轨/加载/回滚 | SkillMgr、沙箱校验、Rust SkillRegistry | digest 校验、回滚、篡改检测通过 |
| M7 加固与扩展 | 加密、审计报表、观测面板、记忆中心、（可选）多端同步 | 合规工具、运维手册、Rust SQLCipher feature/多租户路由/TCP sidecar/通用 Adapter/配置/能力探测/读取审计 | 安全评审通过；备份恢复演练通过 |

> M1.5 的 Rust 参考实现见 [`rust/`](rust/README.md)；迁移 SQL 见 [`migrations/`](migrations/README.md)，测试说明见 [`tests/invariants/`](tests/invariants/README.md)。

### 15.1.1 里程碑依赖

```
M1 ─► M1.5 ─► M2 ─► M3 ─► M4 ─► M5 ─► M6 ─► M7
                    └──────────► M4（Tombstone 依赖索引清理）
M3 ─► M5（Dreaming 依赖准入/冲突内核）
```

### 15.1.2 最小可用版本（MVP）

M1 + M2 + M3 的同步路径子集：用户显式记忆 + L0 注入 + 混合检索 + Tombstone 基础版。足以验证价值与一致性模型。

## 15.2 风险登记

| # | 风险 | 概率 | 影响 | 缓解 | 触发信号 |
|---|---|---|---|---|---|
| R1 | sqlite-vec 过滤能力不足，权限前置难高效实现 | 中 | 高 | 按 Scope 分片；范围内精确扫描；能力探测选型 | 向量路无法带 Scope 条件 |
| R2 | 中文 FTS 召回不足 | 中 | 中 | trigram/预分词 + 向量互补；评估集覆盖 | 中文用例 Recall 低 |
| R3 | LLM 抽取成本/质量波动 | 高 | 中 | 小模型 + 规则复核；批量增量；阈值调优；预算熔断 | 成本超预算、误提取率上升 |
| R4 | 快照重建破坏 Prompt Cache | 中 | 中 | 仅强制条件重建；delta 合并阈值；稳定排序 | 缓存命中率下降 |
| R5 | 多端同步引入分叉 | 中 | 高 | 后期引入操作日志；Tombstone 强制传播；先单端 | 出现多设备需求 |
| R6 | 备份导致"删除复活" | 低 | 高 | Tombstone 独立日志；恢复先重放；加密备份密钥销毁 | 恢复演练发现残留 |
| R7 | 推断记忆误导个性化 | 中 | 中 | 默认 candidate；检索标注；Reflection 校验 | 用户更正率上升 |
| R8 | 单写者成为瓶颈 | 低 | 中 | 事务短小；批处理；优先级；按 Scope 分库 | 写队列排队时延上升 |
| R9 | Embedding 升级成本与回归 | 中 | 中 | 影子索引；评估集门禁；灰度切换 | 升级后指标回落 |
| R10 | 注入手法演进 | 高 | 高 | 多层防御；语料持续更新；隔离与响应流程 | 拦截率突变、红队发现 |
| R11 | 复杂度过高导致实现偏差 | 中 | 高 | 分阶段；不变式测试；评审清单 | 属性测试频繁失败 |
| R12 | 第三方模型的数据暴露 | 中 | 高 | 发送前过滤；高敏感本地处理；供应商白名单 | 合规审查未通过 |

## 15.3 关键设计决策记录（ADR 摘要）

| 编号 | 决策 | 备选 | 理由 | 代价 |
|---|---|---|---|---|
| ADR-1 | SQLite 为唯一权威源 | 多存储各为权威 | 避免多源不一致，删除/撤权可强一致 | 单机规模上限；写串行 |
| ADR-2 | 版本 append-only + 双时态 | 原地更新 | 可追溯、时点查询、更正审计 | 存储增长；查询稍复杂 |
| ADR-3 | 权限约束进入 Top-K | 召回后过滤 | 召回率与侧信道、撤权即时性 | 向量路实现复杂 |
| ADR-4 | 撤权重建上下文而非 delta 声明 | 仅追加作废声明 | 受限内容已在上下文，声明无法保证遗忘 | 缓存失效成本 |
| ADR-5 | 推断默认 candidate | 推断直接 active | 防污染与误导 | 记忆生效更慢 |
| ADR-6 | 晋升依据独立证据与复用需求 | 依据召回次数 | 避免自强化反馈环 | 需 provenance 追踪 |
| ADR-7 | Skill：Git 存文件、SQLite 管生效 | 仅 Git | 生效状态/授权/回滚事务一致；防未授权篡改 | 双轨维护 |
| ADR-8 | 失败即关闭（策略/过滤） | 失败放行 | 安全优先 | 故障时功能降级 |
| ADR-9 | 每用户独立 SQLite（服务端） | 共享库按租户字段隔离 | 物理边界与权限边界一致 | 运维对象增多 |

## 15.4 未来扩展

| 方向 | 说明 | 前置 |
|---|---|---|
| 多端同步 | 基于 `tx` 有序操作日志的同步；Tombstone 强制传播；冲突沿用裁决规则 | M4 完成；设备身份与密钥管理 |
| 团队共享记忆 | 发布/订阅式共享（生成派生记录） | RBAC 与派生继承稳定 |
| 图结构增强 | 实体-关系抽取、多跳检索 | 记忆规模与场景需要 |
| 记忆体检 | 自动生成质量报告（陈旧、冲突、冗余、敏感） | 观测体系 |
| 用户记忆中心 | 可视化编辑、批量治理、授权管理 | M7 |
| 本地小模型 | 抽取/反思/Embedding 全本地 | 模型选型与评估 |
| 自适应预算 | 按任务类型动态调整 L0/检索预算 | 使用统计 |

## 15.5 开放问题

1. 向量过滤能力在目标 sqlite-vec 版本中的实际边界（决定权限前置形态）。
2. 抑制名单对"语义近似复活"的判定阈值与误伤率权衡。
3. 多端场景下 Tombstone 传播的最终一致窗口与合规表述。
4. 记忆注入对不同模型的稳定性差异（"数据非指令"声明的有效性评估）。
5. Skill 自动激活（低风险）的默认策略：自动 vs 需用户确认。

## 15.6 评审清单

- [ ] 所有写入路径共享同一内核（权限→过滤→裁决→事务）
- [ ] 所有读取路径包含回表复核
- [ ] 撤权/删除触发 `policy_epoch++` 与上下文重建
- [ ] 后台任务提交前同事务复核 Tombstone/授权
- [ ] 推断/外部来源无法产生 `user_stated`
- [ ] L0 预算与降级机制可观测
- [ ] 备份恢复包含 Tombstone 重放
- [ ] 失败即关闭策略覆盖策略引擎与敏感过滤
- [ ] 删除/撤权/隔离包含 transcript redaction，不只是重建 L0
- [ ] soft delete 可 restore，且 suppression 被精确移除
- [ ] 模型发起的 `user_stated` 有内容 grounding，不只凭“保存意图”
- [ ] `index_watermark` 连续，乱序/失败任务不推进水位
- [ ] update/forget/restore 有幂等表，重试不返回误判的 `CONFLICT`
