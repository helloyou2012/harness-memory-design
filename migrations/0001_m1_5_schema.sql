-- M1.5 schema delta: state/lifecycle fields, idempotency, usage, transcript spans.
-- Preconditions: v0.3 baseline schema (appendix-b-ddl.md).
-- This file is intentionally transaction-free; migrations/m1_5_migrate wraps it in
-- BEGIN IMMEDIATE ... COMMIT. rust/tests/invariants.rs executes it
-- directly against migrations/0000_baseline.sql.
--
-- Pre-checks (run by m1_5_migrate, not here):
--   * index_meta has no duplicate (record_id, version)
--   * tombstone has no duplicate (target_type, target_id, mode) in pending/running
-- If either pre-check fails, resolve it before migrating; the unique indexes below
-- will otherwise abort the transaction.

-- 1) State/recovery fields
ALTER TABLE memory_record ADD COLUMN created_by TEXT;
ALTER TABLE memory_record ADD COLUMN status_before_quarantine TEXT;
ALTER TABLE memory_record ADD COLUMN quarantined_at INTEGER;
ALTER TABLE memory_record ADD COLUMN status_before_tombstone TEXT;
ALTER TABLE memory_record ADD COLUMN deleted_at INTEGER;

-- 2) Snapshot version separated from permission epoch
ALTER TABLE policy_epoch ADD COLUMN l0_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE policy_epoch ADD COLUMN updated_at INTEGER;

-- 3) Suppression back-reference (tombstone.recover_until already exists in baseline)
ALTER TABLE suppression ADD COLUMN tombstone_id TEXT;

-- 4) L2 redaction state and token estimate
ALTER TABLE raw_event ADD COLUMN redaction_state TEXT NOT NULL DEFAULT 'none';
ALTER TABLE memory_version ADD COLUMN token_count INTEGER;

-- 5) Task lease fencing
ALTER TABLE task_queue ADD COLUMN lease_token TEXT;
ALTER TABLE task_queue ADD COLUMN lease_owner TEXT;

-- 6) Index metadata uniqueness
-- Requires the pre-check to pass.
CREATE UNIQUE INDEX uq_meta_version ON index_meta(record_id, version);

-- 7) Rebuild tombstone to add the 'restored' cleanup state.
-- SQLite cannot alter a CHECK constraint in place. The table has no incoming FKs.
CREATE TABLE tombstone_m1_5 (
  id TEXT PRIMARY KEY,
  target_type TEXT NOT NULL CHECK (target_type IN ('record','raw_event','session','scope','user')),
  target_id TEXT NOT NULL, mode TEXT NOT NULL CHECK (mode IN ('soft','hard')),
  reason TEXT, requested_by TEXT NOT NULL, created_at INTEGER NOT NULL,
  recover_until INTEGER,
  cleanup_state TEXT NOT NULL DEFAULT 'pending' CHECK (cleanup_state IN ('pending','running','done','failed','restored')),
  cleanup_progress TEXT
);
INSERT INTO tombstone_m1_5
  (id,target_type,target_id,mode,reason,requested_by,created_at,recover_until,cleanup_state,cleanup_progress)
SELECT
  id,target_type,target_id,mode,reason,requested_by,created_at,recover_until,cleanup_state,cleanup_progress
FROM tombstone;
DROP TABLE tombstone;
ALTER TABLE tombstone_m1_5 RENAME TO tombstone;
CREATE INDEX idx_tomb_target ON tombstone(target_type, target_id);
CREATE UNIQUE INDEX uq_tombstone_active
ON tombstone(target_type, target_id, mode)
WHERE cleanup_state IN ('pending','running');

-- 8) Tags
CREATE TABLE memory_tag (
  record_id TEXT NOT NULL,
  version INTEGER NOT NULL,
  tag TEXT NOT NULL,
  PRIMARY KEY (record_id, version, tag)
);
CREATE INDEX idx_tag_tag ON memory_tag(tag);

-- 9) Effective-use signals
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

-- 10) Write idempotency
CREATE TABLE idempotency (
  key TEXT PRIMARY KEY,
  actor TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  result_json TEXT NOT NULL,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);

-- 11) Dreaming batch + rollback metadata
CREATE TABLE change_batch (
  id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('consolidate','reflect','promote','demote','rollback')),
  plan_json TEXT NOT NULL,
  before_json TEXT,
  after_json TEXT,
  state TEXT NOT NULL CHECK (state IN ('planned','applied','rolled_back')),
  created_at INTEGER NOT NULL,
  applied_at INTEGER,
  rolled_back_at INTEGER
);

-- 12) Contiguous index watermark
CREATE TABLE index_watermark (
  index_name TEXT PRIMARY KEY,
  contiguous_tx_from INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);

-- 13) session -> scope mapping (for scope/user deletion resolution)
CREATE TABLE session_scope (
  session_id TEXT NOT NULL,
  scope_type TEXT NOT NULL,
  scope_id TEXT NOT NULL,
  PRIMARY KEY (session_id, scope_type, scope_id)
);
CREATE INDEX idx_sess_scope ON session_scope(scope_type, scope_id);

-- 14) Memory spans in conversation history (transcript redaction)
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

-- 15) Dispute groups (optional; a two-record dispute may use memory_edge.conflicts_with)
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

-- 16) Portable vector fallback (used when sqlite-vec is unavailable).
-- Production may still use memory_vec; retrieval computes cosine over this
-- scoped candidate table as a deterministic fallback.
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

-- 17) Skill registry and usage (files live in a Git-managed directory; SQLite
-- stores activation state and digests).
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

-- 18) Daily operational counters (cost/quality dashboards).
CREATE TABLE metrics_daily (
  day TEXT NOT NULL,              -- UTC yyyy-mm-dd
  metric TEXT NOT NULL,           -- write_ok | write_denied | search | read | forget | cleanup | llm_tokens | llm_calls
  value INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (day, metric)
);

-- 19) Tenant membership per scope database (Project/Team sharing).
CREATE TABLE tenant_member (
  actor TEXT NOT NULL,
  role TEXT NOT NULL,             -- owner|editor|reader|auditor|admin
  added_at INTEGER NOT NULL,
  PRIMARY KEY (actor, role)
);

-- 20) Tamper-evident audit chain (P2).
ALTER TABLE audit_log ADD COLUMN prev_hash TEXT;
ALTER TABLE audit_log ADD COLUMN hash TEXT;
