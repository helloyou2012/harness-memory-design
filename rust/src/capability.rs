//! Startup capability probes: SQLite version, FTS5, load_extension, SQLCipher,
//! and an optional sqlite-vec shared library.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension};

use crate::error::Result;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capabilities {
    pub sqlite_version: String,
    pub fts5: bool,
    pub load_extension: bool,
    pub sqlite_vec: bool,
    pub cipher_version: Option<String>,
}

pub fn probe(conn: &Connection, vec_extension: Option<&Path>) -> Result<Capabilities> {
    let sqlite_version: String = conn.query_row("SELECT sqlite_version()", [], |row| row.get(0))?;
    let fts5 = compile_option(conn, "ENABLE_FTS5")?;
    let load_extension = compile_option(conn, "ENABLE_LOAD_EXTENSION")?;
    let cipher_version: Option<String> = conn
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .optional()
        .ok()
        .flatten();

    let sqlite_vec = match (load_extension, vec_extension) {
        (true, Some(path)) => {
            // SAFETY: the extension path comes from explicit configuration;
            // loading a native library executes its code in-process.
            if unsafe { conn.load_extension_enable() }.is_err() {
                false
            } else {
                let loaded = unsafe { conn.load_extension(path, None) }.is_ok();
                let _ = conn.load_extension_disable();
                loaded
            }
        }
        _ => false,
    };

    Ok(Capabilities {
        sqlite_version,
        fts5,
        load_extension,
        sqlite_vec,
        cipher_version,
    })
}

fn compile_option(conn: &Connection, name: &str) -> Result<bool> {
    let used: i64 = conn.query_row("SELECT sqlite_compileoption_used(?1)", [name], |row| {
        row.get(0)
    })?;
    Ok(used != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_sqlite_and_fts5() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        let caps = probe(&conn, None)?;
        assert!(!caps.sqlite_version.is_empty());
        assert!(caps.fts5);
        assert!(!caps.sqlite_vec);
        Ok(())
    }
}
