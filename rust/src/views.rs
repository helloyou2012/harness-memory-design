//! Markdown derived views: per-record files and per-scope L0 snapshots.
//!
//! Views are derived, never authoritative. Reads in the service still come from
//! SQLite; these files are for humans, export, and diffing.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{MemoryError, Result};
use crate::l0::render_l0;
use crate::model::Scope;

/// (kind, layer, scope_type, scope_id, status, version, summary, content,
/// provenance, confidence, valid_from, valid_to)
type RecordRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    Option<String>,
    String,
    String,
    f64,
    Option<i64>,
    Option<i64>,
);

#[derive(Debug, Clone)]
pub struct MarkdownViews {
    root: PathBuf,
}

impl MarkdownViews {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn record_path(&self, scope_type: &str, scope_id: &str, record_id: &str) -> PathBuf {
        self.root
            .join(safe(scope_type))
            .join(safe(scope_id))
            .join(format!("{}.md", safe(record_id)))
    }

    /// Delete the derived Markdown file for a record. This is idempotent; a
    /// missing file is not an error (the view may never have been rendered).
    pub fn remove_record(&self, conn: &Connection, record_id: &str) -> Result<bool> {
        let scope: Option<(String, String)> = conn
            .query_row(
                "SELECT scope_type, scope_id FROM memory_record WHERE id = ?1",
                params![record_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((scope_type, scope_id)) = scope else {
            return Ok(false);
        };
        let path = self.record_path(&scope_type, &scope_id, record_id);
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err.into()),
        }
    }

    /// Re-render a scope snapshot so it no longer contains tombstoned records.
    pub fn refresh_scope_snapshot(
        &self,
        conn: &Connection,
        scope_type: &str,
        scope_id: &str,
        budget: i64,
        now_ms: i64,
    ) -> Result<PathBuf> {
        let scope = Scope {
            scope_type: scope_type.to_string(),
            scope_id: scope_id.to_string(),
        };
        self.render_scope_snapshot(conn, &scope, budget, now_ms)
    }

    pub fn render_record(
        &self,
        conn: &Connection,
        record_id: &str,
        now_ms: i64,
    ) -> Result<PathBuf> {
        let row: Option<RecordRow> = conn
            .query_row(
                "SELECT r.kind, r.layer, r.scope_type, r.scope_id, r.status, v.version, \
                        v.summary, v.content, v.provenance_class, COALESCE(v.confidence, 0.0), \
                        v.valid_from, v.valid_to \
                 FROM memory_record r \
                 JOIN memory_version v ON v.record_id = r.id AND v.version = r.current_version \
                 WHERE r.id = ?1",
                params![record_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                        row.get(10)?,
                        row.get(11)?,
                    ))
                },
            )
            .optional()?;

        let (
            kind,
            layer,
            scope_type,
            scope_id,
            status,
            version,
            summary,
            content,
            provenance,
            confidence,
            valid_from,
            valid_to,
        ) = row.ok_or(MemoryError::NotFound)?;

        if status == "tombstoned" || status == "quarantined" {
            return Err(MemoryError::NotFound);
        }

        let path = self
            .root
            .join(safe(&scope_type))
            .join(safe(&scope_id))
            .join(format!("{}.md", safe(record_id)));
        let mut text = format!(
            "<!-- generated_by: harness-memory; record: {}; version: {}; generated_at: {} -->\n",
            record_id, version, now_ms
        );
        text.push_str(&format!("# {} {}\n\n", kind, record_id));
        text.push_str(&format!("- status: {status}\n"));
        text.push_str(&format!("- layer: {layer}\n"));
        text.push_str(&format!("- scope: {scope_type}:{scope_id}\n"));
        text.push_str(&format!("- provenance: {provenance}\n"));
        text.push_str(&format!("- confidence: {confidence}\n"));
        if let Some(summary) = summary {
            text.push_str(&format!("- summary: {summary}\n"));
        }
        if let Some(from) = valid_from {
            text.push_str(&format!("- valid_from: {from}\n"));
        }
        if let Some(to) = valid_to {
            text.push_str(&format!("- valid_to: {to}\n"));
        }
        text.push('\n');
        text.push_str(&content);
        text.push('\n');

        atomic_write(&path, &text)?;
        Ok(path)
    }

    pub fn render_scope_snapshot(
        &self,
        conn: &Connection,
        scope: &Scope,
        budget: i64,
        now_ms: i64,
    ) -> Result<PathBuf> {
        let rendered = render_l0(conn, std::slice::from_ref(scope), budget, now_ms)?;
        let path = self
            .root
            .join(safe(&scope.scope_type))
            .join(safe(&scope.scope_id))
            .join("core.md");
        let mut text = format!(
            "<!-- generated_by: harness-memory; scope: {}; generated_at: {} -->\n",
            scope.label(),
            now_ms
        );
        text.push_str(&rendered.text);
        text.push('\n');
        atomic_write(&path, &text)?;
        Ok(path)
    }
}

fn safe(part: &str) -> String {
    part.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn atomic_write(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, content)?;
    fs::rename(&tmp, path)?;
    Ok(())
}
