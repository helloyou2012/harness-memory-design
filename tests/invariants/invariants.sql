-- Invariant violation queries for the M1.5 reference harness.
-- Each query returns rows only when the invariant is violated.
-- rust/tests/invariants.rs parses the "-- name:" markers and asserts empty
-- results for valid fixtures, and non-empty results for intentionally broken fixtures.

-- name: inv1_duplicate_current_version
SELECT record_id, COUNT(*) AS current_versions
FROM memory_version
WHERE tx_to IS NULL
GROUP BY record_id
HAVING COUNT(*) > 1;

-- name: inv2_tombstoned_or_quarantined_in_index
SELECT m.record_id, r.status
FROM index_meta m
JOIN memory_record r ON r.id = m.record_id
WHERE r.status IN ('tombstoned','quarantined');

-- name: inv9_restored_with_suppression
SELECT s.fingerprint, s.tombstone_id
FROM suppression s
JOIN tombstone t ON t.id = s.tombstone_id
WHERE t.cleanup_state = 'restored';

-- name: inv10_current_without_evidence
SELECT r.id, v.version
FROM memory_record r
JOIN memory_version v ON v.record_id = r.id AND v.tx_to IS NULL
WHERE r.status NOT IN ('tombstoned')
  AND v.change_reason <> 'user_confirm'
  AND NOT EXISTS (
    SELECT 1 FROM evidence_link e
    WHERE e.record_id = v.record_id AND e.version = v.version
  );

-- name: inv11_watermark_gap
SELECT v.record_id, v.version
FROM memory_version v
JOIN memory_record r ON r.id = v.record_id
JOIN index_watermark w ON w.index_name = 'combined'
LEFT JOIN index_meta m ON m.record_id = v.record_id AND m.version = v.version
WHERE v.tx_to IS NULL
  AND v.tx_from <= w.contiguous_tx_from
  AND m.rowid IS NULL
  AND r.status NOT IN ('tombstoned');

-- name: inv13_user_stated_not_user_role
SELECT v.record_id, v.version, re.role
FROM memory_version v
JOIN evidence_link e ON e.record_id = v.record_id AND e.version = v.version
JOIN raw_event re ON re.id = e.raw_event_id
WHERE v.provenance_class = 'user_stated'
  AND re.role <> 'user';
