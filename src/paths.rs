use std::path::{Path, PathBuf};

use crate::error::{BayouError, Result};

/// Canonical filesystem layout for bayou state, base images, shadow deltas, and mounts.
#[derive(Debug, Clone)]
pub struct BayouPaths {
    pub root: PathBuf,
    pub global_config_path: PathBuf,
}

impl BayouPaths {
    /// Resolve paths from environment (`BAYOU_HOME`, `BAYOU_CONFIG`) or platform defaults.
    pub fn resolve() -> Result<Self> {
        let root = match std::env::var_os("BAYOU_HOME") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => default_root_dir()?,
        };
        let global_config_path = match std::env::var_os("BAYOU_CONFIG") {
            Some(v) if !v.is_empty() => PathBuf::from(v),
            _ => default_config_path()?,
        };
        Ok(Self {
            root,
            global_config_path,
        })
    }

    pub fn with_root(root: impl Into<PathBuf>, global_config_path: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            global_config_path: global_config_path.into(),
        }
    }

    pub fn ensure_root_dirs(&self) -> Result<()> {
        std::fs::create_dir_all(&self.root)?;
        std::fs::create_dir_all(self.locks_root())?;
        std::fs::create_dir_all(self.bases_root())?;
        std::fs::create_dir_all(self.shadows_root())?;
        std::fs::create_dir_all(self.checkpoints_root())?;
        std::fs::create_dir_all(self.mounts_root())?;
        Ok(())
    }

    pub fn state_file(&self) -> PathBuf {
        self.root.join("state.json")
    }

    pub fn state_lock_file(&self) -> PathBuf {
        self.root.join("state.lock")
    }

    pub fn locks_root(&self) -> PathBuf {
        self.root.join("locks")
    }

    pub fn repo_lock_file(&self, repo: &str) -> PathBuf {
        self.locks_root().join(format!("{repo}.lock"))
    }

    pub fn bases_root(&self) -> PathBuf {
        self.root.join("bases")
    }

    pub fn shadows_root(&self) -> PathBuf {
        self.root.join("shadows")
    }

    pub fn checkpoints_root(&self) -> PathBuf {
        self.root.join("checkpoints")
    }

    pub fn mounts_root(&self) -> PathBuf {
        self.root.join("mnt")
    }

    pub fn repo_bases_dir(&self, repo: &str) -> PathBuf {
        self.bases_root().join(repo)
    }

    pub fn repo_shadows_dir(&self, repo: &str) -> PathBuf {
        self.shadows_root().join(repo)
    }

    pub fn repo_checkpoints_dir(&self, repo: &str) -> PathBuf {
        self.checkpoints_root().join(repo)
    }

    pub fn repo_mounts_dir(&self, repo: &str) -> PathBuf {
        self.mounts_root().join(repo)
    }

    pub fn base_image_path(&self, repo: &str, gen_id: &str) -> PathBuf {
        self.repo_bases_dir(repo).join(format!("{gen_id}.asif"))
    }

    pub fn sync_shadow_path(&self, repo: &str, layer_id: &str) -> PathBuf {
        self.repo_bases_dir(repo).join(format!("{layer_id}.shadow"))
    }

    pub fn index_path(&self, repo: &str, id: &str) -> PathBuf {
        self.repo_bases_dir(repo).join(format!("index-{id}"))
    }

    pub fn workspace_shadow_path(&self, repo: &str, ws_id: &str) -> PathBuf {
        self.repo_shadows_dir(repo).join(format!("{ws_id}.shadow"))
    }

    pub fn checkpoint_shadow_path(&self, repo: &str, ckpt_id: &str) -> PathBuf {
        self.repo_checkpoints_dir(repo)
            .join(format!("{ckpt_id}.shadow"))
    }

    /// Replacement writable shadow for a forked parent, kept in the monotonic checkpoint namespace
    /// so it can never collide with user-named workspace shadow files.
    pub fn fork_live_shadow_path(&self, repo: &str, rev_id: &str) -> PathBuf {
        self.repo_checkpoints_dir(repo)
            .join(format!("{rev_id}.shadow"))
    }

    /// Unique mountpoint per workspace (readable in prompts/editors and immune to slot-reuse aliasing).
    pub fn workspace_mount_point(&self, repo: &str, ws_id: &str) -> PathBuf {
        self.repo_mounts_dir(repo).join(ws_id)
    }

    /// Dedicated temporary mountpoint for seeding/syncing base images.
    pub fn seed_mount_point(&self, repo: &str, tag: &str) -> PathBuf {
        self.repo_mounts_dir(repo).join(format!(".{tag}"))
    }

    pub fn ensure_repo_dirs(&self, repo: &str) -> Result<()> {
        std::fs::create_dir_all(self.locks_root())?;
        std::fs::create_dir_all(self.repo_bases_dir(repo))?;
        std::fs::create_dir_all(self.repo_shadows_dir(repo))?;
        std::fs::create_dir_all(self.repo_checkpoints_dir(repo))?;
        std::fs::create_dir_all(self.repo_mounts_dir(repo))?;
        Ok(())
    }
}

/// Sanitize a repo or workspace name into a lowercase filesystem-safe slug (`[a-z0-9._-]`).
/// Lowercasing prevents case-insensitive APFS path aliasing between distinct state keys.
pub fn sanitize_slug(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BayouError::InvalidInput("name cannot be empty".to_string()));
    }
    let slug: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else if c == '-' || c == '_' || c == '.' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('.').trim_matches('-').to_string();
    if slug.is_empty() || slug == "." || slug == ".." {
        return Err(BayouError::InvalidInput(format!(
            "invalid name '{raw}': must contain alphanumeric characters"
        )));
    }
    Ok(slug)
}

/// Derive a default repo name from a directory path.
pub fn default_repo_name(repo_path: &Path) -> Result<String> {
    let name = repo_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            BayouError::InvalidInput(format!(
                "cannot derive repository name from '{}'",
                repo_path.display()
            ))
        })?;
    sanitize_slug(name)
}

fn default_root_dir() -> Result<PathBuf> {
    // Use Application Support (~/Library/Application Support/bayou on macOS) instead of Caches
    // so macOS never auto-purges active workspace shadow files under storage pressure.
    // Time Machine snapshots are disabled via `tmutil addexclusion`.
    dirs::data_local_dir()
        .map(|d| d.join("bayou"))
        .ok_or_else(|| BayouError::Config("cannot determine user data directory".to_string()))
}

fn default_config_path() -> Result<PathBuf> {
    if let Some(home) = dirs::home_dir() {
        return Ok(home.join(".config").join("bayou").join("config.toml"));
    }
    dirs::config_dir()
        .map(|d| d.join("bayou").join("config.toml"))
        .ok_or_else(|| BayouError::Config("cannot determine user config directory".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_slug_normalizes_and_lowercases_names() {
        assert_eq!(sanitize_slug("feat/Login-Fix").unwrap(), "feat-login-fix");
        assert_eq!(sanitize_slug("My_Repo.V2").unwrap(), "my_repo.v2");
        assert_eq!(
            sanitize_slug("Sample").unwrap(),
            sanitize_slug("sample").unwrap()
        );
        assert!(sanitize_slug("   ").is_err());
        assert!(sanitize_slug("..").is_err());
    }
}
