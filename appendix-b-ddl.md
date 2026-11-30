# 附录 B：完整 DDL 与索引

> 约定：时间为 UTC 毫秒 INTEGER；布尔为 0/1；JSON 存 TEXT。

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
  cleanup_state TEXT NOT NULL DEFAULT 'pending' CHECK (cleanup_state IN ('pending','running','done','failed')),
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
