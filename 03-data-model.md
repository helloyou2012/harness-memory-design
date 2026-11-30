# 03 数据模型与 Schema 设计

## 3.1 实体关系

```
memory_record 1───N memory_version 1───N evidence_link N───1 raw_event (L2)
      │                    │ supersedes（自引用）
      ├──N memory_edge (related_to / derived_from / conflicts_with / merged_into)
      ├──1 scope（scope_type, scope_id）
      └──N tombstone（target）
grant_record ── policy_epoch ── skill_registry ── task_queue ── worker_cursor
```

## 3.2 设计要点

| 要点 | 说明 |
|---|---|
| 身份与内容分离 | `memory_record` 是稳定身份，`memory_version` 是不可变内容快照（append-only） |
| 版本不可变 | 更新 = 新增版本 + 关闭旧版本 `tx_to`；永不原地修改内容 |
| 双时态 | `valid_*` 表示现实有效期，`tx_*` 表示系统认知期 |
| 状态集中 | 可见性由 `memory_record.status` 决定；版本表不存"是否删除" |
| 证据外置 | `evidence_link` 引用 L2 片段，通过 `independence_group` 支持去重计数 |
| 索引冗余仅作优化 | `index_meta` 的 scope 字段仅用于缩小候选，**不作权威** |

## 3.3 核心表

### 3.3.1 memory_record

| 字段 | 类型 | 说明 |
|---|---|---|
| id | TEXT PK | ULID，前缀按类型：`P-`偏好 `F-`事实 `D-`决策 `K-`领域知识 `X-`经验 |
| kind | TEXT | preference / fact / decision / domain / experience / procedure |
| layer | TEXT | L0 / L1 |
| scope_type / scope_id | TEXT | user / agent / project / team |
| status | TEXT | candidate / active / disputed / superseded / invalidated / quarantined / tombstoned |
| current_version | INTEGER | 当前版本号 |
| pinned | INTEGER | 用户置顶（0/1） |
| sensitivity | TEXT | none / low / high，决定能否常驻 L0 与导出 |
| idem_key | TEXT UNIQUE | 幂等键 |
| row_version | INTEGER | 乐观锁 |
| created_at / updated_at | INTEGER | UTC 毫秒 |
| last_confirmed_at | INTEGER | 最近一次被独立证据/用户确认的时间 |

### 3.3.2 memory_version

| 字段 | 说明 |
|---|---|
| record_id, version | 联合主键 |
| subject / attribute | 结构化主体与属性（冲突检测键） |
| content | 自包含陈述文本 |
| summary | 一行摘要（检索列表使用） |
| condition_json | 适用条件（环境、项目、语言、时间段等） |
| provenance_class | user_stated / external_observed / model_inferred |
| source_trust | user / assistant / tool / external-high / external-low |
| confidence | 0–1 |
| valid_from / valid_to | Valid Time |
| tx_from / tx_to | Transaction Time（`tx_to IS NULL` 为当前版本） |
| supersedes | 被替代的 `record_id:version` |
| change_reason | create / correct / merge / reflect / user_confirm / import |
| content_hash | 规范化内容哈希（幂等、抑制名单） |
| embed_state | none / pending / done / stale |

### 3.3.3 evidence_link 与 raw_event

```sql
CREATE TABLE raw_event (
  id TEXT PRIMARY KEY,
  session_id TEXT NOT NULL,
  seq INTEGER NOT NULL,                 -- 会话内序号
  role TEXT NOT NULL,                   -- user|assistant|tool|system
  type TEXT NOT NULL,                   -- message|tool_call|tool_result|log
  payload TEXT NOT NULL,
  source_trust TEXT NOT NULL,           -- user|assistant|tool|external
  injected_region INTEGER DEFAULT 0,    -- 1=该事件内容来自记忆注入区（抽取时排除）
  retention_grant_id TEXT,
  owner_user TEXT NOT NULL,
  project_id TEXT,
  created_at INTEGER NOT NULL,
  tombstoned INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_raw_session ON raw_event(session_id, seq);

CREATE TABLE evidence_link (
  record_id TEXT NOT NULL, version INTEGER NOT NULL,
  raw_event_id TEXT NOT NULL,
  span_start INTEGER NOT NULL DEFAULT 0, span_end INTEGER,
  quote_hash TEXT,
  independence_group TEXT NOT NULL,     -- 同源证据分组
  PRIMARY KEY (record_id, version, raw_event_id, span_start)
);
CREATE INDEX idx_evidence_event ON evidence_link(raw_event_id);   -- 删除传播需要反查
```

### 3.3.4 授权、Scope 与策略纪元

```sql
CREATE TABLE grant_record (
  id TEXT PRIMARY KEY,
  subject_user TEXT NOT NULL,
  kind TEXT NOT NULL,                   -- retention | purpose
  purpose TEXT,                         -- cross_session|personalization|skill_extraction|analytics
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  granted INTEGER NOT NULL,
  granted_at INTEGER NOT NULL, revoked_at INTEGER,
  source TEXT                           -- ui|admin|policy_default
);
CREATE TABLE role_binding (
  actor TEXT NOT NULL, role TEXT NOT NULL,
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  PRIMARY KEY (actor, role, scope_type, scope_id)
);
CREATE TABLE policy_epoch (
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL, epoch INTEGER NOT NULL,
  PRIMARY KEY (scope_type, scope_id)
);
```

### 3.3.5 关系边

| rel | 含义 | 方向 |
|---|---|---|
| derived_from | 派生自（用于删除/权限传播） | 派生 → 源 |
| merged_into | 合并入 | 旧 → 新 |
| conflicts_with | 冲突（disputed） | 双向 |
| related_to | 弱关联（导航用） | 双向 |

### 3.3.6 Tombstone

```sql
CREATE TABLE tombstone (
  id TEXT PRIMARY KEY,
  target_type TEXT NOT NULL,            -- record|raw_event|session|scope|user
  target_id TEXT NOT NULL,
  mode TEXT NOT NULL,                   -- soft|hard
  reason TEXT, requested_by TEXT NOT NULL, created_at INTEGER NOT NULL,
  cleanup_state TEXT NOT NULL DEFAULT 'pending',   -- pending|running|done|failed
  cleanup_progress TEXT                            -- JSON：各阶段完成情况
);
CREATE TABLE suppression (                 -- 抑制名单：防止同源同内容被再次写入
  fingerprint TEXT PRIMARY KEY,            -- 不可逆指纹（带盐哈希）
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  created_at INTEGER NOT NULL, expires_at INTEGER
);
```

### 3.3.7 队列与游标

见附录 B。关键约束：

* `UNIQUE(type, dedupe_key) WHERE state IN ('ready','leased')`，防止任务堆积。
* `worker_cursor` 更新必须与处理结果同事务。

### 3.3.8 审计表

```sql
CREATE TABLE audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  ts INTEGER NOT NULL, trace_id TEXT, actor TEXT NOT NULL,
  action TEXT NOT NULL,                 -- read|search|write|update|forget|export|grant|revoke|inject
  resource_type TEXT, resource_id TEXT,
  decision TEXT NOT NULL,               -- allow|deny
  reason TEXT, epoch INTEGER, meta TEXT -- 不含记忆正文
);
CREATE INDEX idx_audit_ts ON audit_log(ts);
```

## 3.4 状态机

```
                 ┌──────────── 用户确认 / 独立证据 ≥ N ────────────┐
                 │                                                 ▼
 (抽取) ─► candidate ──拒绝/过期──► (丢弃)               active ◄──裁决/确认──┐
                                                   │ ▲  │                  │
                         冲突无法裁决 ◄────────────┘ │  └─新版本替代─► superseded
                              ▼                      │
                          disputed ─────裁决─────────┘  事实失效 ─► invalidated
                                                      
       任意状态 ──注入怀疑/异常──► quarantined ──人工放行──► 原状态
       任意状态 ──删除请求──► tombstoned ──清理完成──► (物理删除，保留最小审计行)
```

### 3.4.1 转换规则

| 从 → 到 | 触发 | 守卫条件 |
|---|---|---|
| candidate → active | 用户确认 / 独立证据足够 / Reflection 验证 | `independent_evidence ≥ N` 或 user_stated |
| active → disputed | 冲突无法裁决 | 同 `(subject, attribute)` 条件重叠且来源等级相同 |
| active → superseded | 新版本替代 | 新版本裁决胜出 |
| active → invalidated | 事实失效 | 设置 `valid_to` 或规则触发 |
| * → quarantined | 注入检测/异常检测 | 不可由模型自行解除 |
| * → tombstoned | 删除/撤权（授权导致无法保留） | 不可逆；仅抑制名单可阻止复活 |

### 3.4.2 可见性矩阵

| status | L0 注入 | memory_search 默认 | 历史模式 | memory_read |
|---|---|---|---|---|
| active | ✅ | ✅ | ✅ | ✅ |
| candidate | ❌ | ✅（标注未验证） | ✅ | ✅（标注） |
| disputed | ❌ | ✅（附冲突） | ✅ | ✅ |
| superseded | ❌ | ❌ | ✅ | ✅（指向新版本） |
| invalidated | ❌ | ❌ | ✅ | ✅ |
| quarantined | ❌ | ❌ | ❌ | 仅 admin/auditor |
| tombstoned | ❌ | ❌ | ❌ | ❌ |

## 3.5 索引表

```sql
-- 全文：contentless，需 SQLite ≥ 3.43 才支持 contentless_delete
CREATE VIRTUAL TABLE memory_fts USING fts5(
  content, subject, attribute, tags,
  content='', contentless_delete=1,
  tokenize='trigram'                      -- 中文友好；亦可预分词 + unicode61
);
CREATE VIRTUAL TABLE memory_vec USING vec0(
  embedding float[1024]                   -- 如支持分区键/元数据列，增加 scope 分区
);
CREATE TABLE index_meta (
  rowid INTEGER PRIMARY KEY,              -- 与 fts/vec 的 rowid 一致
  record_id TEXT NOT NULL, version INTEGER NOT NULL,
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  indexed_at INTEGER NOT NULL, embed_model TEXT
);
CREATE INDEX idx_meta_record ON index_meta(record_id);
CREATE INDEX idx_meta_scope  ON index_meta(scope_type, scope_id);
```

## 3.6 常用索引

```sql
CREATE INDEX idx_rec_scope   ON memory_record(scope_type, scope_id, status, layer);
CREATE INDEX idx_rec_kind    ON memory_record(kind, status);
CREATE INDEX idx_ver_subattr ON memory_version(subject, attribute) WHERE tx_to IS NULL;
CREATE INDEX idx_ver_tx      ON memory_version(tx_from);                    -- 近期写入补充召回
CREATE INDEX idx_edge_dst    ON memory_edge(dst, rel);
CREATE INDEX idx_tomb_target ON tombstone(target_type, target_id);
```

## 3.7 内容规范化与哈希

```text
normalize(content):
  1. Unicode NFKC；去除零宽字符与控制字符
  2. 折叠空白；统一全半角标点
  3. 小写化（仅用于哈希，不改存储文本）
content_hash = sha256(scope || subject || attribute || normalize(content))
fingerprint  = HMAC(salt, content_hash)      # 抑制名单仅存不可逆指纹
```

## 3.8 迁移与版本管理

* 表 `schema_version(version, applied_at)`；迁移脚本有序且**幂等**，每个迁移在单事务内完成。
* 破坏性变更（字段删除）分两个版本：先停用、后删除。
* 向量维度变更视为"新索引"，走影子索引切换（见第 13 章）。
* 迁移前自动 `VACUUM INTO` 备份。

## 3.9 容量估算

| 表 | 行数级别 | 单行大小 | 总量 |
|---|---|---|---|
| memory_record | 10⁵ | ~0.3KB | ~30MB |
| memory_version | 3×10⁵ | ~1KB | ~300MB |
| raw_event | 10⁶ | ~2KB | ~2GB（受保留期约束） |
| 向量（1024 维 float32） | 3×10⁵ | 4KB | ~1.2GB；量化后 ~0.15–0.3GB |
| FTS5 | — | — | 约为文本体积的 1–3 倍（trigram 较大） |
