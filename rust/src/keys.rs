//! DB encryption key resolution (P0-3).
//!
//! Order: an explicit keyfile (0600) wins, then the configured env var. For
//! production the keyfile should itself be protected by the OS keychain /
//! a secrets manager; this module never logs the key and creates keyfiles with
//! owner-only permissions.

use std::path::Path;

use crate::error::{MemoryError, Result};

/// Resolve the SQLCipher key. Returns None when neither source is set (the
/// caller decides whether encryption is required).
pub fn resolve_db_key(env_var: &str, keyfile: Option<&Path>) -> Result<Option<String>> {
    if let Some(path) = keyfile {
        if path.exists() {
            let key = std::fs::read_to_string(path)
                .map_err(|e| MemoryError::Other(format!("read keyfile {}: {e}", path.display())))?;
            let key = key.trim().to_string();
            if key.is_empty() {
                return Err(MemoryError::Other(format!(
                    "keyfile {} is empty",
                    path.display()
                )));
            }
            return Ok(Some(key));
        }
    }
    Ok(std::env::var(env_var).ok().filter(|k| !k.is_empty()))
}

/// Create a keyfile with a fresh random key if it does not exist. Owner-only
/// permissions (0600) on Unix. Returns the key.
pub fn ensure_keyfile(path: &Path) -> Result<String> {
    if path.exists() {
        return resolve_db_key("", Some(path))?
            .ok_or_else(|| MemoryError::Other("keyfile empty".to_string()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let key = random_key();
    std::fs::write(path, &key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(key)
}

/// 32 random bytes hex-encoded. Uses a CSPRNG via getrandom (already a
/// transitive dependency); falls back to a time/addr-mixed hash only if the
/// OS RNG is unavailable (which should not happen in practice).
fn random_key() -> String {
    let mut buf = [0u8; 32];
    if getrandom_fill(&mut buf).is_err() {
        // Degraded fallback; still better than a fixed key.
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let hash = crate::util::sha256_hex(format!("{seed}-{:p}", &buf).as_bytes());
        return hash;
    }
    hex::encode(buf)
}

fn getrandom_fill(buf: &mut [u8]) -> std::result::Result<(), ()> {
    // getrandom is a transitive dep; call it via the syscall-backed crate.
    getrandom::fill(buf).map_err(|_| ())
}
