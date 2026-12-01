//! Skill registry: Git-managed files + SQLite activation/digest state.
//!
//! The file layout is `<root>/<skill>/SKILL.md`. Git history is external; this
//! module verifies the working-tree digest before loading and records usage.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{MemoryError, Result};
use crate::git_skill::GitSkillRepo;
use crate::model::Scope;
use crate::util::sha256_hex;

#[derive(Debug, Clone)]
pub struct SkillRegistry {
    root: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub name: String,
    pub version: String,
    pub commit_sha: String,
    pub body: String,
    pub risk_level: String,
}

impl SkillRegistry {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn git(&self) -> GitSkillRepo {
        GitSkillRepo::new(self.root.clone())
    }

    fn skill_path(&self, name: &str) -> PathBuf {
        self.root.join(safe(name)).join("SKILL.md")
    }

    /// Commit the working tree, then register the resulting commit.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_and_register(
        &self,
        conn: &Connection,
        name: &str,
        version: &str,
        scope: &Scope,
        risk_level: &str,
        derived_from: Option<&str>,
        message: &str,
    ) -> Result<String> {
        let commit = self.git().commit_all(message)?;
        self.register_at_commit(
            conn,
            name,
            version,
            &commit,
            scope,
            risk_level,
            derived_from,
        )?;
        Ok(commit)
    }

    /// Register a specific committed version, reading the file from Git rather
    /// than the working tree (so the digest and commit always agree).
    #[allow(clippy::too_many_arguments)]
    pub fn register_at_commit(
        &self,
        conn: &Connection,
        name: &str,
        version: &str,
        commit_sha: &str,
        scope: &Scope,
        risk_level: &str,
        derived_from: Option<&str>,
    ) -> Result<()> {
        let relative = format!("{}/SKILL.md", safe(name));
        let body = self.git().show(commit_sha, &relative)?;
        let digest = sha256_hex(body.as_bytes());
        conn.execute(
            "INSERT OR REPLACE INTO skill_registry \
             (skill, commit_sha, version, scope_type, scope_id, state, risk_level, \
              content_digest, approved_by, approved_at, derived_from) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'reviewing', ?6, ?7, NULL, NULL, ?8)",
            params![
                name,
                commit_sha,
                version,
                scope.scope_type,
                scope.scope_id,
                risk_level,
                digest,
                derived_from
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register(
        &self,
        conn: &Connection,
        name: &str,
        version: &str,
        commit_sha: &str,
        scope: &Scope,
        risk_level: &str,
        derived_from: Option<&str>,
    ) -> Result<()> {
        let body = fs::read(self.skill_path(name))?;
        let digest = sha256_hex(&body);
        conn.execute(
            "INSERT OR REPLACE INTO skill_registry \
             (skill, commit_sha, version, scope_type, scope_id, state, risk_level, \
              content_digest, approved_by, approved_at, derived_from) \
             VALUES (?1, ?2, ?3, ?4, ?5, 'reviewing', ?6, ?7, NULL, NULL, ?8)",
            params![
                name,
                commit_sha,
                version,
                scope.scope_type,
                scope.scope_id,
                risk_level,
                digest,
                derived_from
            ],
        )?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn activate(
        &self,
        conn: &Connection,
        name: &str,
        scope: &Scope,
        commit_sha: &str,
        approved_by: &str,
        now_ms: i64,
    ) -> Result<()> {
        conn.execute(
            "UPDATE skill_registry SET state='disabled' \
             WHERE skill=?1 AND scope_type=?2 AND scope_id=?3 AND state='active'",
            params![name, scope.scope_type, scope.scope_id],
        )?;
        let updated = conn.execute(
            "UPDATE skill_registry SET state='active', approved_by=?1, approved_at=?2 \
             WHERE skill=?3 AND commit_sha=?4 AND scope_type=?5 AND scope_id=?6",
            params![
                approved_by,
                now_ms,
                name,
                commit_sha,
                scope.scope_type,
                scope.scope_id
            ],
        )?;
        if updated == 0 {
            return Err(MemoryError::NotFound);
        }
        Ok(())
    }

    pub fn disable(&self, conn: &Connection, name: &str, scope: &Scope) -> Result<()> {
        conn.execute(
            "UPDATE skill_registry SET state='disabled' \
             WHERE skill=?1 AND scope_type=?2 AND scope_id=?3 AND state='active'",
            params![name, scope.scope_type, scope.scope_id],
        )?;
        Ok(())
    }

    pub fn load(&self, conn: &Connection, name: &str, scope: &Scope) -> Result<LoadedSkill> {
        let row: Option<(String, String, String, String)> = conn
            .query_row(
                "SELECT version, commit_sha, content_digest, risk_level \
                 FROM skill_registry \
                 WHERE skill=?1 AND scope_type=?2 AND scope_id=?3 AND state='active'",
                params![name, scope.scope_type, scope.scope_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (version, commit_sha, expected_digest, risk_level) =
            row.ok_or(MemoryError::NotFound)?;

        let body = fs::read(self.skill_path(name))?;
        if sha256_hex(&body) != expected_digest {
            return Err(MemoryError::DigestMismatch);
        }
        Ok(LoadedSkill {
            name: name.to_string(),
            version,
            commit_sha,
            body: String::from_utf8_lossy(&body).into_owned(),
            risk_level,
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_usage(
        &self,
        conn: &Connection,
        name: &str,
        commit_sha: &str,
        session_id: Option<&str>,
        outcome: &str,
        duration_ms: Option<i64>,
        now_ms: i64,
    ) -> Result<()> {
        conn.execute(
            "INSERT INTO skill_usage(skill, commit_sha, session_id, outcome, duration_ms, ts) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![name, commit_sha, session_id, outcome, duration_ms, now_ms],
        )?;
        Ok(())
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
