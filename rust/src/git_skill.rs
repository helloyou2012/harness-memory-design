//! Git operations for the Skill directory.
//!
//! Uses the system `git` binary (no libgit2 build dependency). All user values
//! are passed as separate process arguments, never through a shell.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{MemoryError, Result};
use crate::util::sha256_hex;

#[derive(Debug, Clone)]
pub struct GitSkillRepo {
    root: PathBuf,
}

impl GitSkillRepo {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn ensure_repo(&self) -> Result<()> {
        if self.root.join(".git").exists() {
            return Ok(());
        }
        fs::create_dir_all(&self.root)?;
        run_git(&self.root, &["init"])?;
        run_git(
            &self.root,
            &["config", "user.email", "harness@example.invalid"],
        )?;
        run_git(&self.root, &["config", "user.name", "Harness Memory"])?;
        Ok(())
    }

    pub fn head_sha(&self) -> Result<String> {
        Ok(run_git(&self.root, &["rev-parse", "HEAD"])?
            .trim()
            .to_string())
    }

    pub fn commit_all(&self, message: &str) -> Result<String> {
        self.ensure_repo()?;
        run_git(&self.root, &["add", "-A"])?;
        let status = run_git(&self.root, &["status", "--porcelain"])?;
        if !status.trim().is_empty() {
            run_git(&self.root, &["commit", "-m", message])?;
        }
        self.head_sha()
    }

    pub fn show(&self, commit: &str, path: &str) -> Result<String> {
        validate_commit(commit)?;
        validate_path(path)?;
        let object = format!("{commit}:{path}");
        run_git(&self.root, &["show", &object])
    }

    pub fn digest_at(&self, commit: &str, path: &str) -> Result<String> {
        Ok(sha256_hex(self.show(commit, path)?.as_bytes()))
    }

    pub fn checkout(&self, commit: &str) -> Result<()> {
        validate_commit(commit)?;
        run_git(&self.root, &["checkout", "--detach", commit])?;
        Ok(())
    }
}

fn run_git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|err| MemoryError::Other(format!("git spawn failed: {err}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MemoryError::Other(format!(
            "git {} failed: {}",
            args.join(" "),
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn validate_commit(commit: &str) -> Result<()> {
    if commit == "HEAD" {
        return Ok(());
    }
    let valid =
        commit.len() >= 7 && commit.len() <= 64 && commit.chars().all(|ch| ch.is_ascii_hexdigit());
    if !valid {
        return Err(MemoryError::InvalidIntent(format!(
            "invalid commit id: {commit}"
        )));
    }
    Ok(())
}

fn validate_path(path: &str) -> Result<()> {
    let candidate = Path::new(path);
    if candidate.is_absolute()
        || path.is_empty()
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == ".." || part == ".")
    {
        return Err(MemoryError::InvalidIntent(format!(
            "invalid skill path: {path}"
        )));
    }
    Ok(())
}
