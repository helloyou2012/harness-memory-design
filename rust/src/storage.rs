//! Multi-tenant storage routing.
//!
//! One SQLite file per physical boundary:
//! * `<root>/tenant/<tenant>/user/<user>/memory.db` — personal scopes
//! * `<root>/tenant/<tenant>/shared/<hash>.db`      — project/team/agent scopes
//!
//! The router is the only place that decides which file a scope lives in, so
//! permission boundaries and physical boundaries stay aligned (ADR-9). Cross-DB
//! work is never done in one transaction; callers split it into per-DB
//! transactions and rely on the outbox/queue for follow-up work.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::db::{DbConfig, MemoryDb};
use crate::error::{MemoryError, Result};
use crate::model::Scope;
use crate::util::sha256_hex;

const BASELINE_SQL: &str = include_str!("../../migrations/0000_baseline.sql");
const M1_5_SCHEMA_SQL: &str = include_str!("../../migrations/0001_m1_5_schema.sql");
const M1_5_BACKFILL_SQL: &str = include_str!("../../migrations/0001_m1_5_backfill.sql");
const TARGET_VERSION: i64 = 2;

/// Create a fresh per-scope database: baseline → M1.5 schema → backfill.
/// Existing databases are left untouched (returns `false`).
/// Schema version this build expects. Startup refuses a mismatched database
/// so a newer/older binary never silently misreads the schema (P1 gating).
pub const CURRENT_SCHEMA_VERSION: i64 = 2;

/// Read the applied schema version (0 if the table is absent).
pub fn schema_version(conn: &Connection) -> Result<i64> {
    let present: i64 = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
        [],
        |row| row.get(0),
    )?;
    if present == 0 {
        return Ok(0);
    }
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(version),0) FROM schema_version",
        [],
        |row| row.get(0),
    )?)
}

pub fn bootstrap(path: &Path) -> Result<bool> {
    bootstrap_with_key(path, None)
}

/// Bootstrap a fresh database. `key` enables SQLCipher (must be a SQLCipher
/// build). The schema is created in WAL mode and the M1.5 delta is applied
/// statement-by-statement, both of which avoid SQLCipher "table is locked"
/// errors during the tombstone rebuild / journal-mode transition.
pub fn bootstrap_with_key(path: &Path, key: Option<&str>) -> Result<bool> {
    if path.exists() {
        let conn = open_keyed(path, key)?;
        let version: i64 = conn.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
            [],
            |row| row.get(0),
        )?;
        return Ok(version == 0);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = open_keyed(path, key)?;
    conn.execute_batch("PRAGMA journal_mode=WAL;")?;
    apply_sql(&conn, BASELINE_SQL)?;
    apply_sql(&conn, M1_5_SCHEMA_SQL)?;
    apply_sql(&conn, M1_5_BACKFILL_SQL)?;
    conn.execute(
        "INSERT INTO schema_version(version, applied_at) VALUES (?1, 0)",
        rusqlite::params![TARGET_VERSION],
    )?;
    Ok(true)
}

fn open_keyed(path: &Path, key: Option<&str>) -> Result<Connection> {
    let conn = Connection::open(path)?;
    if let Some(key) = key {
        conn.pragma_update(None, "key", key)?;
    }
    Ok(conn)
}

/// Strip full-line comments and run each statement separately so cursors are
/// finalized between statements (SQLCipher-safe for DROP/RENAME migrations).
fn apply_sql(conn: &Connection, sql: &str) -> Result<()> {
    let cleaned: String = sql
        .lines()
        .filter(|l| !l.trim_start().starts_with("--"))
        .collect::<Vec<_>>()
        .join("\n");
    for stmt in cleaned.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            conn.execute_batch(s)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct StorageLayout {
    root: PathBuf,
}

impl StorageLayout {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Path for a scope, given its tenant. Personal scopes get a per-user DB;
    /// shared scopes get a per-scope-id DB (project/team/agent).
    pub fn path_for(&self, tenant: &str, scope: &Scope) -> PathBuf {
        match scope.scope_type.as_str() {
            "user" => self
                .root
                .join("tenant")
                .join(safe(tenant))
                .join("user")
                .join(safe(&scope.scope_id))
                .join("memory.db"),
            _ => {
                let digest =
                    sha256_hex(format!("{}:{}", scope.scope_type, scope.scope_id).as_bytes());
                self.root
                    .join("tenant")
                    .join(safe(tenant))
                    .join("shared")
                    .join(format!("{}-{}.db", safe(&scope.scope_type), &digest[..16]))
            }
        }
    }
}

/// Opens and caches one `MemoryDb` per physical file.
pub struct ScopeRouter {
    layout: StorageLayout,
    config: DbConfig,
    open: Mutex<HashMap<PathBuf, Arc<MemoryDb>>>,
}

impl ScopeRouter {
    pub fn new(layout: StorageLayout, config: DbConfig) -> Self {
        Self {
            layout,
            config,
            open: Mutex::new(HashMap::new()),
        }
    }

    pub fn layout(&self) -> &StorageLayout {
        &self.layout
    }

    pub fn config(&self) -> &DbConfig {
        &self.config
    }

    pub fn db_for(&self, tenant: &str, scope: &Scope) -> Result<Arc<MemoryDb>> {
        let path = self.layout.path_for(tenant, scope);
        if let Some(db) = self
            .open
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&path)
        {
            return Ok(Arc::clone(db));
        }
        bootstrap(&path)?;
        let db = Arc::new(MemoryDb::open(&path, self.config.clone())?);
        self.open
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(path, Arc::clone(&db));
        Ok(db)
    }

    /// Group scopes by the physical DB they belong to. A caller that must touch
    /// several scopes uses this to open one transaction per DB.
    pub fn group(&self, tenant: &str, scopes: &[Scope]) -> Result<Vec<(PathBuf, Arc<MemoryDb>)>> {
        let mut groups: Vec<(PathBuf, Arc<MemoryDb>)> = Vec::new();
        for scope in scopes {
            let path = self.layout.path_for(tenant, scope);
            if groups.iter().any(|(existing, _)| existing == &path) {
                continue;
            }
            let db = self.db_for(tenant, scope)?;
            groups.push((path, db));
        }
        Ok(groups)
    }

    /// Reject a scope whose file would escape the tenant root (defense in depth
    /// against crafted scope ids).
    pub fn validate_scope(&self, tenant: &str, scope: &Scope) -> Result<()> {
        let path = self.layout.path_for(tenant, scope);
        let root = self.layout.root();
        if !path.starts_with(root) {
            return Err(MemoryError::Denied);
        }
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub actor: String,
    pub role: String,
}

impl ScopeRouter {
    /// Add or replace a member of a shared scope, then mirror it into that
    /// database's `role_binding` so `GrantPolicy` sees it immediately.
    pub fn add_member(
        &self,
        tenant: &str,
        scope: &Scope,
        actor: &str,
        role: &str,
        now_ms: i64,
    ) -> Result<()> {
        if !["owner", "editor", "reader", "auditor", "admin"].contains(&role) {
            return Err(MemoryError::InvalidIntent(format!("unknown role: {role}")));
        }
        if scope.scope_type == "user" {
            return Err(MemoryError::InvalidIntent(
                "user scopes are single-owner; membership applies to shared scopes".to_string(),
            ));
        }
        let db = self.db_for(tenant, scope)?;
        db.write_tx(crate::db::Priority::Sync, {
            let scope = scope.clone();
            let actor = actor.to_string();
            let role = role.to_string();
            move |conn| {
                conn.execute(
                    "INSERT INTO tenant_member(actor, role, added_at) VALUES (?1, ?2, ?3) \
                     ON CONFLICT(actor, role) DO UPDATE SET added_at = excluded.added_at",
                    rusqlite::params![actor, role, now_ms],
                )?;
                conn.execute(
                    "INSERT OR REPLACE INTO role_binding(actor, role, scope_type, scope_id) \
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![actor, role, scope.scope_type, scope.scope_id],
                )?;
                conn.execute(
                    "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
                     VALUES (?1, ?2, 1, 1, ?3) \
                     ON CONFLICT(scope_type, scope_id) DO UPDATE SET \
                       epoch = policy_epoch.epoch + 1, updated_at = excluded.updated_at",
                    rusqlite::params![scope.scope_type, scope.scope_id, now_ms],
                )?;
                Ok(())
            }
        })?;
        Ok(())
    }

    /// Remove a member and every role binding for them in this scope DB.
    pub fn remove_member(
        &self,
        tenant: &str,
        scope: &Scope,
        actor: &str,
        now_ms: i64,
    ) -> Result<usize> {
        let db = self.db_for(tenant, scope)?;
        let removed = db.write_tx(crate::db::Priority::Sync, {
            let scope = scope.clone();
            let actor = actor.to_string();
            move |conn| {
                let removed = conn.execute(
                    "DELETE FROM tenant_member WHERE actor = ?1",
                    rusqlite::params![actor],
                )?;
                conn.execute(
                    "DELETE FROM role_binding WHERE actor = ?1 AND scope_type = ?2 AND scope_id = ?3",
                    rusqlite::params![actor, scope.scope_type, scope.scope_id],
                )?;
                // Any membership change invalidates cached authorization.
                conn.execute(
                    "INSERT INTO policy_epoch(scope_type, scope_id, epoch, l0_version, updated_at) \
                     VALUES (?1, ?2, 1, 1, ?3) \
                     ON CONFLICT(scope_type, scope_id) DO UPDATE SET \
                       epoch = policy_epoch.epoch + 1, updated_at = excluded.updated_at",
                    rusqlite::params![scope.scope_type, scope.scope_id, now_ms],
                )?;
                Ok(removed)
            }
        })?;
        Ok(removed)
    }

    pub fn members(&self, tenant: &str, scope: &Scope) -> Result<Vec<Member>> {
        let db = self.db_for(tenant, scope)?;
        db.read(|conn| {
            let rows = conn
                .prepare("SELECT actor, role FROM tenant_member ORDER BY actor, role")?
                .query_map([], |row| {
                    Ok(Member {
                        actor: row.get(0)?,
                        role: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// Every database file belonging to a tenant (user + shared).
    pub fn tenant_databases(&self, tenant: &str) -> Result<Vec<PathBuf>> {
        let root = self.layout.root().join("tenant").join(safe(tenant));
        let mut out = Vec::new();
        if !root.exists() {
            return Ok(out);
        }
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .map(|ext| ext == "db")
                    .unwrap_or(false)
                {
                    // User DBs are always `memory.db`; shared DBs are
                    // `<type>-<hash>.db`, so match any .db file.
                    out.push(path);
                }
            }
        }
        out.sort();
        Ok(out)
    }
}
