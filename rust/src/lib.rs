//! Memory Core skeleton for the Harness memory subsystem.
//!
//! This crate currently implements the M1.5 migration and the first core
//! building blocks:
//!
//! * `db`          — one writer thread + read-only pool
//! * `model`       — WriteIntent / Scope / Provenance / CommitResult
//! * `policy`      — Policy trait + LocalOwnerPolicy + GrantPolicy
//! * `write`       — synchronous write kernel + conflict arbitration
//! * `admission`   — event selection + Extractor trait + write delegation
//! * `dreaming`    — consolidate/reflect/promote/demote
//! * `l0`          — pinned reserve + L0/delta rendering
//! * `index`       — index_meta + optional FTS5 upsert
//! * `vector`      — portable cosine fallback
//! * `retrieval`   — structured/text/vector/RRF search + as_of + read view
//! * `views`       — Markdown record view + L0 snapshot
//! * `skill`       — Git-managed Skill registry + digest + usage
//! * `idempotency` — write idempotency table helper
//! * `redaction`   — memory span recording + transcript redaction
//! * `worker`      — task lease/complete/fail + render/index + tokio bridge
//!
//! LLM-driven extraction/merge/reflection, native sqlite-vec integration, and
//! the full RBAC/audit matrix remain design-level.

pub mod admission;
pub mod audit;
pub mod backup;
pub mod capability;
pub mod cleanup;
pub mod client;
pub mod config;
pub mod db;
pub mod dreaming;
pub mod dreaming_llm;
pub mod error;
pub mod fanout;
pub mod forget;
pub mod git_skill;
pub mod idempotency;
pub mod index;
pub mod keys;
pub mod l0;
pub mod metrics;
pub mod model;
pub mod policy;
pub mod providers;
pub mod ratelimit;
pub mod redaction;
pub mod retention;
pub mod retrieval;
pub mod selfcheck;
pub mod skill;
pub mod storage;
pub mod util;
pub mod vector;
pub mod views;
pub mod worker;
pub mod write;

pub use db::{DbConfig, MemoryDb, Priority};
pub use error::{MemoryError, Result};
