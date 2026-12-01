//! Online backup and restore.
//!
//! Backup uses `VACUUM INTO`, which produces a consistent single-file copy
//! without stopping the writer. Restore is deliberately conservative: it
//! verifies the candidate file before replacing anything, and it replays the
//! tombstone log so deleted content does not come back (design 9.11).

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};

use crate::error::{MemoryError, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupReceipt {
    pub path: PathBuf,
    pub bytes: u64,
    pub integrity_ok: bool,
}

/// Create a consistent snapshot of `db_path` at `dest`.
pub fn create(db_path: &Path, dest: &Path) -> Result<BackupReceipt> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    if dest.exists() {
        return Err(MemoryError::InvalidIntent(format!(
            "backup destination already exists: {}",
            dest.display()
        )));
    }
    let conn = Connection::open(db_path)?;
    conn.execute("VACUUM INTO ?1", rusqlite::params![dest.to_string_lossy()])?;
    drop(conn);

    let check = Connection::open(dest)?;
    let integrity: String = check.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    let bytes = fs::metadata(dest)?.len();
    Ok(BackupReceipt {
        path: dest.to_path_buf(),
        bytes,
        integrity_ok: integrity == "ok",
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreReceipt {
    pub restored_from: PathBuf,
    pub integrity_ok: bool,
    pub replayed_tombstones: usize,
    pub revived_blocked: usize,
}

/// Restore `backup` over `db_path`.
///
/// Steps (design 9.11): verify backup → replay tombstones recorded after the
/// backup → re-apply them to the restored DB → only then report success.
/// `tombstone_log` is a newline-delimited JSON file written by `append_tombstone_log`.
pub fn restore(
    backup: &Path,
    db_path: &Path,
    tombstone_log: Option<&Path>,
) -> Result<RestoreReceipt> {
    if !backup.exists() {
        return Err(MemoryError::NotFound);
    }
    let check = Connection::open(backup)?;
    let integrity: String = check.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(MemoryError::Other(format!(
            "backup failed integrity_check: {integrity}"
        )));
    }
    drop(check);

    // Copy next to the target first so a failed copy never clobbers the live DB.
    let staging = db_path.with_extension("restore.tmp");
    fs::copy(backup, &staging)?;
    let staged = Connection::open(&staging)?;
    let staged_check: String = staged.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if staged_check != "ok" {
        let _ = fs::remove_file(&staging);
        return Err(MemoryError::Other(
            "staged restore failed integrity_check".to_string(),
        ));
    }

    let (replayed, revived) = match tombstone_log {
        Some(log) if log.exists() => replay_tombstones(&staged, log)?,
        _ => (0, 0),
    };
    drop(staged);

    // Sidecar files would otherwise confuse SQLite after replacement.
    for suffix in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = fs::remove_file(side);
    }
    fs::rename(&staging, db_path)?;

    Ok(RestoreReceipt {
        restored_from: backup.to_path_buf(),
        integrity_ok: true,
        replayed_tombstones: replayed,
        revived_blocked: revived,
    })
}

/// Append a tombstone to the independent log (one JSON object per line).
pub fn append_tombstone_log(
    log: &Path,
    tombstone_id: &str,
    target_type: &str,
    target_id: &str,
    created_at: i64,
) -> Result<()> {
    use std::io::Write;
    if let Some(parent) = log.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(log)?;
    writeln!(
        file,
        "{{\"id\":\"{tombstone_id}\",\"target_type\":\"{target_type}\",\"target_id\":\"{target_id}\",\"created_at\":{created_at}}}"
    )?;
    file.sync_all()?;
    Ok(())
}

fn replay_tombstones(conn: &Connection, log: &Path) -> Result<(usize, usize)> {
    let text = fs::read_to_string(log)?;
    let mut replayed = 0;
    let mut revived_blocked = 0;

    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(id) = value.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(target_type) = value.get("target_type").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(target_id) = value.get("target_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let created_at = value
            .get("created_at")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        // Tombstone row itself (older backups may already contain it).
        conn.execute(
            "INSERT OR IGNORE INTO tombstone \
             (id, target_type, target_id, mode, requested_by, created_at, cleanup_state) \
             VALUES (?1, ?2, ?3, 'hard', 'restore', ?4, 'done')",
            rusqlite::params![id, target_type, target_id, created_at],
        )?;

        // Re-apply the deletion to records that the backup still contains.
        let sql = match target_type {
            "record" => {
                "UPDATE memory_record SET status='tombstoned', updated_at=?1 \
                         WHERE id=?2 AND status <> 'tombstoned'"
            }
            "scope" => {
                let (scope_type, scope_id) = target_id.split_once(':').unwrap_or(("", ""));
                conn.execute(
                    "UPDATE memory_record SET status='tombstoned', updated_at=?1 \
                     WHERE scope_type=?2 AND scope_id=?3 AND status <> 'tombstoned'",
                    rusqlite::params![created_at, scope_type, scope_id],
                )?;
                replayed += 1;
                continue;
            }
            _ => continue,
        };
        let changed = conn.execute(sql, rusqlite::params![created_at, target_id])?;
        replayed += 1;
        if changed > 0 {
            revived_blocked += changed;
        }
    }
    Ok((replayed, revived_blocked))
}

/// Number of records the backup would revive that the log says were deleted.
pub fn pending_revivals(backup: &Path, log: &Path) -> Result<usize> {
    let conn = Connection::open(backup)?;
    let text = fs::read_to_string(log)?;
    let mut count = 0;
    for line in text.lines() {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            continue;
        };
        if value.get("target_type").and_then(|v| v.as_str()) != Some("record") {
            continue;
        }
        let Some(id) = value.get("target_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let present: Option<String> = conn
            .query_row(
                "SELECT status FROM memory_record WHERE id = ?1 AND status <> 'tombstoned'",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .optional()?;
        if present.is_some() {
            count += 1;
        }
    }
    Ok(count)
}
