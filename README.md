# Harness 记忆子系统（Memory Subsystem）技术设计文档

> 版本：v0.5（附录 D + Rust 参考实现：写入/Admission/Dreaming(LLM)/检索/多租户/删除与清理/多框架接入）
> 定位：Harness Agent 框架中独立的、本地优先（Local-first）的长期记忆子系统设计

## 1. 阅读指南

| 读者 | 建议路径 |
|---|---|
| 架构评审 / 技术负责人 | 01 → 02 → 05 → 09 → 10 → 15 → 附录 D |
| 后端 / 内核实现 | 02 → 03 → 06 → 07 → 08 → 09 → 附录 A/B/D |
| Agent / Prompt 工程 | 04 → 05 → 07 → 11 → 附录 C |
| 安全 / 合规 | 04 → 09 → 10 → 14 → 附录 D |
| 测试 / 运维 | 12 → 13 → 14 → 15 → 附录 D |

## 2. 目录

| 章节 | 文件 | 主题 |
|---|---|---|
| 01 | [01-introduction.md](01-introduction.md) | 引言、目标、原则、术语 |
| 02 | [02-architecture-storage.md](02-architecture-storage.md) | 总体架构、存储与一致性 |
| 03 | [03-data-model.md](03-data-model.md) | 数据模型、Schema、状态机 |
| 04 | [04-admission.md](04-admission.md) | 记忆准入 |
| 05 | [05-hierarchical-memory.md](05-hierarchical-memory.md) | 分层记忆 L0/L1/L2 |
| 06 | [06-dual-path-writing.md](06-dual-path-writing.md) | 双路径写入 |
| 07 | [07-retrieval.md](07-retrieval.md) | 主动记忆检索 |
| 08 | [08-dreaming.md](08-dreaming.md) | 后台记忆整合 |
| 09 | [09-temporal-forgetting.md](09-temporal-forgetting.md) | 时序记忆与遗忘 |
| 10 | [10-security-governance.md](10-security-governance.md) | 隔离与安全治理 |
| 11 | [11-procedural-memory.md](11-procedural-memory.md) | 程序性记忆 |
| 12 | [12-dataflow-state.md](12-dataflow-state.md) | 关键数据流与状态流转 |
| 13 | [13-tech-deployment.md](13-tech-deployment.md) | 技术选型与部署 |
| 14 | [14-observability-testing.md](14-observability-testing.md) | 可观测性、评估与测试 |
| 15 | [15-roadmap-risks.md](15-roadmap-risks.md) | 演进路线与风险 |
| 16 | [16-summary.md](16-summary.md) | 总结 |
| A | [appendix-a-api-errors.md](appendix-a-api-errors.md) | API 与错误码 |
| B | [appendix-b-ddl.md](appendix-b-ddl.md) | 完整 DDL 与索引 |
| C | [appendix-c-prompts.md](appendix-c-prompts.md) | 提示词与抽取模板 |
| D | [appendix-d-state-lifecycle.md](appendix-d-state-lifecycle.md) | 状态、删除传播与生命周期矩阵 |

## 3. 参考实现

| 目录 | 内容 |
|---|---|
| [protocol/](protocol/memory-protocol-v1.md) | Memory Protocol v1：多框架接入、MCP profile、身份/Scope/一致性约定 |
| [adapters/](adapters/README.md) | 框架适配器：Claude Code hooks+MCP；通用 wrapper（Codex/OpenCode/Pi） |
| [rust/](rust/README.md) | Rust 参考实现：迁移、写入、Admission/Dreaming(LLM)、L0、检索/向量、Policy(含 break-glass)、forget/cleanup/restore、多租户路由、Worker、Git Skill、sidecar(unix/tcp)/MCP/通用 Adapter、配置/能力探测/redaction 与测试 |
| [migrations/](migrations/README.md) | M1.5 增量迁移、回填与校验 SQL |
| [tests/invariants/](tests/invariants/README.md) | INV 违例查询与测试说明 |

## 4. 全局约定

* **SSOT**：SQLite 为唯一权威数据源，其余均为可重建的派生物。
* **时间**：所有时间戳为 UTC 毫秒（INTEGER）；展示层再转换时区。
* **ID**：ULID（时间有序，便于游标与分区）。
* **规范用语**：必须（MUST）/ 禁止（MUST NOT）/ 应当（SHOULD）/ 可以（MAY），含义同 RFC 2119。
* **数据非指令**：任何记忆内容进入 Prompt 时都只是数据，不具备指令权限。
* **语义收敛**：状态迁移、删除/撤权传播、快照失效、幂等与数据模型增量以[附录 D](appendix-d-state-lifecycle.md)为准；其他章节与本附录冲突时，以附录 D 为准。
* **伪代码**：文档中的代码块是语言无关伪代码，不是可编译源码；参考实现使用 Rust，见 [`rust/`](rust/README.md)。
