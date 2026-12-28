use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
        Ok(Self {
            root: env_path("BAYOU_HOME", default_root_dir)?,
            global_config_path: env_path("BAYOU_CONFIG", default_config_path)?,
        })
    }

    pub fn with_root(root: impl Into<PathBuf>, global_config_path: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            global_config_path: global_config_path.into(),
        }
    }

    pub fn ensure_root_dirs(&self) -> Result<()> {
        for dir in [
            self.root.clone(),
            self.locks_root(),
            self.bases_root(),
            self.shadows_root(),
            self.checkpoints_root(),
            self.mounts_root(),
        ] {
            fs::create_dir_all(dir)?;
        }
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

    /// Never reused, for the same reason as `workspace_shadow_path`: layer IDs start again when a
    /// repository is removed and added back.
    pub fn sync_shadow_path(&self, repo: &str, layer_id: &str, instance_id: &str) -> PathBuf {
        self.repo_bases_dir(repo)
            .join(format!("{layer_id}-{instance_id}.shadow"))
    }

    pub fn index_path(&self, repo: &str, id: &str) -> PathBuf {
        self.repo_bases_dir(repo).join(format!("index-{id}"))
    }

    /// Never reused, even for a workspace of the same name: a burned volume finishes ejecting in
    /// the background, and is told apart from a new one by its shadow.
    pub fn workspace_shadow_path(&self, repo: &str, ws_id: &str, instance_id: &str) -> PathBuf {
        self.repo_shadows_dir(repo)
            .join(format!("{ws_id}-{instance_id}.shadow"))
    }

    pub fn checkpoint_shadow_path(&self, repo: &str, ckpt_id: &str) -> PathBuf {
        self.repo_checkpoints_dir(repo)
            .join(format!("{ckpt_id}.shadow"))
    }

    /// Replacement writable shadow for a forked parent. Kept with the checkpoints, so it can't
    /// collide with a workspace's own, and never reused either.
    pub fn fork_live_shadow_path(&self, repo: &str, instance_id: &str) -> PathBuf {
        self.repo_checkpoints_dir(repo)
            .join(format!("fork-live-{instance_id}.shadow"))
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
        for dir in [
            self.locks_root(),
            self.repo_bases_dir(repo),
            self.repo_shadows_dir(repo),
            self.repo_checkpoints_dir(repo),
            self.repo_mounts_dir(repo),
        ] {
            fs::create_dir_all(dir)?;
        }
        Ok(())
    }
}

/// Private `0o700` temporary directory under a chosen parent; recursively removed on drop.
pub struct PrivateTempDir(PathBuf);

impl PrivateTempDir {
    pub fn new(parent: &Path, label: &str) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)?;
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".bayou-{label}-{}-{id}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for PrivateTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn env_path(var: &str, default: fn() -> Result<PathBuf>) -> Result<PathBuf> {
    match std::env::var_os(var) {
        // Paths are saved and used again from other folders, so a relative one must not get in.
        Some(v) if !v.is_empty() => Ok(std::path::absolute(v)?),
        _ => default(),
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
    // A name that starts with a dot would look like a path.
    let slug = slug.trim_matches(['.', '-']).to_string();
    if slug.is_empty() {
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

pub(crate) fn home_dir() -> Option<PathBuf> {
    // An empty home from the password database would make state paths relative.
    std::env::home_dir().filter(|home| !home.as_os_str().is_empty())
}

fn default_root_dir() -> Result<PathBuf> {
    // macOS can purge files in Caches under storage pressure, including active shadows.
    home_dir()
        .map(|home| home.join("Library/Application Support/bayou"))
        .ok_or_else(|| BayouError::Config("cannot determine user data directory".to_string()))
}

fn default_config_path() -> Result<PathBuf> {
    home_dir()
        .map(|home| home.join(".config/bayou/config.toml"))
        .ok_or_else(|| BayouError::Config("cannot determine user config directory".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_paths_keep_existing_macos_state_and_config_locations() {
        assert_eq!(
            crate::ui::short_home(&default_root_dir().unwrap()),
            "~/Library/Application Support/bayou"
        );
        assert_eq!(
            crate::ui::short_home(&default_config_path().unwrap()),
            "~/.config/bayou/config.toml"
        );
    }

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
        assert_eq!(sanitize_slug("-.a.-").unwrap(), "a");
    }
}
