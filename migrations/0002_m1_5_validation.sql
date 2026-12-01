-- M1.5 post-migration validation.
-- Each SELECT returns (check_name, violations); violations must be 0.
-- m1_5_migrate also runs PRAGMA integrity_check / foreign_key_check.
-- This file is also a useful template for startup self-checks and CI tests.

PRAGMA integrity_check;
PRAGMA foreign_key_check;

SELECT 'schema_version_not_2' AS check_name,
       CASE WHEN MAX(version) = 2 THEN 0 ELSE 1 END AS violations
FROM schema_version;

SELECT 'inv1_duplicate_current_version' AS check_name,
       COUNT(*) AS violations
FROM (
  SELECT record_id
  FROM memory_version
  WHERE tx_to IS NULL
  GROUP BY record_id
  HAVING COUNT(*) > 1
);

SELECT 'inv10_current_without_evidence' AS check_name,
       COUNT(*) AS violations
FROM (
  SELECT r.id
  FROM memory_record r
  JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL
  WHERE r.status NOT IN ('tombstoned')
    AND v.change_reason <> 'user_confirm'
    AND NOT EXISTS (
      SELECT 1 FROM evidence_link e
      WHERE e.record_id = v.record_id AND e.version = v.version
    )
);

SELECT 'inv11_watermark_gap' AS check_name,
       COUNT(*) AS violations
FROM (
  SELECT v.record_id
  FROM memory_version v
  JOIN memory_record r ON r.id = v.record_id
  JOIN index_watermark w ON w.index_name = 'combined'
  LEFT JOIN index_meta m ON m.record_id = v.record_id AND m.version = v.version
  WHERE v.tx_to IS NULL
    AND v.tx_from <= w.contiguous_tx_from
    AND m.rowid IS NULL
    AND r.status NOT IN ('tombstoned')
);

SELECT 'index_meta_duplicates' AS check_name,
       COUNT(*) AS violations
FROM (
  SELECT record_id, version
  FROM index_meta
  GROUP BY record_id, version
  HAVING COUNT(*) > 1
);

SELECT 'active_tombstone_duplicates' AS check_name,
       COUNT(*) AS violations
FROM (
  SELECT target_type, target_id, mode
  FROM tombstone
  WHERE cleanup_state IN ('pending','running')
  GROUP BY target_type, target_id, mode
  HAVING COUNT(*) > 1
);

SELECT 'policy_epoch_missing_updated_at' AS check_name,
       COUNT(*) AS violations
FROM policy_epoch
WHERE updated_at IS NULL;

SELECT 'index_watermark_missing' AS check_name,
       CASE WHEN COUNT(*) = 1 THEN 0 ELSE 1 END AS violations
FROM index_watermark
WHERE index_name = 'combined';
