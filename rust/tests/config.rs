use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use harness_memory::config::MemoryConfig;
use harness_memory::db::MemoryDb;
use harness_memory::error::MemoryError;

fn temp_file(tag: &str, body: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("harness-config-{}-{}", std::process::id(), tag));
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("memory.toml");
    fs::write(&path, body).unwrap();
    path
}

#[test]
fn test_default_config_is_valid() -> Result<()> {
    let config = MemoryConfig::default();
    config.validate()?;
    assert!(config.runtime.read_pool_size > 0);
    assert!(config.views_dir().ends_with("views"));
    Ok(())
}

#[test]
fn test_load_toml_and_db_config() -> Result<()> {
    let path = temp_file(
        "load",
        "[runtime]\nread_pool_size = 9\nsync_queue = 11\nbackground_queue = 22\n\
         [sqlite]\nbusy_timeout_ms = 1234\n\
         [security]\naudit_read_sample_rate = 1.0\n",
    );
    let config = MemoryConfig::load(Some(&path))?;
    assert_eq!(config.runtime.read_pool_size, 9);
    assert_eq!(config.runtime.sync_queue, 11);
    assert_eq!(config.db_config().busy_timeout_ms, 1_234);
    assert_eq!(config.security.audit_read_sample_rate, 1.0);

    let dir = path.parent().unwrap();
    let _ = fs::remove_dir_all(dir);
    Ok(())
}

#[test]
fn test_invalid_config_is_rejected() -> Result<()> {
    let path = temp_file("invalid", "[runtime]\nread_pool_size = 0\n");
    let result = MemoryConfig::load(Some(&path));
    assert!(matches!(result, Err(MemoryError::Other(_))));
    let _ = fs::remove_dir_all(path.parent().unwrap());
    Ok(())
}

#[test]
fn test_from_config_creates_data_dir() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-config-db-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let config = MemoryConfig {
        data_dir: dir.clone(),
        runtime: harness_memory::config::RuntimeConfig {
            read_pool_size: 1,
            ..Default::default()
        },
        ..Default::default()
    };
    let db = MemoryDb::from_config(&config)?;
    assert!(dir.exists());
    drop(db);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_provider_protocol_kinds() -> Result<()> {
    let mut config = MemoryConfig::default();
    config.providers.llm.base_url = "https://example.invalid".to_string();
    config.providers.llm.model = "model".to_string();
    for kind in ["openai-chat", "openai-responses", "anthropic"] {
        config.providers.llm.kind = kind.to_string();
        config.validate()?;
    }
    config.providers.llm.kind = "unknown".to_string();
    assert!(matches!(config.validate(), Err(MemoryError::Other(_))));

    config.providers.llm.kind = "mock".to_string();
    config.providers.embedding.kind = "openai".to_string();
    config.providers.embedding.base_url = "https://example.invalid".to_string();
    config.providers.embedding.model = "embed".to_string();
    config.validate()?;
    config.providers.embedding.kind = "unknown".to_string();
    assert!(matches!(config.validate(), Err(MemoryError::Other(_))));
    Ok(())
}

#[test]
fn test_sqlcipher_requires_feature_and_key() -> Result<()> {
    let mut config = MemoryConfig::default();
    config.sqlite.encryption = true;
    config.sqlite.encryption_key_env = "HARNESS_CFG_TEST_KEY".to_string();
    std::env::remove_var("HARNESS_CFG_TEST_KEY");

    if cfg!(feature = "sqlcipher") {
        // Encryption on but no key -> rejected.
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("requires a key"), "{err}");
        // With a key -> valid.
        std::env::set_var("HARNESS_CFG_TEST_KEY", "a-test-key");
        config.validate()?;
        assert_eq!(config.db_config().key.as_deref(), Some("a-test-key"));
        std::env::remove_var("HARNESS_CFG_TEST_KEY");
    } else {
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("--features sqlcipher"), "{err}");
    }
    Ok(())
}

#[test]
fn test_encryption_key_from_env_only_when_enabled() -> Result<()> {
    let mut config = MemoryConfig::default();
    std::env::set_var("HARNESS_TEST_DB_KEY", "secret");
    config.sqlite.encryption_key_env = "HARNESS_TEST_DB_KEY".to_string();
    // Disabled encryption never reads the key.
    assert!(config.db_config().key.is_none());
    config.sqlite.encryption = true;
    if cfg!(feature = "sqlcipher") {
        assert_eq!(config.db_config().key.as_deref(), Some("secret"));
    }
    std::env::remove_var("HARNESS_TEST_DB_KEY");
    Ok(())
}
