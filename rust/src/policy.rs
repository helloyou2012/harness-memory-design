//! Policy boundaries: a local owner policy and a grant/role snapshot policy.

use rusqlite::params;

use crate::db::MemoryDb;
use crate::error::{MemoryError, Result};
use crate::model::Scope;

pub struct ReadContext<'a> {
    pub actor: &'a str,
    pub purpose: &'a str,
}

pub trait Policy {
    fn allow_write(&self, actor: &str, scope: &Scope) -> Result<()>;
    fn allow_read(&self, ctx: &ReadContext<'_>, scope: &Scope) -> Result<()>;

    /// admin/auditor may see metadata of quarantined records, but not content.
    fn allow_metadata(&self, _ctx: &ReadContext<'_>, _scope: &Scope) -> bool {
        false
    }

    /// Content of quarantined records is admin-only and needs break-glass.
    fn allow_quarantined(&self, _ctx: &ReadContext<'_>) -> bool {
        false
    }

    /// admin is denied body reads by default (least privilege).
    fn allow_body(&self, _ctx: &ReadContext<'_>) -> bool {
        true
    }
}

/// Local single-user policy: a user scope is readable/writable only by that user.
/// Project/team/agent scopes are allowed in the MVP and must be replaced by
/// RBAC/grant checks before multi-user deployment.
pub struct LocalOwnerPolicy;

impl Policy for LocalOwnerPolicy {
    fn allow_write(&self, actor: &str, scope: &Scope) -> Result<()> {
        if scope.scope_type == "user" && actor != scope.scope_id {
            return Err(MemoryError::Denied);
        }
        Ok(())
    }

    fn allow_read(&self, ctx: &ReadContext<'_>, scope: &Scope) -> Result<()> {
        if ctx.purpose.trim().is_empty() {
            return Err(MemoryError::Denied);
        }
        if scope.scope_type == "user" && ctx.actor != scope.scope_id {
            return Err(MemoryError::Denied);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct RoleBinding {
    role: String,
    scope_type: String,
    scope_id: String,
}

#[derive(Debug, Clone)]
struct Grant {
    kind: String,
    purpose: Option<String>,
    scope_type: String,
    scope_id: String,
    granted: i64,
    revoked_at: Option<i64>,
}

/// Snapshot of `role_binding` + `grant_record` for one actor.
///
/// Load once per call/transaction; it is intentionally not a live view. This
/// keeps the read path free of hidden DB access inside `Policy`.
pub struct GrantPolicy {
    actor: String,
    roles: Vec<RoleBinding>,
    grants: Vec<Grant>,
}

impl GrantPolicy {
    pub fn load(db: &MemoryDb, actor: &str) -> Result<Self> {
        let (roles, grants) = db.read(|conn| {
            let roles = conn
                .prepare("SELECT role, scope_type, scope_id FROM role_binding WHERE actor = ?1")?
                .query_map(params![actor], |row| {
                    Ok(RoleBinding {
                        role: row.get(0)?,
                        scope_type: row.get(1)?,
                        scope_id: row.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            let grants = conn
                .prepare(
                    "SELECT kind, purpose, scope_type, scope_id, granted, revoked_at \
                     FROM grant_record WHERE subject_user = ?1",
                )?
                .query_map(params![actor], |row| {
                    Ok(Grant {
                        kind: row.get(0)?,
                        purpose: row.get(1)?,
                        scope_type: row.get(2)?,
                        scope_id: row.get(3)?,
                        granted: row.get(4)?,
                        revoked_at: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            Ok((roles, grants))
        })?;

        Ok(Self {
            actor: actor.to_string(),
            roles,
            grants,
        })
    }

    fn has_role(&self, scope: &Scope, allowed: &[&str]) -> bool {
        self.roles.iter().any(|binding| {
            binding.scope_type == scope.scope_type
                && binding.scope_id == scope.scope_id
                && allowed.contains(&binding.role.as_str())
        })
    }

    fn has_purpose_grant(&self, scope: &Scope, purpose: &str) -> bool {
        self.grants.iter().any(|grant| {
            grant.kind == "purpose"
                && grant.granted != 0
                && grant.revoked_at.is_none()
                && grant.scope_type == scope.scope_type
                && grant.scope_id == scope.scope_id
                && (grant.purpose.as_deref() == Some(purpose) || grant.purpose.is_none())
        })
    }
}

impl Policy for GrantPolicy {
    fn allow_write(&self, actor: &str, scope: &Scope) -> Result<()> {
        if actor != self.actor {
            return Err(MemoryError::Denied);
        }
        if !self.has_role(scope, &["owner", "editor"]) {
            return Err(MemoryError::Denied);
        }
        Ok(())
    }

    fn allow_read(&self, ctx: &ReadContext<'_>, scope: &Scope) -> Result<()> {
        if ctx.actor != self.actor {
            return Err(MemoryError::Denied);
        }
        if ctx.purpose.trim().is_empty() {
            return Err(MemoryError::Denied);
        }
        if !self.has_role(
            scope,
            &[
                "owner",
                "editor",
                "reader",
                "agent_runtime",
                "auditor",
                "admin",
            ],
        ) {
            return Err(MemoryError::Denied);
        }
        // Break-glass overrides the purpose grant but is still audited by the
        // caller as an admin action.
        if !self.has_purpose_grant(scope, ctx.purpose) && !self.break_glass_active(ctx.purpose) {
            return Err(MemoryError::Denied);
        }
        // auditor/admin pass here; `allow_body` downgrades them to metadata-only
        // unless break-glass is active.
        Ok(())
    }

    fn allow_metadata(&self, ctx: &ReadContext<'_>, scope: &Scope) -> bool {
        ctx.actor == self.actor
            && self.has_role(scope, &["auditor", "admin"])
            && self.has_purpose_grant(scope, ctx.purpose)
    }

    fn allow_quarantined(&self, ctx: &ReadContext<'_>) -> bool {
        ctx.actor == self.actor && self.break_glass_active(ctx.purpose)
    }

    fn allow_body(&self, ctx: &ReadContext<'_>) -> bool {
        if ctx.actor != self.actor {
            return false;
        }
        // admin/auditor need break-glass for bodies; everyone else is normal.
        if self
            .roles
            .iter()
            .all(|role| !matches!(role.role.as_str(), "admin" | "auditor"))
        {
            return true;
        }
        self.break_glass_active(ctx.purpose)
    }
}

impl GrantPolicy {
    fn has_role_in(&self, allowed: &[&str]) -> bool {
        self.roles
            .iter()
            .any(|binding| allowed.contains(&binding.role.as_str()))
    }

    /// Break-glass is expressed as a purpose of the form
    /// `break_glass:<reason>` and requires an `admin` role binding somewhere.
    fn break_glass_active(&self, purpose: &str) -> bool {
        purpose.starts_with("break_glass:") && self.has_role_in(&["admin"])
    }

    pub fn roles(&self) -> Vec<String> {
        self.roles.iter().map(|role| role.role.clone()).collect()
    }
}
