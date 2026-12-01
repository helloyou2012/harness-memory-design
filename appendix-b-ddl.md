# 附录 B：完整 DDL 与索引

> 约定：时间为 UTC 毫秒 INTEGER；布尔为 0/1；JSON 存 TEXT。
> 增量 DDL（M1.5）见 B.3；本附录其余部分为基线 DDL，B.3 与基线合并后即为完整 schema。

```sql
PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;

CREATE TABLE schema_version (version INTEGER PRIMARY KEY, applied_at INTEGER NOT NULL);

-- ───────── 记忆核心 ─────────
CREATE TABLE memory_record (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('preference','fact','decision','domain','experience','procedure')),
  layer TEXT NOT NULL CHECK (layer IN ('L0','L1')),
  scope_type TEXT NOT NULL CHECK (scope_type IN ('user','agent','project','team')),
  scope_id TEXT NOT NULL,
  status TEXT NOT NULL CHECK (status IN ('candidate','active','disputed','superseded','invalidated','quarantined','tombstoned')),
  current_version INTEGER NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0,
  sensitivity TEXT NOT NULL DEFAULT 'none' CHECK (sensitivity IN ('none','low','high')),
  idem_key TEXT UNIQUE,
  row_version INTEGER NOT NULL DEFAULT 1,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  last_confirmed_at INTEGER, demoted_at INTEGER
);
CREATE INDEX idx_rec_scope ON memory_record(scope_type, scope_id, status, layer);
CREATE INDEX idx_rec_kind  ON memory_record(kind, status);

CREATE TABLE memory_version (
  record_id TEXT NOT NULL REFERENCES memory_record(id),
  version INTEGER NOT NULL,
  subject TEXT, attribute TEXT,
  content TEXT NOT NULL, summary TEXT,
  condition_json TEXT,
  provenance_class TEXT NOT NULL CHECK (provenance_class IN ('user_stated','external_observed','model_inferred')),
  source_trust TEXT NOT NULL,
  confidence REAL,
  valid_from INTEGER, valid_to INTEGER,
  tx_from INTEGER NOT NULL, tx_to INTEGER,
  supersedes TEXT,
  change_reason TEXT NOT NULL,
  change_batch_id TEXT,
  content_hash TEXT NOT NULL,
  embed_state TEXT NOT NULL DEFAULT 'pending',
  PRIMARY KEY (record_id, version)
);
CREATE INDEX idx_ver_subattr ON memory_version(subject, attribute) WHERE tx_to IS NULL;
CREATE INDEX idx_ver_tx ON memory_version(tx_from);
CREATE UNIQUE INDEX uq_ver_current ON memory_version(record_id) WHERE tx_to IS NULL;   -- INV-1

CREATE TABLE raw_event (
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL, seq INTEGER NOT NULL,
  role TEXT NOT NULL, type TEXT NOT NULL, payload TEXT NOT NULL,
  source_trust TEXT NOT NULL, injected_region INTEGER NOT NULL DEFAULT 0,
  retention_grant_id TEXT, owner_user TEXT NOT NULL, project_id TEXT,
  created_at INTEGER NOT NULL, tombstoned INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX idx_raw_session ON raw_event(session_id, seq);
CREATE INDEX idx_raw_owner ON raw_event(owner_user, created_at);

CREATE TABLE evidence_link (
  record_id TEXT NOT NULL, version INTEGER NOT NULL,
  raw_event_id TEXT NOT NULL, span_start INTEGER NOT NULL DEFAULT 0, span_end INTEGER,
  quote_hash TEXT, independence_group TEXT NOT NULL,
  PRIMARY KEY (record_id, version, raw_event_id, span_start)
);
CREATE INDEX idx_evidence_event ON evidence_link(raw_event_id);
CREATE INDEX idx_evidence_group ON evidence_link(independence_group);

CREATE TABLE memory_edge (
  src TEXT NOT NULL, dst TEXT NOT NULL,
  rel TEXT NOT NULL CHECK (rel IN ('derived_from','merged_into','conflicts_with','related_to')),
  created_at INTEGER NOT NULL,
  PRIMARY KEY (src, dst, rel)
);
CREATE INDEX idx_edge_dst ON memory_edge(dst, rel);

-- ───────── 授权与策略 ─────────
CREATE TABLE grant_record (
  id TEXT PRIMARY KEY, subject_user TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('retention','purpose')),
  purpose TEXT, scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  granted INTEGER NOT NULL, granted_at INTEGER NOT NULL, revoked_at INTEGER, source TEXT
);
CREATE INDEX idx_grant_subject ON grant_record(subject_user, kind, scope_type, scope_id);

CREATE TABLE role_binding (
  actor TEXT NOT NULL, role TEXT NOT NULL, scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  PRIMARY KEY (actor, role, scope_type, scope_id)
);
CREATE TABLE policy_epoch (
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL, epoch INTEGER NOT NULL,
  PRIMARY KEY (scope_type, scope_id)
);

-- ───────── 删除 ─────────
CREATE TABLE tombstone (
  id TEXT PRIMARY KEY,
  target_type TEXT NOT NULL CHECK (target_type IN ('record','raw_event','session','scope','user')),
  target_id TEXT NOT NULL, mode TEXT NOT NULL CHECK (mode IN ('soft','hard')),
  reason TEXT, requested_by TEXT NOT NULL, created_at INTEGER NOT NULL,
  recover_until INTEGER,
  cleanup_state TEXT NOT NULL DEFAULT 'pending' CHECK (cleanup_state IN ('pending','running','done','failed','restored')),
  cleanup_progress TEXT
);
CREATE INDEX idx_tomb_target ON tombstone(target_type, target_id);
CREATE TABLE suppression (
  fingerprint TEXT PRIMARY KEY, scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  created_at INTEGER NOT NULL, expires_at INTEGER
);

-- ───────── 队列与游标 ─────────
CREATE TABLE task_queue (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  type TEXT NOT NULL, payload TEXT NOT NULL, dedupe_key TEXT,
  priority INTEGER NOT NULL DEFAULT 3,
  state TEXT NOT NULL DEFAULT 'ready' CHECK (state IN ('ready','leased','done','dead','skipped')),
  attempts INTEGER NOT NULL DEFAULT 0, max_attempts INTEGER NOT NULL DEFAULT 8,
  run_after INTEGER NOT NULL, lease_until INTEGER,
  last_error TEXT, created_at INTEGER NOT NULL, finished_at INTEGER
);
CREATE UNIQUE INDEX uq_task_dedupe ON task_queue(type, dedupe_key) WHERE state IN ('ready','leased') AND dedupe_key IS NOT NULL;
CREATE INDEX idx_task_pick ON task_queue(state, run_after, priority, id);

CREATE TABLE worker_cursor (name TEXT PRIMARY KEY, cursor TEXT NOT NULL, updated_at INTEGER NOT NULL);

-- ───────── 索引 ─────────
CREATE VIRTUAL TABLE memory_fts USING fts5(
  content, subject, attribute, tags,
  content='', contentless_delete=1, tokenize='trigram'
);
CREATE VIRTUAL TABLE memory_vec USING vec0(embedding float[1024]);
CREATE TABLE index_meta (
  rowid INTEGER PRIMARY KEY, record_id TEXT NOT NULL, version INTEGER NOT NULL,
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  indexed_at INTEGER NOT NULL, embed_model TEXT, embed_version TEXT
);
CREATE INDEX idx_meta_record ON index_meta(record_id);
CREATE INDEX idx_meta_scope ON index_meta(scope_type, scope_id);

-- ───────── Skill ─────────
CREATE TABLE skill_registry (
  skill TEXT NOT NULL, commit_sha TEXT NOT NULL, version TEXT NOT NULL,
  scope_type TEXT NOT NULL, scope_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('draft','reviewing','active','disabled','retired')),
  risk_level TEXT NOT NULL DEFAULT 'low', content_digest TEXT NOT NULL,
  approved_by TEXT, approved_at INTEGER, derived_from TEXT,
  PRIMARY KEY (skill, commit_sha, scope_type, scope_id)
);
CREATE UNIQUE INDEX uq_skill_active ON skill_registry(skill, scope_type, scope_id) WHERE state='active';
CREATE TABLE skill_usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT, skill TEXT NOT NULL, commit_sha TEXT NOT NULL,
  session_id TEXT, outcome TEXT, duration_ms INTEGER, ts INTEGER NOT NULL
);

-- ───────── 审计 ─────────
CREATE TABLE audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT, ts INTEGER NOT NULL, trace_id TEXT,
  actor TEXT NOT NULL, action TEXT NOT NULL, resource_type TEXT, resource_id TEXT,
  decision TEXT NOT NULL, reason TEXT, epoch INTEGER, meta TEXT
);
CREATE INDEX idx_audit_ts ON audit_log(ts);
CREATE INDEX idx_audit_res ON audit_log(resource_type, resource_id);
```

## B.1 写事务模板

```sql
BEGIN IMMEDIATE;
  -- 1) 校验：tombstone/抑制名单/授权 epoch/row_version
  -- 2) 业务写入（record/version/evidence/edge）
  -- 3) 队列写入（outbox）
  -- 4) 审计
COMMIT;
```

## B.2 完整性断言查询

```sql
-- 每个未删除记录恰有一个当前版本
SELECT r.id FROM memory_record r
LEFT JOIN memory_version v ON v.record_id=r.id AND v.tx_to IS NULL
WHERE r.status!='tombstoned' GROUP BY r.id HAVING COUNT(v.version)!=1;

-- tombstoned 记录不应存在于索引元数据
SELECT m.record_id FROM index_meta m JOIN memory_record r ON r.id=m.record_id WHERE r.status='tombstoned';

-- 同一 Scope 下 active 且 (subject,attribute) 相同、条件重叠的重复项（供 Consolidation 检查）
SELECT r.scope_type,r.scope_id,v.subject,v.attribute,COUNT(*) c
FROM memory_record r JOIN memory_version v ON v.record_id=r.id AND v.tx_to IS NULL
WHERE r.status='active' GROUP BY 1,2,3,4 HAVING c>1;
```

## B.3 增量 DDL（M1.5）

> 与附录 D.6 对应。迁移按“先加可空列/新表 → 回填 → 建唯一索引”的顺序执行；每个迁移在单事务内完成。
> 可执行参考迁移见 [`migrations/0001_m1_5_schema.sql`](migrations/0001_m1_5_schema.sql) 与 [`rust/src/bin/m1_5_migrate.rs`](rust/src/bin/m1_5_migrate.rs)。
> 若已有库的 `tombstone.cleanup_state` CHECK 不含 `restored`，M1.5 需重建该表（SQLite 不支持直接修改 CHECK）；新库直接使用基线定义。

```sql
-- 1) 状态/恢复所需的字段
ALTER TABLE memory_record ADD COLUMN created_by TEXT;
ALTER TABLE memory_record ADD COLUMN status_before_quarantine TEXT;
ALTER TABLE memory_record ADD COLUMN quarantined_at INTEGER;
ALTER TABLE memory_record ADD COLUMN status_before_tombstone TEXT;
ALTER TABLE memory_record ADD COLUMN deleted_at INTEGER;

-- 2) 快照版本与 epoch 分离
ALTER TABLE policy_epoch ADD COLUMN l0_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE policy_epoch ADD COLUMN updated_at INTEGER;

-- 3) 抑制名单反向引用（tombstone.recover_until 已在基线 DDL）
ALTER TABLE suppression ADD COLUMN tombstone_id TEXT;

-- 4) L2 脱敏状态与版本 token 估算
ALTER TABLE raw_event ADD COLUMN redaction_state TEXT NOT NULL DEFAULT 'none';  -- none|masked|redacted
ALTER TABLE memory_version ADD COLUMN token_count INTEGER;

-- 5) 任务租约 fencing
ALTER TABLE task_queue ADD COLUMN lease_token TEXT;
ALTER TABLE task_queue ADD COLUMN lease_owner TEXT;

-- 6) 索引元数据唯一性（回填去重后执行）
CREATE UNIQUE INDEX uq_meta_version ON index_meta(record_id, version);

-- 7) 同一 target+mode 只允许一个未完成 tombstone
CREATE UNIQUE INDEX uq_tombstone_active
ON tombstone(target_type, target_id, mode)
WHERE cleanup_state IN ('pending','running');

-- 8) 标签
CREATE TABLE memory_tag (
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  tag TEXT NOT NULL,
  PRIMARY KEY (record_id, version, tag)
);
CREATE INDEX idx_tag_tag ON memory_tag(tag);

-- 9) 有效使用埋点
CREATE TABLE memory_usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  session_id TEXT,
  turn_id TEXT,
  signal TEXT NOT NULL CHECK (signal IN
    ('injected','read','search_hit','cited','confirmed','task_success_attributed')),
  weight REAL NOT NULL DEFAULT 1.0,
  ts INTEGER NOT NULL
);
CREATE INDEX idx_usage_record ON memory_usage(record_id, ts);
CREATE INDEX idx_usage_session ON memory_usage(session_id, ts);

-- 10) 写接口幂等
CREATE TABLE idempotency (
  key TEXT PRIMARY KEY,
  actor TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  result_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);

-- 11) Dreaming 批次与回滚
CREATE TABLE change_batch (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL,                       -- consolidate|reflect|promote|demote|rollback
  plan_json TEXT NOT NULL,
  before_json TEXT,
  after_json TEXT,
  state TEXT NOT NULL CHECK (state IN ('planned','applied','rolled_back')),
  created_at INTEGER NOT NULL,
  applied_at INTEGER,
  rolled_back_at INTEGER
);

-- 12) 连续索引低水位
CREATE TABLE index_watermark (
  index_name TEXT PRIMARY KEY,              -- fts|vec|combined
  contiguous_tx_from INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- 13) session → scope 映射（scope/user 删除解析）
CREATE TABLE session_scope (
  session_id TEXT NOT NULL,
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  PRIMARY KEY (session_id, scope_type, scope_id)
);
CREATE INDEX idx_sess_scope ON session_scope(scope_type, scope_id);

-- 14) 会话内记忆 span（transcript redaction）
CREATE TABLE session_memory_span (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  span_start INTEGER NOT NULL,
  span_end INTEGER NOT NULL,
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  source TEXT NOT NULL CHECK (source IN
    ('l0','delta','memory_search','memory_read','session_search')),
  created_at INTEGER NOT NULL,
  redacted_at INTEGER
);
CREATE INDEX idx_span_session ON session_memory_span(session_id, redacted_at);
CREATE INDEX idx_span_record ON session_memory_span(record_id);

-- 15) 争议分组（可选；两方争议也可只用 memory_edge.conflicts_with）
CREATE TABLE dispute_group (
  id TEXT PRIMARY KEY,
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  subject TEXT,
  attribute TEXT,
  state TEXT NOT NULL CHECK (state IN ('open','resolved')),
  created_at INTEGER NOT NULL,
  resolved_at INTEGER
);
CREATE TABLE dispute_member (
  group_id TEXT NOT NULL,
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  PRIMARY KEY (group_id, record_id)
);

-- 16) 可移植向量回退（sqlite-vec 不可用时）
CREATE TABLE memory_embedding (
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  model TEXT NOT NULL,
  dim INTEGER NOT NULL,
  vector BLOB NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (record_id, version, model)
);
CREATE INDEX idx_embedding_record ON memory_embedding(record_id);

-- 17) Skill 生效状态与使用统计（文件在 Git，SQLite 管 active/digest）
CREATE TABLE skill_registry (
  skill TEXT NOT NULL,
  commit_sha TEXT NOT NULL,
  version TEXT NOT NULL,
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('draft','reviewing','active','disabled','retired')),
  risk_level TEXT NOT NULL DEFAULT 'low' CHECK (risk_level IN ('low','medium','high')),
  content_digest TEXT NOT NULL,
  approved_by TEXT,
  approved_at INTEGER,
  derived_from TEXT,
  PRIMARY KEY (skill, commit_sha, scope_type, scope_id)
);
CREATE UNIQUE INDEX uq_skill_active
ON skill_registry(skill, scope_type, scope_id) WHERE state='active';
CREATE TABLE skill_usage (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  skill TEXT NOT NULL,
  commit_sha TEXT NOT NULL,
  session_id TEXT,
  outcome TEXT CHECK (outcome IN ('success','fail','aborted')),
  duration_ms INTEGER,
  ts INTEGER NOT NULL
);
CREATE INDEX idx_skill_usage ON skill_usage(skill, ts);

-- 18) 每日运行指标（成本/质量看板）
CREATE TABLE metrics_daily (
  day TEXT NOT NULL,              -- UTC yyyy-mm-dd
  metric TEXT NOT NULL,
  value INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (day, metric)
);

-- 19) 每个 Scope 库内的租户成员（Project/Team 共享）
CREATE TABLE tenant_member (
  actor TEXT NOT NULL,
  role TEXT NOT NULL,
  added_at INTEGER NOT NULL,
  PRIMARY KEY (actor, role)
);
```

> 回填顺序：先为现有 record 填 `created_by`/`status_before_*`（可为空），为 `policy_epoch` 填 `updated_at`；`index_meta` 去重后再建 `uq_meta_version`；`memory_tag` 从 `memory_version.condition_json` 或抽取结果回填（可选）。
