//! Key resolution: keyfile wins over env, 0600 perms, empty rejected.

use anyhow::Result;
use harness_memory::keys;

#[test]
fn test_keyfile_wins_over_env() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-keys-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let kf = dir.join("db.key");
    std::fs::write(&kf, "file-key\n")?;
    std::env::set_var("HARNESS_TEST_KEY_ENV", "env-key");
    let resolved = keys::resolve_db_key("HARNESS_TEST_KEY_ENV", Some(&kf))?;
    assert_eq!(resolved.as_deref(), Some("file-key"));
    // Without keyfile, env is used.
    let env_only = keys::resolve_db_key("HARNESS_TEST_KEY_ENV", None)?;
    assert_eq!(env_only.as_deref(), Some("env-key"));
    std::env::remove_var("HARNESS_TEST_KEY_ENV");
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_ensure_keyfile_creates_0600() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-keys-gen-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let kf = dir.join("db.key");
    let key = keys::ensure_keyfile(&kf)?;
    assert_eq!(key.len(), 64); // 32 bytes hex
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&kf)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    // Idempotent: second call returns the same key.
    assert_eq!(keys::ensure_keyfile(&kf)?, key);
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn test_empty_keyfile_rejected() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("harness-keys-empty-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let kf = dir.join("db.key");
    std::fs::write(&kf, "   \n")?;
    assert!(keys::resolve_db_key("NOPE", Some(&kf)).is_err());
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
