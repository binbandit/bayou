use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::backend::{AttachSpec, ExpectedBacking};

pub const STATE_VERSION: u32 = 1;
pub const DEFAULT_IMAGE_SIZE: &str = "100g";
pub const DEFAULT_MAX_SYNC_DEPTH: usize = 4;
pub const DEFAULT_SPARE_WORKSPACES: usize = 2;
pub const DEFAULT_MAX_SPARE_WORKSPACES: usize = 4;
pub const DEFAULT_PORT_BASE: u16 = 3000;
pub const DEFAULT_PORT_STRIDE: u16 = 10;

pub fn now_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// An immutable read-only shadow layer stacked on top of a base image (e.g. from `bayou sync`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayerRef {
    pub id: String,
    pub path: PathBuf,
    pub commit_sha: String,
    pub created_at_epoch: u64,
}

/// A base generation for a repository: one `.asif` base image plus zero or more immutable sync shadows.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BaseGeneration {
    pub id: String,
    pub base_image: PathBuf,
    #[serde(default)]
    pub sync_layers: Vec<LayerRef>,
    pub head_commit: String,
    #[serde(default)]
    pub base_tree_oid: Option<String>,
    /// True if the base generation itself was verified clean (no untracked non-ignored files),
    /// allowing freshly spawned workspaces to use O(1) `volume_modtime` untouched checks.
    #[serde(default)]
    pub base_is_clean: bool,
    pub index_path: PathBuf,
    pub logical_size: String,
    pub created_at_epoch: u64,
}

impl BaseGeneration {
    pub fn readonly_shadow_paths(&self) -> Vec<PathBuf> {
        self.sync_layers.iter().map(|l| l.path.clone()).collect()
    }

    pub fn depth(&self) -> usize {
        self.sync_layers.len()
    }
}

fn default_object_format() -> String {
    "sha1".to_string()
}

/// Registered repository tracked by bayou.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoRecord {
    pub name: String,
    pub host_path: PathBuf,
    pub git_objects_dir: PathBuf,
    #[serde(default = "default_object_format")]
    pub object_format: String,
    pub base_branch: String,
    pub remote_name: String,
    pub remote_url: Option<String>,
    #[serde(default)]
    pub remote_push_urls: Vec<String>,
    #[serde(default)]
    pub warm_cmd: Option<String>,
    pub active_generation_id: String,
    #[serde(default)]
    pub generations: Vec<BaseGeneration>,
    #[serde(default)]
    pub next_seq: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spares: Vec<SpareRecord>,
}

/// A volume attached and mounted ahead of time, so `bayou new` only has to rename it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SpareRecord {
    pub mount_point: PathBuf,
    pub device: String,
    pub base_image: PathBuf,
    pub readonly_shadows: Vec<PathBuf>,
    pub shadow_path: PathBuf,
    /// The volume's modification time once it was finished. Any write since then moves it.
    pub sealed_vol_modtime: Option<(i64, i64)>,
    /// False while it is being built or thrown away, so nothing can claim it.
    pub ready: bool,
    pub created_at_epoch: u64,
}

impl SpareRecord {
    pub fn backing(&self) -> ExpectedBacking {
        ExpectedBacking::workspace(self.base_image.clone(), self.shadow_path.clone())
    }

    pub fn attach_spec(&self) -> AttachSpec {
        AttachSpec {
            base_image: self.base_image.clone(),
            readonly_shadows: self.readonly_shadows.clone(),
            writable_shadow: Some(self.shadow_path.clone()),
            mount_point: self.mount_point.clone(),
            read_only: false,
        }
    }

    /// Whether it holds exactly what a new workspace on `generation` starts from.
    pub fn is_built_from(&self, generation: &BaseGeneration) -> bool {
        self.base_image == generation.base_image
            && self.readonly_shadows == generation.readonly_shadow_paths()
    }
}

impl RepoRecord {
    pub fn active_generation(&self) -> Option<&BaseGeneration> {
        self.generations
            .iter()
            .find(|g| g.id == self.active_generation_id)
    }

    pub fn active_generation_mut(&mut self) -> Option<&mut BaseGeneration> {
        let active_id = self.active_generation_id.clone();
        self.generations.iter_mut().find(|g| g.id == active_id)
    }

    pub fn next_id(&mut self, prefix: &str) -> String {
        self.next_seq += 1;
        format!("{prefix}-{}", self.next_seq)
    }
}

fn yes() -> bool {
    true
}

/// An active ephemeral workspace backed by a writable shadow file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceRecord {
    pub id: String,
    pub repo: String,
    /// Globally unique instance identifier distinguishing same-named replacements even across repo re-init.
    #[serde(default)]
    pub instance_id: String,
    /// Optional raw Git branch name checked out inside this isolated workspace (e.g. `feat/login`).
    #[serde(default)]
    pub branch: Option<String>,
    /// Globally unique logical slot used for deterministic port/env allocation across repos.
    pub slot: u32,
    pub mount_point: PathBuf,
    pub device: String,
    pub base_image: PathBuf,
    #[serde(default)]
    pub readonly_shadows: Vec<PathBuf>,
    pub shadow_path: PathBuf,
    /// Write-ahead list of in-flight replacement/checkpoint shadow paths allocated during `fork`
    /// before swapping mounts, so GC can never sweep them if a fork is interrupted mid-flight.
    #[serde(default)]
    pub pending_shadows: Vec<PathBuf>,
    pub generation_id: String,
    pub base_commit: String,
    /// Whether the host repository has a ref that keeps `base_commit` for this workspace. The base's
    /// own commit does not need one. Always true for workspaces from before this was recorded.
    #[serde(default = "yes")]
    pub pinned: bool,
    /// APFS volume modification timestamp `(tv_sec, tv_nsec)` captured immediately after clean
    /// workspace setup, enabling O(1) untouched-volume verification on `burn` and `ls`.
    #[serde(default)]
    pub clean_vol_modtime: Option<(i64, i64)>,
    #[serde(default)]
    pub owner_pid: Option<u32>,
    pub created_at_epoch: u64,
}

impl WorkspaceRecord {
    pub fn key(&self) -> String {
        workspace_key(&self.repo, &self.id)
    }

    pub fn backing(&self) -> ExpectedBacking {
        ExpectedBacking::workspace(self.base_image.clone(), self.shadow_path.clone())
    }

    pub fn attach_spec(&self) -> AttachSpec {
        AttachSpec {
            base_image: self.base_image.clone(),
            readonly_shadows: self.readonly_shadows.clone(),
            writable_shadow: Some(self.shadow_path.clone()),
            mount_point: self.mount_point.clone(),
            read_only: false,
        }
    }
}

pub fn workspace_key(repo: &str, id: &str) -> String {
    format!("{repo}/{id}")
}

/// Persistent state stored atomically under `<bayou_home>/state.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BayouState {
    pub version: u32,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoRecord>,
    #[serde(default)]
    pub workspaces: BTreeMap<String, WorkspaceRecord>,
}

impl Default for BayouState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            repos: BTreeMap::new(),
            workspaces: BTreeMap::new(),
        }
    }
}

/// Deterministic environment variables injected for a workspace slot.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SlotEnv {
    pub slot: u32,
    pub port: u16,
    pub vars: BTreeMap<String, String>,
}

/// Per-repository configuration (from `.bayou.toml` and/or global `~/.config/bayou/config.toml`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RepoConfig {
    pub warm_cmd: Option<String>,
    pub base_branch: Option<String>,
    pub remote: Option<String>,
    pub image_size: Option<String>,
    pub max_sync_depth: Option<usize>,
    pub spare_workspaces: Option<usize>,
    pub port_base: Option<u16>,
    pub port_stride: Option<u16>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub exclude_seed_paths: Vec<String>,
}

/// Global configuration loaded from `~/.config/bayou/config.toml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct GlobalConfig {
    /// Limit on spares across all repositories, which no project's own config can raise.
    pub max_spare_workspaces: Option<usize>,
    #[serde(default)]
    pub defaults: RepoConfig,
    #[serde(default)]
    pub repos: BTreeMap<String, RepoConfig>,
}

/// Resolved effective settings for a repository after merging defaults + `.bayou.toml` + global overrides.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EffectiveRepoConfig {
    pub warm_cmd: Option<String>,
    pub base_branch: Option<String>,
    pub remote: String,
    pub image_size: String,
    pub max_sync_depth: usize,
    /// How many workspaces to prepare in the background, ready for the next `bayou new`.
    pub spare_workspaces: usize,
    /// The limit across all repositories.
    pub max_spare_workspaces: usize,
    pub port_base: u16,
    pub port_stride: u16,
    pub env: BTreeMap<String, String>,
    pub exclude_seed_paths: Vec<String>,
}

/// A few names for the commits and tags that block a burn.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkExamples {
    #[serde(default)]
    pub commits: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl WorkExamples {
    fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.tags.is_empty()
    }
}

/// Git inspection summary of a mounted workspace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceGitStatus {
    pub head_sha: String,
    #[serde(default)]
    pub current_branch: Option<String>,
    pub dirty_files: usize,
    pub untracked_files: usize,
    /// Commits that exist only in this workspace, as far as Git and the host checkout can prove.
    pub commits_ahead_of_base: usize,
    /// Subset of those commits that saving HEAD alone would lose.
    #[serde(default)]
    pub commits_outside_head: usize,
    #[serde(default)]
    pub stash_count: usize,
    /// Tags created or changed here, including annotations on published commits.
    #[serde(default)]
    pub local_tags: usize,
    #[serde(default, skip_serializing_if = "WorkExamples::is_empty")]
    pub examples: WorkExamples,
    /// Initialized submodules inside this workspace that may contain unpublished commits.
    #[serde(default)]
    pub initialized_submodules: usize,
    /// True if a Git rebase (including `--autostash`), merge, cherry-pick, revert, or bisect is
    /// currently in progress inside the workspace.
    #[serde(default)]
    pub in_progress_git_op: bool,
    /// Number of linked worktrees registered under `.git/worktrees/*` inside this workspace.
    #[serde(default)]
    pub linked_worktrees: usize,
}

impl WorkspaceGitStatus {
    pub fn clean(head_sha: String, current_branch: Option<String>) -> Self {
        Self {
            head_sha,
            current_branch,
            dirty_files: 0,
            untracked_files: 0,
            commits_ahead_of_base: 0,
            commits_outside_head: 0,
            stash_count: 0,
            local_tags: 0,
            examples: WorkExamples::default(),
            initialized_submodules: 0,
            in_progress_git_op: false,
            linked_worktrees: 0,
        }
    }

    pub fn has_working_tree_changes(&self) -> bool {
        self.dirty_files > 0 || self.untracked_files > 0
    }

    fn has_common_unsaved(&self) -> bool {
        self.has_working_tree_changes()
            || self.stash_count > 0
            || self.local_tags > 0
            || self.initialized_submodules > 0
            || self.in_progress_git_op
            || self.linked_worktrees > 0
    }

    /// True if saving only HEAD (`burn --save <branch>`) would still lose work.
    pub fn has_work_outside_head(&self) -> bool {
        self.has_common_unsaved() || self.commits_outside_head > 0
    }

    pub fn has_unsaved_work(&self) -> bool {
        self.has_common_unsaved() || self.commits_ahead_of_base > 0
    }

    fn format_reasons(&self, outside_head_only: bool) -> Option<String> {
        let p =
            |n: usize, one: &str, many: &str| format!("{n} {}", if n == 1 { one } else { many });
        let named = |label: String, names: &[String], total: usize| match names {
            [] => label,
            _ if names.len() < total => format!("{label}: {}, ...", names.join(", ")),
            _ => format!("{label}: {}", names.join(", ")),
        };
        let mut parts = Vec::new();
        if self.dirty_files > 0 {
            parts.push(format!("{} modified", self.dirty_files));
        }
        if self.untracked_files > 0 {
            parts.push(format!("{} untracked", self.untracked_files));
        }
        if !outside_head_only && self.commits_ahead_of_base > 0 {
            let label = p(
                self.commits_ahead_of_base,
                "unpushed commit",
                "unpushed commits",
            );
            parts.push(named(
                label,
                &self.examples.commits,
                self.commits_ahead_of_base,
            ));
        }
        if self.stash_count > 0 {
            parts.push(p(self.stash_count, "stash", "stashes"));
        }
        if outside_head_only && self.commits_outside_head > 0 {
            parts.push(format!(
                "{} on other refs outside HEAD",
                p(self.commits_outside_head, "commit", "commits")
            ));
        }
        if self.local_tags > 0 {
            let label = p(self.local_tags, "local tag", "local tags");
            parts.push(named(label, &self.examples.tags, self.local_tags));
        }
        if self.initialized_submodules > 0 {
            parts.push(p(
                self.initialized_submodules,
                "initialized submodule",
                "initialized submodules",
            ));
        }
        if self.in_progress_git_op {
            parts.push("in-progress git operation".to_string());
        }
        if self.linked_worktrees > 0 {
            parts.push(p(
                self.linked_worktrees,
                "linked git worktree",
                "linked git worktrees",
            ));
        }
        (!parts.is_empty()).then(|| parts.join(", "))
    }

    pub fn work_outside_head_reason(&self) -> Option<String> {
        self.format_reasons(true)
    }

    pub fn unsaved_reason(&self) -> Option<String> {
        self.format_reasons(false)
    }

    pub fn actionable_hint(&self, ws_key: &str) -> String {
        let prefix = if self.in_progress_git_op {
            "finish or abort the in-progress git rebase/merge first"
        } else if self.linked_worktrees > 0 {
            "remove linked git worktree(s) first"
        } else if self.has_working_tree_changes() {
            "commit or stash your edits first"
        } else if self.stash_count > 0 {
            "apply or drop your stash(es) first"
        } else if self.initialized_submodules > 0 {
            "push or clean initialized submodule(s) first"
        } else if self.local_tags > 0 {
            "push the tag(s) with `git push <remote> <tag>` and run `git fetch --tags <remote>` in the host repo, or delete them with `git tag -d`"
        } else if self.commits_outside_head > 0 {
            "push or save the commits on other refs first"
        } else {
            return format!(
                "run `bayou push {ws_key}` to push, `bayou burn {ws_key} --save <branch>` to keep locally, or `--force` to discard"
            );
        };
        format!("{prefix}, or pass `bayou burn {ws_key} --force` to discard")
    }
}
