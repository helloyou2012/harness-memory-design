-- M1.5 backfill. Runs in the same transaction as 0001_m1_5_schema.sql.
-- Every statement must be idempotent: re-running it after a failed attempt
-- (or on a partially populated DB) must not create duplicates.

-- Best-effort created_by: first evidence event's owner.
-- Records with no evidence remain NULL; editor "delete own" is unavailable for
-- pre-migration records until an owner is assigned.
UPDATE memory_record
SET created_by = (
  SELECT re.owner_user
  FROM evidence_link el
  JOIN raw_event re ON re.id = el.raw_event_id
  WHERE el.record_id = memory_record.id
  ORDER BY el.version, el.span_start
  LIMIT 1
)
WHERE created_by IS NULL;

-- policy_epoch.updated_at is required by the composite epoch token.
UPDATE policy_epoch
SET updated_at = CAST(strftime('%s','now') AS INTEGER) * 1000
WHERE updated_at IS NULL;

-- Start with a conservative low-water mark; watermark_repair recomputes the
-- longest contiguous prefix. Starting at 0 means supplemental recall may scan
-- more than necessary until the repair task completes.
INSERT OR IGNORE INTO index_watermark(index_name, contiguous_tx_from, updated_at)
VALUES ('combined', 0, CAST(strftime('%s','now') AS INTEGER) * 1000);

-- Enqueue background repair/normalization work. INSERT OR IGNORE relies on
-- task_queue's partial unique index (type, dedupe_key) for ready/leased rows.
INSERT OR IGNORE INTO task_queue
  (type,payload,dedupe_key,priority,state,attempts,max_attempts,run_after,created_at)
VALUES
  ('watermark_repair','{}','watermark_repair:m1_5',2,'ready',0,8,
   CAST(strftime('%s','now') AS INTEGER) * 1000,
   CAST(strftime('%s','now') AS INTEGER) * 1000);

INSERT OR IGNORE INTO task_queue
  (type,payload,dedupe_key,priority,state,attempts,max_attempts,run_after,created_at)
VALUES
  ('tag_normalize','{}','tag_normalize:m1_5',4,'ready',0,8,
   CAST(strftime('%s','now') AS INTEGER) * 1000,
   CAST(strftime('%s','now') AS INTEGER) * 1000);
