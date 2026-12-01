//! TOML/env configuration with validation.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::db::DbConfig;
use crate::error::{MemoryError, Result};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MemoryConfig {
    pub data_dir: PathBuf,
    pub sqlite: SqliteConfig,
    pub runtime: RuntimeConfig,
    pub retrieval: RetrievalConfig,
    pub worker: WorkerConfig,
    pub security: SecurityConfig,
    pub providers: ProvidersConfig,
    pub backup: BackupConfig,
    pub retention: crate::retention::RetentionConfig,
}

impl Default for MemoryConfig {
    fn default() -> Self {
        Self {
            data_dir: dirs_home().join(".harness").join("memory"),
            sqlite: SqliteConfig::default(),
            runtime: RuntimeConfig::default(),
            retrieval: RetrievalConfig::default(),
            worker: WorkerConfig::default(),
            security: SecurityConfig::default(),
            providers: ProvidersConfig::default(),
            backup: BackupConfig::default(),
            retention: crate::retention::RetentionConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SqliteConfig {
    pub journal_mode: String,
    pub synchronous: String,
    pub busy_timeout_ms: u64,
    pub mmap_size_mb: u64,
    pub encryption: bool,
    pub encryption_key_env: String,
    pub encryption_key_file: Option<PathBuf>,
    pub vec_extension: Option<PathBuf>,
}

impl Default for SqliteConfig {
    fn default() -> Self {
        Self {
            journal_mode: "WAL".to_string(),
            synchronous: "NORMAL".to_string(),
            busy_timeout_ms: 5_000,
            mmap_size_mb: 256,
            encryption: false,
            encryption_key_env: "HARNESS_MEMORY_DB_KEY".to_string(),
            encryption_key_file: None,
            vec_extension: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    pub read_pool_size: usize,
    pub sync_queue: usize,
    pub background_queue: usize,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            read_pool_size: 4,
            sync_queue: 64,
            background_queue: 256,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RetrievalConfig {
    pub top_k_per_route: usize,
    pub top_n_rerank: usize,
    pub max_returned_tokens: i64,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        Self {
            top_k_per_route: 50,
            top_n_rerank: 20,
            max_returned_tokens: 2_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WorkerConfig {
    pub concurrency: usize,
    pub lease_seconds: i64,
    pub max_attempts: i64,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            concurrency: 2,
            lease_seconds: 120,
            max_attempts: 8,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub audit_read_sample_rate: f64,
    pub encrypt_views: bool,
    pub rate_limit_per_minute: u32,
    pub max_records_per_scope: i64,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            audit_read_sample_rate: 0.05,
            encrypt_views: false,
            rate_limit_per_minute: 0,
            max_records_per_scope: 0,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BackupConfig {
    pub enabled: bool,
    pub keep: usize,
    pub dir: Option<PathBuf>,
}

impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keep: 14,
            dir: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
#[derive(Default)]
pub struct ProvidersConfig {
    pub llm: LlmConfig,
    pub embedding: EmbeddingConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub timeout_ms: u64,
    pub max_tokens: usize,
    pub max_candidates: usize,
    pub daily_token_budget: i64,
    pub max_requests_per_minute: u32,
    pub max_retries: u32,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            kind: "disabled".to_string(),
            base_url: String::new(),
            model: "mock".to_string(),
            api_key_env: "HARNESS_LLM_API_KEY".to_string(),
            timeout_ms: 30_000,
            max_tokens: 2_048,
            max_candidates: 20,
            daily_token_budget: 0,
            max_requests_per_minute: 60,
            max_retries: 2,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct EmbeddingConfig {
    pub kind: String,
    pub base_url: String,
    pub model: String,
    pub api_key_env: String,
    pub dim: usize,
    pub batch_size: usize,
    pub timeout_ms: u64,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            kind: "disabled".to_string(),
            base_url: String::new(),
            model: "mock".to_string(),
            api_key_env: "HARNESS_EMBEDDING_API_KEY".to_string(),
            dim: 1024,
            batch_size: 32,
            timeout_ms: 30_000,
        }
    }
}

impl MemoryConfig {
    pub fn load(path: Option<&Path>) -> Result<Self> {
        let mut config = match path {
            Some(path) => toml::from_str(&fs::read_to_string(path)?)
                .map_err(|err| MemoryError::Other(format!("config: {err}")))?,
            None => Self::default(),
        };
        apply_env(&mut config)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.runtime.read_pool_size == 0 {
            return Err(MemoryError::Other(
                "runtime.read_pool_size must be > 0".to_string(),
            ));
        }
        if self.runtime.sync_queue == 0 || self.runtime.background_queue == 0 {
            return Err(MemoryError::Other("runtime queues must be > 0".to_string()));
        }
        if self.sqlite.busy_timeout_ms == 0 {
            return Err(MemoryError::Other(
                "sqlite.busy_timeout_ms must be > 0".to_string(),
            ));
        }
        if self.retrieval.top_k_per_route == 0 || self.retrieval.max_returned_tokens <= 0 {
            return Err(MemoryError::Other(
                "retrieval limits must be > 0".to_string(),
            ));
        }
        if self.worker.lease_seconds <= 0 || self.worker.max_attempts <= 0 {
            return Err(MemoryError::Other(
                "worker lease/attempts must be > 0".to_string(),
            ));
        }
        if self.sqlite.encryption && !cfg!(feature = "sqlcipher") {
            return Err(MemoryError::Other(
                "sqlite.encryption=true requires building with --features sqlcipher".to_string(),
            ));
        }
        if self.sqlite.encryption
            && crate::keys::resolve_db_key(
                &self.sqlite.encryption_key_env,
                self.sqlite.encryption_key_file.as_deref(),
            )?
            .is_none()
        {
            return Err(MemoryError::Other(
                "sqlite.encryption=true requires a key via keyfile or env".to_string(),
            ));
        }
        if !(0.0..=1.0).contains(&self.security.audit_read_sample_rate) {
            return Err(MemoryError::Other(
                "security.audit_read_sample_rate must be within 0..=1".to_string(),
            ));
        }
        if self.providers.llm.timeout_ms == 0
            || self.providers.llm.max_tokens == 0
            || self.providers.llm.max_candidates == 0
        {
            return Err(MemoryError::Other(
                "providers.llm timeout/tokens/candidates must be > 0".to_string(),
            ));
        }
        if ![
            "disabled",
            "mock",
            "openai-chat",
            "openai-compatible",
            "openai-responses",
            "anthropic",
        ]
        .contains(&self.providers.llm.kind.as_str())
        {
            return Err(MemoryError::Other(format!(
                "unknown providers.llm.kind: {}",
                self.providers.llm.kind
            )));
        }
        if !["disabled", "mock"].contains(&self.providers.llm.kind.as_str())
            && (self.providers.llm.base_url.trim().is_empty()
                || self.providers.llm.model.trim().is_empty())
        {
            return Err(MemoryError::Other(
                "providers.llm base_url/model are required".to_string(),
            ));
        }
        if self.providers.embedding.dim == 0 || self.providers.embedding.batch_size == 0 {
            return Err(MemoryError::Other(
                "providers.embedding dim/batch_size must be > 0".to_string(),
            ));
        }
        if !["disabled", "mock", "openai", "openai-compatible"]
            .contains(&self.providers.embedding.kind.as_str())
        {
            return Err(MemoryError::Other(format!(
                "unknown providers.embedding.kind: {}",
                self.providers.embedding.kind
            )));
        }
        if !["disabled", "mock"].contains(&self.providers.embedding.kind.as_str())
            && (self.providers.embedding.base_url.trim().is_empty()
                || self.providers.embedding.model.trim().is_empty())
        {
            return Err(MemoryError::Other(
                "providers.embedding base_url/model are required".to_string(),
            ));
        }
        Ok(())
    }

    pub fn db_config(&self) -> DbConfig {
        let key = if self.sqlite.encryption {
            crate::keys::resolve_db_key(
                &self.sqlite.encryption_key_env,
                self.sqlite.encryption_key_file.as_deref(),
            )
            .unwrap_or(None)
        } else {
            None
        };
        DbConfig {
            read_pool_size: self.runtime.read_pool_size,
            sync_queue: self.runtime.sync_queue,
            background_queue: self.runtime.background_queue,
            busy_timeout_ms: self.sqlite.busy_timeout_ms,
            key,
        }
    }

    pub fn views_dir(&self) -> PathBuf {
        self.data_dir.join("views")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.data_dir.join("skills")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.backup
            .dir
            .clone()
            .unwrap_or_else(|| self.data_dir.join("backups"))
    }

    pub fn tombstone_log_path(&self) -> PathBuf {
        self.data_dir.join("tombstones.log")
    }
}

fn apply_env(config: &mut MemoryConfig) -> Result<()> {
    if let Ok(value) = env::var("HARNESS_MEMORY_DATA_DIR") {
        config.data_dir = PathBuf::from(value);
    }
    if let Ok(value) = env::var("HARNESS_MEMORY_READ_POOL") {
        config.runtime.read_pool_size = parse_env("HARNESS_MEMORY_READ_POOL", &value)?;
    }
    if let Ok(value) = env::var("HARNESS_MEMORY_SYNC_QUEUE") {
        config.runtime.sync_queue = parse_env("HARNESS_MEMORY_SYNC_QUEUE", &value)?;
    }
    if let Ok(value) = env::var("HARNESS_MEMORY_BG_QUEUE") {
        config.runtime.background_queue = parse_env("HARNESS_MEMORY_BG_QUEUE", &value)?;
    }
    if let Ok(value) = env::var("HARNESS_MEMORY_BUSY_TIMEOUT_MS") {
        config.sqlite.busy_timeout_ms = parse_env("HARNESS_MEMORY_BUSY_TIMEOUT_MS", &value)?;
    }
    Ok(())
}

fn parse_env<T: std::str::FromStr>(name: &str, value: &str) -> Result<T> {
    value
        .parse::<T>()
        .map_err(|_| MemoryError::Other(format!("invalid {name}={value}")))
}

fn dirs_home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}
