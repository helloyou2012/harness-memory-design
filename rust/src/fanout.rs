//! Cross-database operations for a tenant.
//!
//! A tenant's data is split across per-scope SQLite files, so nothing here can
//! be one transaction. Each database is updated in its own transaction and the
//! caller gets a per-database report; partial failure is reported, not hidden.

use std::path::PathBuf;

use crate::error::Result;
use crate::forget::{forget, ForgetMode, ForgetRequest, ForgetTarget};
use crate::storage::ScopeRouter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DatabaseOutcome {
    pub path: PathBuf,
    pub affected: usize,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutReport {
    pub databases: Vec<DatabaseOutcome>,
}

impl FanoutReport {
    pub fn total_affected(&self) -> usize {
        self.databases.iter().map(|db| db.affected).sum()
    }

    pub fn failed(&self) -> Vec<&DatabaseOutcome> {
        self.databases
            .iter()
            .filter(|db| db.error.is_some())
            .collect()
    }
}

/// Delete every record owned by `user` across all of a tenant's databases.
/// Shared databases contribute only if a user-scoped record exists there, which
/// is unusual but possible after imports.
pub fn forget_user_everywhere(
    router: &ScopeRouter,
    tenant: &str,
    user: &str,
    mode: ForgetMode,
    actor: &str,
    now_ms: i64,
) -> Result<FanoutReport> {
    forget_user_everywhere_with_retries(
        router,
        tenant,
        user,
        mode,
        actor,
        now_ms,
        DEFAULT_FANOUT_RETRIES,
    )
}

/// Each per-DB forget is idempotent (a second call reuses the pending
/// tombstone), so retries are safe. `attempts` counts the first try.
pub const DEFAULT_FANOUT_RETRIES: u32 = 3;

pub fn forget_user_everywhere_with_retries(
    router: &ScopeRouter,
    tenant: &str,
    user: &str,
    mode: ForgetMode,
    actor: &str,
    now_ms: i64,
    attempts: u32,
) -> Result<FanoutReport> {
    let mut databases = Vec::new();
    for path in router.tenant_databases(tenant)? {
        let db = crate::db::MemoryDb::open(&path, router.config().clone())?;
        let mut last_error = None;
        let mut affected = 0;
        for attempt in 0..attempts.max(1) {
            if attempt > 0 {
                std::thread::sleep(std::time::Duration::from_millis(50 * (1 << attempt)));
            }
            let outcome = forget(
                &db,
                ForgetRequest {
                    target: ForgetTarget::User(user.to_string()),
                    mode: mode.clone(),
                    actor: actor.to_string(),
                    reason: Some("tenant fanout".to_string()),
                    recovery_ms: 0,
                },
                now_ms,
            );
            match outcome {
                Ok(receipt) => {
                    affected = receipt.affected_records;
                    last_error = None;
                    break;
                }
                Err(err) => last_error = Some(err.to_string()),
            }
        }
        databases.push(DatabaseOutcome {
            path,
            affected,
            error: last_error,
        });
    }
    Ok(FanoutReport { databases })
}

/// Remove a member from every shared scope in the tenant and bump epochs.
pub fn remove_member_everywhere(
    router: &ScopeRouter,
    tenant: &str,
    member: &str,
    now_ms: i64,
) -> Result<FanoutReport> {
    use crate::model::Scope;

    let mut databases = Vec::new();
    for path in router.tenant_databases(tenant)? {
        let db = crate::db::MemoryDb::open(&path, router.config().clone())?;
        let scopes: Vec<Scope> = match db.read(|conn| {
            Ok(conn
                .prepare("SELECT DISTINCT scope_type, scope_id FROM role_binding WHERE actor = ?1")?
                .query_map(rusqlite::params![member], |row| {
                    Ok(Scope {
                        scope_type: row.get(0)?,
                        scope_id: row.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        }) {
            Ok(scopes) => scopes,
            Err(err) => {
                databases.push(DatabaseOutcome {
                    path,
                    affected: 0,
                    error: Some(err.to_string()),
                });
                continue;
            }
        };

        if scopes.is_empty() {
            continue;
        }
        let mut affected = 0;
        let mut error = None;
        for scope in scopes {
            match router.remove_member(tenant, &scope, member, now_ms) {
                Ok(_) => affected += 1,
                Err(err) => error = Some(err.to_string()),
            }
        }
        databases.push(DatabaseOutcome {
            path,
            affected,
            error,
        });
    }
    Ok(FanoutReport { databases })
}
