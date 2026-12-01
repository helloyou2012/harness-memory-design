# 11 程序性记忆（Procedural Memory）

## 11.1 目标

把经过验证的任务经验沉淀为**可审查、可版本化、可回滚、可按需加载**的 Skill 资产，降低重复摸索成本，同时不引入新的攻击面。

## 11.2 与陈述性记忆的区别

| 维度 | 陈述性记忆（L0/L1） | 程序性记忆（Skill） |
|---|---|---|
| 内容 | "是什么"（事实、偏好、决策） | "怎么做"（步骤、脚本、检查） |
| 存储 | SQLite | Git（文件）+ SQLite（生效状态） |
| 加载 | 注入/检索 | 索引常驻、正文按需 |
| 风险 | 污染、泄露 | 污染 + **可执行**风险 |
| 审查 | 准入规则 | 自动检查 + 人工/策略审查 |

## 11.3 Skill 生命周期

```
成功任务轨迹(L2) ─► 候选识别 ─► 提取草稿 ─► 脱敏 ─► 自动检查 ─► 审查 ─► 提交 Git
   ─► SQLite 登记(state=reviewing→active) ─► 加载使用 ─► 使用统计 ─► 优化/淘汰/回滚
```

| 状态 | 含义 |
|---|---|
| draft | 提取产出，未审查 |
| reviewing | 自动检查通过，待审 |
| active | 生效（可被加载） |
| disabled | 临时停用（失败率高/人工） |
| retired | 淘汰（保留历史） |

## 11.4 Skill 提取

### 11.4.1 触发条件（需同时满足）

1. 任务成功且有**明确验证信号**（测试通过、命令退出码、用户确认）；
2. 同类任务重复出现 ≥ N 次，或耗时/成本显著高于阈值；
3. 涉及的数据具有 `skill_extraction` 用途授权；
4. 轨迹中无来源为 `external/low` 的指令性内容主导步骤（防止把注入内容固化成 Skill）。

### 11.4.2 提取流程（Reflection）

```
1. 选取：同一任务类型的多条成功轨迹（跨会话更佳）
2. 对齐：LLM 抽取共同步骤，区分"必要步骤"与"偶然操作"
3. 参数化：把具体值（路径、名称、ID）抽象为参数/占位符
4. 补全：适用环境、前置条件、验证方式、失败处理与回滚
5. 生成：SKILL.md + scripts/ + references/
6. 脱敏：剔除用户名、内部地址、密钥、个人数据
7. 校验：见 11.7
```

### 11.4.3 反例处理

失败/被用户纠正的轨迹同样有价值：提取为 Skill 中的"常见陷阱/失败处理"，但**不**作为正例步骤。

## 11.5 Skill 规范（Agent Skills 约定）

```
skills/<skill_name>/
├── SKILL.md          # frontmatter + 正文（必须）
├── scripts/          # 可执行脚本（可选，受沙箱约束）
├── references/       # 参考资料（按需读取）
└── assets/           # 模板等
```

`SKILL.md` 示例：

```markdown
---
name: db-migration-rollback
description: 在 PostgreSQL 项目中执行带回滚点的迁移。当用户要求迁移/回滚数据库时使用。
version: 1.2.0
requires:
  env: ["psql >= 14"]
  permissions: ["db:migrate"]
triggers: ["数据库迁移", "回滚迁移", "migration rollback"]
---

## 适用环境
- PostgreSQL ≥ 14；迁移工具为 ...
## 前置条件
- 已备份；有 db:migrate 权限；工作区干净
## 操作流程
1. 创建回滚点 ...
2. 执行迁移 `scripts/migrate.sh <env>` ...
## 验证方式
- 运行 `scripts/verify.sh`，期望退出码 0 且输出包含 "OK"
## 失败处理与回滚
- ...
## 常见陷阱
- ...
```

必填 frontmatter：`name`、`description`、`version`；推荐：`requires`、`triggers`、`risk_level`。

## 11.6 双轨管理：Git + SQLite

| 事项 | Git | SQLite（`skill_registry`） |
|---|---|---|
| 文件内容与历史 | ✓ | — |
| 生效版本（commit） | — | ✓ |
| 启用/禁用 | — | ✓ |
| 作用域与授权 | — | ✓ |
| 审批记录 | 提交信息/标签 | ✓ |
| 内容摘要（digest） | — | ✓ |
| 使用统计 | — | ✓ |

```sql
CREATE TABLE skill_registry (
  skill TEXT NOT NULL, commit_sha TEXT NOT NULL, version TEXT NOT NULL,
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  state TEXT NOT NULL,                      -- draft|reviewing|active|disabled|retired
  risk_level TEXT NOT NULL DEFAULT 'low',   -- low|medium|high（决定审查强度）
  content_digest TEXT NOT NULL,             -- 目录内容摘要（含 scripts）
  approved_by TEXT, approved_at INTEGER,
  derived_from TEXT,                        -- 提取所依据的轨迹/记忆 ID 列表(JSON)
  PRIMARY KEY (skill, commit_sha, scope_type, scope_id)
);
CREATE UNIQUE INDEX uq_skill_active ON skill_registry(skill, scope_type, scope_id) WHERE state='active';
CREATE TABLE skill_usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT, skill TEXT, commit_sha TEXT, session_id TEXT,
  outcome TEXT, duration_ms INTEGER, ts INTEGER      -- success|fail|aborted
);
```

**核心规则**：Git 中的新提交/被改写**不会**自动改变线上版本。只有 `skill_registry` 中 `state='active'` 且 `commit_sha` 匹配的版本会被加载。加载时校验 `content_digest`，与工作区实际内容不一致则**拒绝加载并告警**（防未授权篡改）。

## 11.7 校验与审查

### 11.7.1 自动检查

| 检查 | 内容 |
|---|---|
| Schema | frontmatter 完整、版本号合法、目录结构合规 |
| 秘密扫描 | 密钥、Token、内网地址、个人信息 |
| 危险命令扫描 | `rm -rf`、`curl \| sh`、对外发送、权限提升、写系统目录 |
| 依赖声明 | 脚本依赖的工具/权限是否在 `requires` 声明 |
| 注入扫描 | 文本中是否含针对 Agent 的越权指令 |
| 可复现性 | 在沙箱按"验证方式"跑一次（可选，risk≥medium 必须） |

### 11.7.2 审查强度

| risk_level | 判定 | 审查 |
|---|---|---|
| low | 纯说明文档，无脚本 | 自动检查通过即可生效（可配置为需用户确认） |
| medium | 含只读/本地脚本 | 自动检查 + 沙箱验证 + 用户确认 |
| high | 含写操作、网络、权限、跨 Scope | 自动检查 + 沙箱验证 + 人工审查（双人可选） |

## 11.8 Skill 加载

```
L0：仅注入 Skill 索引（name + 一行描述 + 触发词），占预算 ~10%
Agent 判断相关 → skill_load(name)
Harness：读 skill_registry(active) → 校验 digest → 读取 SKILL.md 正文 → 注入（数据区，标注来源与版本）
需要脚本/参考 → skill_read(name, path) 按需读取；脚本执行走工具审批与沙箱
```

* 加载受 Scope 与授权约束（同样走 Policy Engine）。
* 脚本执行权限 = 当前用户/项目权限 ∩ Skill 声明权限；**不因 Skill 提升权限**。
* 一个任务同时加载的 Skill 数量设上限（默认 3），防止上下文膨胀与指令冲突。
* `skill_read` 必须对 `path` 做 `realpath` + 前缀校验，拒绝 `..`、绝对路径和越界 symlink；正文加载受 `max_body_tokens` 限制，超限返回截断标记。

### 11.8.1 冲突处理

多个 Skill 指令冲突时：用户当前指令 > 项目级 Skill > 团队级 > 用户级 > Agent 级；仍冲突则向用户确认。

## 11.9 版本、回滚与淘汰

| 操作 | 做法 |
|---|---|
| 升级 | 新版本经审查后将旧 `active` 置 `retired`/`disabled`，新版本置 `active`（同事务，满足唯一索引） |
| 回滚 | 将指定旧 commit 重新置 `active`（需 digest 校验通过） |
| 自动停用 | 窗口内失败率 > 阈值（如 40%，样本 ≥10）→ `disabled` + 告警 |
| 淘汰 | 长期未用或被新 Skill 覆盖 → `retired` |
| 分支 | 实验版本在独立 Scope/灰度范围启用（A/B） |

## 11.10 使用反馈与优化

* 每次加载与执行结果写 `skill_usage`，并记录 `scope_type/scope_id`；同一 Skill 在不同 Scope 的启用/失败率分开统计；
* Reflection 周期性分析失败轨迹，对 Skill 提出修订草案（走完整审查流程，不自动生效）；
* 指标：采用率、成功率、平均节省耗时/Token。

## 11.11 与删除/合规的联动

* Skill 的 `derived_from` 记录其来源轨迹；来源被 Tombstone → 触发"Skill 复核"：
  * 能证明已脱敏、不含被删数据 → 保留；
  * 无法证明 → 下线（`disabled`）并重新生成（仅使用仍有效来源）。
* Skill 提交前的脱敏结果须可审计（保存脱敏报告摘要，不含原文）。

## 11.12 安全要点

| 风险 | 对策 |
|---|---|
| Skill 作为注入载体 | 与记忆同样"数据非指令"；审查含注入扫描 |
| 脚本滥用 | 沙箱、权限声明、工具审批、网络默认禁止 |
| 供应链 | 仅信任本地仓库与审查通过的提交；digest 校验；禁止自动拉取未审查远端 |
| 凭据泄露 | 提交前秘密扫描；运行时凭据通过安全通道注入，不写入 Skill |
| 越权共享 | 跨 Scope 发布需显式策略与脱敏 |
