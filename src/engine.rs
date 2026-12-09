use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

use crate::backend::{AttachSpec, ExpectedBacking, MountStatus, StorageBackend};
use crate::config;
use crate::error::{BayouError, Result};
use crate::git;
use crate::model::{
    BaseGeneration, BayouState, LayerRef, RepoRecord, SlotEnv, WorkspaceGitStatus, WorkspaceRecord,
    now_epoch, workspace_key,
};
use crate::paths::{BayouPaths, default_repo_name, sanitize_slug};
use crate::state::StateStore;

pub struct BayouEngine<B: StorageBackend> {
    pub paths: BayouPaths,
    pub backend: B,
}

#[derive(Debug, Clone)]
pub struct InitOptions {
    pub repo_path: PathBuf,
    pub name: Option<String>,
    pub size: Option<String>,
    pub warm_cmd: Option<String>,
    pub remote: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InitResult {
    pub repo: RepoRecord,
    pub base_bytes: u64,
    pub warm_cmd_ran: bool,
}

#[derive(Debug, Clone)]
pub struct CreateWorkspaceOptions {
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub git_ref: Option<String>,
    pub owner_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateWorkspaceResult {
    pub workspace: WorkspaceRecord,
    pub env: SlotEnv,
}

#[derive(Debug, Clone)]
pub struct SyncOptions {
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub no_compact: bool,
    pub force_warm: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncResult {
    pub repo: String,
    pub branch: String,
    pub prev_commit: String,
    pub new_commit: String,
    pub updated: bool,
    pub compacted: bool,
    pub sync_depth: usize,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct ForkOptions {
    pub source: Option<String>,
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub new_name: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BurnOptions {
    pub target: Option<String>,
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub force: bool,
    pub save_branch: Option<String>,
    /// When set (e.g. by `bayou run` / `bayou burn --all`), refuse to burn if the workspace name
    /// has since been replaced by a newer workspace with a different `instance_id`.
    pub expected_instance_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BurnResult {
    pub workspace_key: String,
    pub repo: String,
    pub host_path: PathBuf,
    pub mount_point: PathBuf,
    pub saved_branch: Option<String>,
    pub saved_commit: Option<String>,
    pub reclaimed_bytes: u64,
    pub reaped_files: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct BurnAllResult {
    pub burned: Vec<BurnResult>,
    pub skipped: Vec<SkippedBurn>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkippedBurn {
    pub workspace_key: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PushOptions {
    pub target: Option<String>,
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub branch: Option<String>,
    pub force_with_lease: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PushResult {
    pub workspace_key: String,
    pub remote: String,
    pub branch: String,
    pub commit_sha: String,
    pub pr_hint: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunOptions {
    pub repo: Option<String>,
    pub cwd: PathBuf,
    pub name: Option<String>,
    pub git_ref: Option<String>,
    pub command: Vec<String>,
    pub force_burn: bool,
    /// When true (e.g. `--json`), redirect child stdout to stderr so stdout stays valid JSON.
    pub redirect_child_stdout_to_stderr: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub workspace_key: String,
    pub mount_point: PathBuf,
    pub exit_code: i32,
    pub burned: bool,
    pub kept_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceView {
    pub key: String,
    pub id: String,
    pub repo: String,
    pub branch: Option<String>,
    pub slot: u32,
    pub port: u16,
    pub mount_point: PathBuf,
    pub device: String,
    pub mounted: bool,
    pub shadow_bytes: u64,
    pub base_commit: String,
    pub age_secs: u64,
    pub git_status: Option<WorkspaceGitStatus>,
    pub git_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepoView {
    pub name: String,
    pub host_path: PathBuf,
    pub base_branch: String,
    pub head_commit: String,
    pub active_generation: String,
    pub sync_depth: usize,
    pub base_bytes: u64,
    pub active_workspaces: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcResult {
    pub dry_run: bool,
    pub stale_workspaces_removed: Vec<String>,
    pub unmounted_workspaces_preserved: Vec<String>,
    pub old_generations_removed: usize,
    pub orphan_files_removed: Vec<PathBuf>,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoveRepoResult {
    pub repo: String,
    pub burned_workspaces: usize,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct DoctorReport {
    pub platform_ok: bool,
    pub platform_detail: String,
    pub bayou_home: PathBuf,
    pub config_path: PathBuf,
    pub config_exists: bool,
    pub repo_count: usize,
    pub workspace_count: usize,
    pub unmounted_workspaces: Vec<String>,
    pub orphan_files: usize,
    pub total_disk_bytes: u64,
}

impl<B: StorageBackend> BayouEngine<B> {
    pub fn new(paths: BayouPaths, backend: B) -> Self {
        Self { paths, backend }
    }

    pub fn store(&self) -> StateStore {
        StateStore::new(self.paths.clone())
    }

    pub fn init_repo(&self, opts: InitOptions) -> Result<InitResult> {
        self.backend.check_support()?;
        self.paths.ensure_root_dirs()?;
        self.backend.exclude_from_backups(&self.paths.root);

        // 1. Discover repo root, reject initialized submodules, and resolve effective config
        // BEFORE inspecting remotes so a TOML-configured remote (e.g. `upstream`) gets its real URL.
        let host_root = git::find_repo_root(&opts.repo_path)?;
        git::check_no_initialized_submodules(&host_root)?;

        let repo_name = match opts.name {
            Some(ref raw) => sanitize_slug(raw)?,
            None => default_repo_name(&host_root)?,
        };

        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &repo_name,
            &host_root,
        )?;
        let remote_name = opts
            .remote
            .clone()
            .unwrap_or_else(|| effective.remote.clone());
        let host_info = git::inspect_host_repo(&host_root, &remote_name)?;

        let logical_size = opts.size.unwrap_or_else(|| effective.image_size.clone());
        let persisted_warm_cmd = opts.warm_cmd.clone();
        let warm_cmd = opts.warm_cmd.or(effective.warm_cmd.clone());
        let base_branch = effective
            .base_branch
            .clone()
            .unwrap_or_else(|| host_info.default_branch.clone());

        // 2. Hold only a per-repo lock during slow image creation + seeding + warm_cmd so unrelated
        // repos and `bayou ls` never stall. Verify uniqueness before touching disk.
        let _repo_lock = self.store().lock_repo(&repo_name)?;
        {
            let state = self.store().load_readonly()?;
            if repo_exists_case_insensitive(&state, &repo_name) {
                return Err(BayouError::RepoAlreadyExists(repo_name));
            }
        }

        self.paths.ensure_repo_dirs(&repo_name)?;

        let gen_id = "gen-1".to_string();
        let base_image = self.paths.base_image_path(&repo_name, &gen_id);
        let index_path = self.paths.index_path(&repo_name, &gen_id);
        let seed_mount = self.paths.seed_mount_point(&repo_name, "init");

        // Never overwrite or clean up a pre-existing base image on a collision.
        if base_image.exists() {
            return Err(BayouError::RepoAlreadyExists(repo_name));
        }

        let seed_backing = ExpectedBacking::base_only(base_image.clone());
        let mut attached_seed = false;
        let mut created_base = false;
        let mut created_index = false;

        let setup_res = (|| -> Result<(bool, git::BaseIndexMetadata)> {
            let host_tracked_clean = git::host_tracked_tree_is_clean(&host_info);
            let host_exclude = host_info.common_dir.join("info/exclude");

            self.backend.create_blank_image(
                &base_image,
                &logical_size,
                &format!("bayou-{repo_name}"),
            )?;
            created_base = true;

            let vol = self.backend.attach(&AttachSpec {
                base_image: base_image.clone(),
                readonly_shadows: Vec::new(),
                writable_shadow: None,
                mount_point: seed_mount.clone(),
                read_only: false,
            })?;
            attached_seed = true;

            self.backend.seed_directory(
                &host_info.root,
                &vol.mount_point,
                &effective.exclude_seed_paths,
            )?;

            // Reset tracked files to pristine HEAD and materialize canonical base index after warm_cmd
            // so warm deps/caches stay intact while tracked files always match HEAD.
            let mut ran_warm = false;
            if let Some(ref cmd) = warm_cmd {
                run_shell_command(cmd, &vol.mount_point)?;
                ran_warm = true;
            }

            let base_meta = git::materialize_base_index(
                &host_info.objects_dir,
                &host_info.object_format,
                Some(&host_exclude),
                &host_info.index_path,
                &vol.mount_point,
                &host_info.head_sha,
                &index_path,
                host_tracked_clean && !ran_warm,
            )?;
            created_index = true;

            self.backend
                .detach(&seed_backing, &vol.mount_point, true, true)?;
            attached_seed = false;
            Ok((ran_warm, base_meta))
        })();

        let (warm_cmd_ran, base_meta) = match setup_res {
            Ok(res) => res,
            Err(err) => {
                if attached_seed {
                    let _ = self.backend.detach(&seed_backing, &seed_mount, true, true);
                }
                if created_base {
                    let _ = fs::remove_file(&base_image);
                }
                if created_index {
                    let _ = fs::remove_file(&index_path);
                }
                return Err(err);
            }
        };

        // Pin HEAD in the host repo so `git gc` cannot prune objects needed by alternates.
        git::pin_host_commit(
            &host_info.root,
            &format!("{repo_name}/{gen_id}"),
            &host_info.head_sha,
        )?;

        let mut guard = self.store().lock()?;
        if repo_exists_case_insensitive(&guard.state, &repo_name) {
            let _ = fs::remove_file(&base_image);
            let _ = fs::remove_file(&index_path);
            return Err(BayouError::RepoAlreadyExists(repo_name));
        }

        let now = now_epoch();
        let generation = BaseGeneration {
            id: gen_id.clone(),
            base_image: base_image.clone(),
            sync_layers: Vec::new(),
            head_commit: host_info.head_sha,
            base_tree_oid: base_meta.tree_oid,
            base_is_clean: base_meta.is_clean,
            index_path,
            logical_size,
            created_at_epoch: now,
        };
        let repo = RepoRecord {
            name: repo_name.clone(),
            host_path: host_info.root,
            git_objects_dir: host_info.objects_dir,
            object_format: host_info.object_format,
            base_branch,
            remote_name,
            remote_url: host_info.remote_url,
            remote_push_urls: host_info.remote_push_urls,
            warm_cmd: persisted_warm_cmd,
            active_generation_id: gen_id,
            generations: vec![generation],
            next_seq: 1,
        };
        let base_bytes = self.backend.physical_bytes(&base_image);
        guard.state.repos.insert(repo_name, repo.clone());
        guard.commit()?;

        Ok(InitResult {
            repo,
            base_bytes,
            warm_cmd_ran,
        })
    }

    pub fn create_workspace(&self, opts: CreateWorkspaceOptions) -> Result<CreateWorkspaceResult> {
        self.backend.check_support()?;
        let mut guard = self.store().lock()?;
        let repo_name = resolve_repo_name(&guard.state, opts.repo.as_deref(), &opts.cwd)?;
        let repo_snapshot = guard
            .state
            .repos
            .get(&repo_name)
            .cloned()
            .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;
        let active_gen = repo_snapshot.active_generation().cloned().ok_or_else(|| {
            BayouError::State(format!(
                "repository '{repo_name}' has no active base generation"
            ))
        })?;

        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &repo_name,
            &repo_snapshot.host_path,
        )?;

        let target_commit = match opts.git_ref {
            Some(ref r) => git::resolve_ref(&repo_snapshot.host_path, r)?,
            None => active_gen.head_commit.clone(),
        };

        // Preserve raw branch name (e.g. `feat/login`) if the user named the workspace with a
        // valid Git branch name, while using a lowercase slug for filesystem paths.
        let (ws_id, branch_name) = match opts.name {
            Some(ref raw) => {
                let slug = sanitize_slug(raw)?;
                let branch = git::is_valid_branch_name(&repo_snapshot.host_path, raw.trim())
                    .then(|| raw.trim().to_string());
                (slug, branch)
            }
            None => {
                let id = loop {
                    let candidate = guard.state.repos.get_mut(&repo_name).unwrap().next_id("ws");
                    if !workspace_exists_case_insensitive(&guard.state, &repo_name, &candidate) {
                        break candidate;
                    }
                };
                (id, None)
            }
        };

        let key = workspace_key(&repo_name, &ws_id);
        if workspace_exists_case_insensitive(&guard.state, &repo_name, &ws_id) {
            return Err(BayouError::WorkspaceAlreadyExists(key));
        }

        let slot = StateStore::allocate_slot(&guard.state, &repo_name);
        self.paths.ensure_repo_dirs(&repo_name)?;
        let mount_point = self.paths.workspace_mount_point(&repo_name, &ws_id);
        let shadow_path = self.paths.workspace_shadow_path(&repo_name, &ws_id);
        let readonly_shadows = active_gen.readonly_shadow_paths();

        if shadow_path.exists() {
            return Err(BayouError::WorkspaceAlreadyExists(key));
        }

        let pin_suffix = format!("{repo_name}/ws-{ws_id}");
        let attach_spec = AttachSpec {
            base_image: active_gen.base_image.clone(),
            readonly_shadows: readonly_shadows.clone(),
            writable_shadow: Some(shadow_path.clone()),
            mount_point: mount_point.clone(),
            read_only: false,
        };
        // Overlap host Git config lookup & commit pinning with `diskutil image attach`.
        let (attach_res, (user_name, user_email), pin_res) = std::thread::scope(|scope| {
            let host_handle = scope.spawn(|| {
                let identity = git::read_host_user_identity(&repo_snapshot.host_path);
                let pin =
                    git::pin_host_commit(&repo_snapshot.host_path, &pin_suffix, &target_commit);
                (identity, pin)
            });
            let attach_res = self.backend.attach(&attach_spec);
            let (identity, pin_res) = host_handle.join().unwrap();
            (attach_res, identity, pin_res)
        });

        let vol = match attach_res {
            Ok(v) => v,
            Err(err) => {
                if pin_res.is_ok() {
                    git::unpin_host_ref(&repo_snapshot.host_path, &pin_suffix);
                }
                return Err(err);
            }
        };

        let ws_backing =
            ExpectedBacking::workspace(active_gen.base_image.clone(), shadow_path.clone());
        if let Err(err) = pin_res {
            let _ = self
                .backend
                .detach(&ws_backing, &vol.mount_point, true, true);
            let _ = fs::remove_file(&shadow_path);
            return Err(err);
        }

        let host_exclude = repo_snapshot
            .git_objects_dir
            .parent()
            .map(|common| common.join("info/exclude"));

        if let Err(err) = git::setup_workspace_git(
            &vol.mount_point,
            &repo_snapshot.git_objects_dir,
            &repo_snapshot.object_format,
            host_exclude.as_deref(),
            &active_gen.index_path,
            &active_gen.head_commit,
            &target_commit,
            branch_name.as_deref(),
            &repo_snapshot.remote_name,
            repo_snapshot.remote_url.as_deref(),
            &repo_snapshot.remote_push_urls,
            user_name.as_deref(),
            user_email.as_deref(),
        ) {
            git::unpin_host_ref(&repo_snapshot.host_path, &pin_suffix);
            let _ = self
                .backend
                .detach(&ws_backing, &vol.mount_point, true, true);
            let _ = fs::remove_file(&shadow_path);
            return Err(err);
        }

        // Only record `clean_vol_modtime` when the base image itself was verified clean and
        // `target_commit == head_commit`, guaranteeing untouched volumes have zero unsaved work.
        let clean_vol_modtime =
            if active_gen.base_is_clean && target_commit == active_gen.head_commit {
                self.backend.volume_modtime(&vol.mount_point)
            } else {
                None
            };

        let env = config::build_slot_env(&effective, &repo_name, &ws_id, slot, &vol.mount_point);
        let instance_id = generate_instance_id();
        let workspace = WorkspaceRecord {
            id: ws_id,
            repo: repo_name,
            instance_id,
            branch: branch_name,
            slot,
            mount_point: vol.mount_point,
            device: vol.device,
            base_image: active_gen.base_image,
            readonly_shadows,
            shadow_path,
            pending_shadows: Vec::new(),
            generation_id: active_gen.id,
            base_commit: target_commit,
            clean_vol_modtime,
            owner_pid: opts.owner_pid,
            created_at_epoch: now_epoch(),
        };

        guard.state.workspaces.insert(key, workspace.clone());
        guard.commit()?;

        Ok(CreateWorkspaceResult { workspace, env })
    }

    /// Re-attach an unmounted workspace (for example after a reboot) without losing its shadow delta.
    pub fn resume_workspace(
        &self,
        target: Option<&str>,
        repo_filter: Option<&str>,
        cwd: &Path,
    ) -> Result<CreateWorkspaceResult> {
        self.backend.check_support()?;
        let mut guard = self.store().lock()?;
        let key = resolve_workspace_key(&guard.state, target, repo_filter, cwd)?;
        let ws = guard
            .state
            .workspaces
            .get(&key)
            .cloned()
            .ok_or_else(|| BayouError::WorkspaceNotFound(key.clone()))?;
        let repo = guard
            .state
            .repos
            .get(&ws.repo)
            .cloned()
            .ok_or_else(|| BayouError::RepoNotFound(ws.repo.clone()))?;
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &ws.repo,
            &repo.host_path,
        )?;

        let mut updated = ws;
        let expected =
            ExpectedBacking::workspace(updated.base_image.clone(), updated.shadow_path.clone());
        match self.backend.mount_status(&updated.mount_point, &expected)? {
            MountStatus::MountedExpected => {}
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "cannot resume workspace '{key}': mount point '{}' is currently occupied by a different volume",
                    updated.mount_point.display()
                )));
            }
            MountStatus::NotMounted => {
                if !updated.base_image.exists() {
                    return Err(BayouError::State(format!(
                        "base image '{}' for workspace '{key}' is missing",
                        updated.base_image.display()
                    )));
                }
                if !updated.shadow_path.exists() {
                    return Err(BayouError::State(format!(
                        "shadow file '{}' for workspace '{key}' is missing",
                        updated.shadow_path.display()
                    )));
                }
                let vol = self.backend.attach(&AttachSpec {
                    base_image: updated.base_image.clone(),
                    readonly_shadows: updated.readonly_shadows.clone(),
                    writable_shadow: Some(updated.shadow_path.clone()),
                    mount_point: updated.mount_point.clone(),
                    read_only: false,
                })?;
                updated.device = vol.device.clone();
                if let Some(ws_mut) = guard.state.workspaces.get_mut(&key) {
                    ws_mut.device = vol.device;
                }
                guard.commit()?;
            }
        }

        let env = config::build_slot_env(
            &effective,
            &updated.repo,
            &updated.id,
            updated.slot,
            &updated.mount_point,
        );
        Ok(CreateWorkspaceResult {
            workspace: updated,
            env,
        })
    }

    pub fn sync_repo(&self, opts: SyncOptions) -> Result<SyncResult> {
        self.backend.check_support()?;

        // Step 1: Identify target repo under a fast read, then acquire per-repo sync lock so
        // slow fetches, warm hooks, and compactions NEVER block other repos or `bayou ls`/`new`.
        let repo_name = {
            let state = self.store().load_readonly()?;
            resolve_repo_name(&state, opts.repo.as_deref(), &opts.cwd)?
        };
        let _repo_lock = self.store().lock_repo(&repo_name)?;

        let (repo_snapshot, active_gen, layer_id, compact_gen_id) = {
            let mut guard = self.store().lock()?;
            let repo = guard
                .state
                .repos
                .get_mut(&repo_name)
                .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;
            let active_gen = repo.active_generation().cloned().ok_or_else(|| {
                BayouError::State(format!(
                    "repository '{repo_name}' has no active base generation"
                ))
            })?;
            let layer_id = repo.next_id("sync");
            let compact_gen_id = repo.next_id("gen");
            let snapshot = repo.clone();
            guard.commit()?;
            (snapshot, active_gen, layer_id, compact_gen_id)
        };

        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &repo_name,
            &repo_snapshot.host_path,
        )?;
        let warm_cmd = effective
            .warm_cmd
            .clone()
            .or(repo_snapshot.warm_cmd.clone());
        let branch = opts
            .branch
            .or(effective.base_branch.clone())
            .unwrap_or_else(|| repo_snapshot.base_branch.clone());

        // Step 2: Slow external work (fetch, mount, checkout, warm_cmd, optional compact) OUTSIDE global lock!
        let new_commit = if repo_snapshot.remote_url.is_some() {
            git::fetch_remote(
                &repo_snapshot.host_path,
                &repo_snapshot.remote_name,
                &branch,
            )?
        } else {
            git::resolve_ref(&repo_snapshot.host_path, &branch)?
        };

        let prev_commit = active_gen.head_commit.clone();
        if new_commit == prev_commit && !opts.force_warm {
            return Ok(SyncResult {
                repo: repo_name,
                branch,
                prev_commit,
                new_commit,
                updated: false,
                compacted: false,
                sync_depth: active_gen.depth(),
                reclaimed_bytes: 0,
            });
        }

        let sync_mount = self.paths.seed_mount_point(&repo_name, &layer_id);
        let layer_shadow = self.paths.sync_shadow_path(&repo_name, &layer_id);
        let new_index = self.paths.index_path(&repo_name, &layer_id);

        let vol = self.backend.attach(&AttachSpec {
            base_image: active_gen.base_image.clone(),
            readonly_shadows: active_gen.readonly_shadow_paths(),
            writable_shadow: Some(layer_shadow.clone()),
            mount_point: sync_mount.clone(),
            read_only: false,
        })?;

        let host_exclude = repo_snapshot
            .git_objects_dir
            .parent()
            .map(|common| common.join("info/exclude"));
        let sync_backing =
            ExpectedBacking::workspace(active_gen.base_image.clone(), layer_shadow.clone());
        let sync_res = (|| -> Result<git::BaseIndexMetadata> {
            let sync_meta = git::sync_mount_to_commit(
                &vol.mount_point,
                &repo_snapshot.git_objects_dir,
                &repo_snapshot.object_format,
                host_exclude.as_deref(),
                &active_gen.index_path,
                &prev_commit,
                &new_commit,
                &new_index,
            )?;
            if let Some(ref cmd) = warm_cmd {
                run_shell_command(cmd, &vol.mount_point)?;
            }
            self.backend
                .detach(&sync_backing, &vol.mount_point, true, true)?;
            Ok(sync_meta)
        })();

        let sync_meta = match sync_res {
            Ok(meta) => meta,
            Err(err) => {
                let _ = self
                    .backend
                    .detach(&sync_backing, &vol.mount_point, true, true);
                let _ = fs::remove_file(&layer_shadow);
                let _ = fs::remove_file(&new_index);
                return Err(err);
            }
        };
        let sync_is_clean = sync_meta.is_clean && warm_cmd.is_none();

        // Optional compaction outside global lock!
        let next_depth = active_gen.depth() + 1;
        let should_compact = !opts.no_compact
            && effective.max_sync_depth > 0
            && next_depth >= effective.max_sync_depth;

        let compacted_artifacts = if should_compact {
            let mut all_shadows = active_gen.readonly_shadow_paths();
            all_shadows.push(layer_shadow.clone());
            let new_base_image = self.paths.base_image_path(&repo_name, &compact_gen_id);
            let compacted_index = self.paths.index_path(&repo_name, &compact_gen_id);
            let compact_res = (|| -> Result<()> {
                self.backend
                    .compact(&active_gen.base_image, &all_shadows, &new_base_image)?;
                fs::copy(&new_index, &compacted_index)?;
                Ok(())
            })();
            if let Err(err) = compact_res {
                let _ = fs::remove_file(&new_base_image);
                let _ = fs::remove_file(&compacted_index);
                let _ = fs::remove_file(&layer_shadow);
                let _ = fs::remove_file(&new_index);
                return Err(err);
            }
            Some((new_base_image, compacted_index))
        } else {
            None
        };

        // Pin new commit in host repo BEFORE publishing state.
        let pin_id = if compacted_artifacts.is_some() {
            compact_gen_id.as_str()
        } else {
            layer_id.as_str()
        };
        git::pin_host_commit(
            &repo_snapshot.host_path,
            &format!("{repo_name}/{pin_id}"),
            &new_commit,
        )?;

        // Step 3: Publish state atomically under short global lock, THEN reap unreferenced files!
        let now = now_epoch();
        let (compacted, final_depth, paths_to_reap, refs_to_unpin) = {
            let mut guard = self.store().lock()?;
            let repo_mut = guard
                .state
                .repos
                .get_mut(&repo_name)
                .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;

            let (compacted, final_depth) =
                if let Some((new_base_image, compacted_index)) = compacted_artifacts {
                    let logical_size = active_gen.logical_size.clone();
                    repo_mut.generations.push(BaseGeneration {
                        id: compact_gen_id.clone(),
                        base_image: new_base_image,
                        sync_layers: Vec::new(),
                        head_commit: new_commit.clone(),
                        base_tree_oid: sync_meta.tree_oid.clone(),
                        base_is_clean: sync_is_clean,
                        index_path: compacted_index,
                        logical_size,
                        created_at_epoch: now,
                    });
                    repo_mut.active_generation_id = compact_gen_id;
                    (true, 0)
                } else {
                    let gen_mut = repo_mut.active_generation_mut().ok_or_else(|| {
                        BayouError::State(format!(
                            "repository '{repo_name}' lost active generation during sync"
                        ))
                    })?;
                    gen_mut.sync_layers.push(LayerRef {
                        id: layer_id,
                        path: layer_shadow,
                        commit_sha: new_commit.clone(),
                        created_at_epoch: now,
                    });
                    gen_mut.head_commit = new_commit.clone();
                    gen_mut.base_tree_oid = sync_meta.tree_oid.clone();
                    gen_mut.base_is_clean = sync_is_clean;
                    gen_mut.index_path = new_index;
                    (false, gen_mut.depth())
                };

            let refs_to_unpin = prune_unreferenced_generations(&mut guard.state, &repo_name);
            let paths_to_reap = collect_unreferenced_repo_files(
                &self.backend,
                &self.paths,
                &guard.state,
                &repo_name,
            )?;
            guard.commit()?;
            (compacted, final_depth, paths_to_reap, refs_to_unpin)
        };

        // Only delete old files & unpin old refs AFTER durable state publication!
        let (_, reclaimed_bytes) = delete_files(&self.backend, &paths_to_reap);
        for suffix in refs_to_unpin {
            git::unpin_host_ref(&repo_snapshot.host_path, &format!("{repo_name}/{suffix}"));
        }

        Ok(SyncResult {
            repo: repo_name,
            branch,
            prev_commit,
            new_commit,
            updated: true,
            compacted,
            sync_depth: final_depth,
            reclaimed_bytes,
        })
    }

    pub fn sync_all(&self, no_compact: bool, force_warm: bool) -> Result<Vec<SyncResult>> {
        let state = self.store().load_readonly()?;
        let repo_names: Vec<String> = state.repos.keys().cloned().collect();
        let mut results = Vec::with_capacity(repo_names.len());
        for repo in repo_names {
            let res = self.sync_repo(SyncOptions {
                repo: Some(repo),
                cwd: PathBuf::from("."),
                branch: None,
                no_compact,
                force_warm,
            })?;
            results.push(res);
        }
        Ok(results)
    }

    pub fn fork_workspace(&self, opts: ForkOptions) -> Result<CreateWorkspaceResult> {
        self.backend.check_support()?;
        let mut guard = self.store().lock()?;
        let src_key = resolve_workspace_key(
            &guard.state,
            opts.source.as_deref(),
            opts.repo.as_deref(),
            &opts.cwd,
        )?;
        let src_ws = guard
            .state
            .workspaces
            .get(&src_key)
            .cloned()
            .ok_or_else(|| BayouError::WorkspaceNotFound(src_key.clone()))?;
        let repo_name = src_ws.repo.clone();
        let repo_snapshot = guard
            .state
            .repos
            .get(&repo_name)
            .cloned()
            .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;

        // Validate ALL inputs & config BEFORE detaching or mutating the source workspace!
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &repo_name,
            &repo_snapshot.host_path,
        )?;
        let (child_id, child_branch) = match opts.new_name {
            Some(ref raw) => {
                let slug = sanitize_slug(raw)?;
                if workspace_exists_case_insensitive(&guard.state, &repo_name, &slug) {
                    return Err(BayouError::WorkspaceAlreadyExists(workspace_key(
                        &repo_name, &slug,
                    )));
                }
                let branch = git::is_valid_branch_name(&repo_snapshot.host_path, raw.trim())
                    .then(|| raw.trim().to_string());
                (slug, branch)
            }
            None => {
                let id = loop {
                    let candidate = guard
                        .state
                        .repos
                        .get_mut(&repo_name)
                        .unwrap()
                        .next_id("fork");
                    if !workspace_exists_case_insensitive(&guard.state, &repo_name, &candidate) {
                        break candidate;
                    }
                };
                (id, src_ws.branch.clone())
            }
        };
        let child_key = workspace_key(&repo_name, &child_id);
        let child_slot = StateStore::allocate_slot(&guard.state, &repo_name);
        let child_mount = self.paths.workspace_mount_point(&repo_name, &child_id);
        let child_shadow = self.paths.workspace_shadow_path(&repo_name, &child_id);
        if child_shadow.exists() {
            return Err(BayouError::WorkspaceAlreadyExists(child_key));
        }

        // If bayou itself was launched from inside the source workspace, move our own CWD away so
        // we don't block our own eject.
        if path_starts_with_canon(&opts.cwd, &src_ws.mount_point) {
            let _ = std::env::set_current_dir("/");
        }

        let src_backing =
            ExpectedBacking::workspace(src_ws.base_image.clone(), src_ws.shadow_path.clone());
        match self
            .backend
            .mount_status(&src_ws.mount_point, &src_backing)?
        {
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "refusing to fork workspace '{}': mount point '{}' is occupied by a different volume",
                    src_ws.key(),
                    src_ws.mount_point.display()
                )));
            }
            MountStatus::MountedExpected => {
                // Refuse cleanly if any processes/editors/shells are holding open FDs on the source mount.
                let busy_pids = self.backend.open_processes(&src_ws.mount_point);
                if !busy_pids.is_empty() {
                    return Err(BayouError::BusyWorkspace {
                        name: src_ws.key(),
                        detail: format!(
                            "open process(es) {:?} inside {} prevent checkpointing for fork",
                            busy_pids,
                            src_ws.mount_point.display()
                        ),
                    });
                }

                self.backend
                    .detach(&src_backing, &src_ws.mount_point, false, false)
                    .map_err(|e| BayouError::BusyWorkspace {
                        name: src_ws.key(),
                        detail: format!(
                            "could not unmount {} for checkpointing (close shells whose cwd is inside it): {e}",
                            src_ws.mount_point.display()
                        ),
                    })?;
            }
            MountStatus::NotMounted => {
                if !src_ws.shadow_path.exists() {
                    return Err(BayouError::UnmountedWorkspace { name: src_ws.key() });
                }
            }
        }

        self.paths.ensure_repo_dirs(&repo_name)?;
        let (ckpt_id, rev_id) = {
            let repo_mut = guard.state.repos.get_mut(&repo_name).unwrap();
            (repo_mut.next_id("ckpt"), repo_mut.next_id("fork-live"))
        };
        let ckpt_path = self.paths.checkpoint_shadow_path(&repo_name, &ckpt_id);
        let new_src_shadow = self.paths.fork_live_shadow_path(&repo_name, &rev_id);
        if ckpt_path.exists() || new_src_shadow.exists() {
            return Err(BayouError::State(format!(
                "refusing to overwrite existing fork shadow artifact for '{src_key}'"
            )));
        }

        // CoW-clone source's shadow to checkpoint while keeping original `src_ws.shadow_path`
        // intact until AFTER durable state commit so an interruption never loses the parent's data.
        self.backend
            .clone_backing_file(&src_ws.shadow_path, &ckpt_path)?;

        let mut new_readonly_chain = src_ws.readonly_shadows.clone();
        new_readonly_chain.push(ckpt_path.clone());

        // Write-ahead pin `ckpt_path` and `new_src_shadow` BEFORE remounting the parent onto
        // `new_src_shadow` so even a crash between remount and final commit can NEVER allow GC to
        // classify the parent's active replacement shadow or checkpoint as orphans!
        if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
            ws_mut.pending_shadows = vec![ckpt_path.clone(), new_src_shadow.clone()];
        }
        guard.save()?;

        // Re-attach source on top of checkpoint with a fresh writable shadow.
        let src_vol = match self.backend.attach(&AttachSpec {
            base_image: src_ws.base_image.clone(),
            readonly_shadows: new_readonly_chain.clone(),
            writable_shadow: Some(new_src_shadow.clone()),
            mount_point: src_ws.mount_point.clone(),
            read_only: false,
        }) {
            Ok(vol) => vol,
            Err(err) => {
                let _ = fs::remove_file(&new_src_shadow);
                let _ = fs::remove_file(&ckpt_path);
                if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
                    ws_mut.pending_shadows.clear();
                }
                if let Ok(restored) = self.backend.attach(&AttachSpec {
                    base_image: src_ws.base_image.clone(),
                    readonly_shadows: src_ws.readonly_shadows.clone(),
                    writable_shadow: Some(src_ws.shadow_path.clone()),
                    mount_point: src_ws.mount_point.clone(),
                    read_only: false,
                }) && let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key)
                {
                    ws_mut.device = restored.device;
                }
                let _ = guard.save();
                return Err(err);
            }
        };

        // Durably commit the parent's promoted checkpoint + new writable shadow and clear the
        // write-ahead markers.
        let old_src_shadow = src_ws.shadow_path.clone();
        if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
            ws_mut.device = src_vol.device;
            ws_mut.readonly_shadows = new_readonly_chain.clone();
            ws_mut.shadow_path = new_src_shadow;
            ws_mut.clean_vol_modtime = None;
            ws_mut.pending_shadows.clear();
        }
        guard.save()?;
        let _ = fs::remove_file(&old_src_shadow);

        // Attach child workspace stacked on the exact same checkpoint.
        let child_vol = self.backend.attach(&AttachSpec {
            base_image: src_ws.base_image.clone(),
            readonly_shadows: new_readonly_chain.clone(),
            writable_shadow: Some(child_shadow.clone()),
            mount_point: child_mount,
            read_only: false,
        })?;

        // Give the forked child its own host object pin independent of the parent's lifetime.
        let child_backing =
            ExpectedBacking::workspace(src_ws.base_image.clone(), child_shadow.clone());
        if let Err(err) = git::pin_host_commit(
            &repo_snapshot.host_path,
            &format!("{repo_name}/ws-{child_id}"),
            &src_ws.base_commit,
        ) {
            let _ = self
                .backend
                .detach(&child_backing, &child_vol.mount_point, true, true);
            let _ = fs::remove_file(&child_shadow);
            return Err(err);
        }

        // If caller requested a new branch name for the fork, create/switch it inside the child
        // and fail + roll back cleanly if Git rejects it (e.g. ref D/F conflict with parent branch).
        if let Some(ref br) = child_branch
            && git::current_symbolic_branch(&child_vol.mount_point).as_deref() != Some(br.as_str())
            && let Err(err) = git::checkout_branch_checked(&child_vol.mount_point, br)
        {
            git::unpin_host_ref(
                &repo_snapshot.host_path,
                &format!("{repo_name}/ws-{child_id}"),
            );
            let _ = self
                .backend
                .detach(&child_backing, &child_vol.mount_point, true, true);
            let _ = fs::remove_file(&child_shadow);
            return Err(err);
        }

        let env = config::build_slot_env(
            &effective,
            &repo_name,
            &child_id,
            child_slot,
            &child_vol.mount_point,
        );

        let instance_id = generate_instance_id();
        let child_ws = WorkspaceRecord {
            id: child_id,
            repo: repo_name,
            instance_id,
            branch: child_branch,
            slot: child_slot,
            mount_point: child_vol.mount_point,
            device: child_vol.device,
            base_image: src_ws.base_image,
            readonly_shadows: new_readonly_chain,
            shadow_path: child_shadow,
            pending_shadows: Vec::new(),
            generation_id: src_ws.generation_id,
            base_commit: src_ws.base_commit,
            clean_vol_modtime: None,
            owner_pid: None,
            created_at_epoch: now_epoch(),
        };

        guard.state.workspaces.insert(child_key, child_ws.clone());
        guard.save()?;

        Ok(CreateWorkspaceResult {
            workspace: child_ws,
            env,
        })
    }

    pub fn push_workspace(&self, opts: PushOptions) -> Result<PushResult> {
        // Resolve workspace, verify exact backing mount, pin an open directory FD on the mount
        // (blocking concurrent burn/replace), and capture exact HEAD SHA atomically under the
        // state lock so a concurrent burn + same-name `new` can NEVER redirect this push!
        let (key, ws, repo, branch, pinned_sha, _mount_pin) = {
            let guard = self.store().lock()?;
            let key = resolve_workspace_key(
                &guard.state,
                opts.target.as_deref(),
                opts.repo.as_deref(),
                &opts.cwd,
            )?;
            let ws = guard
                .state
                .workspaces
                .get(&key)
                .cloned()
                .ok_or_else(|| BayouError::WorkspaceNotFound(key.clone()))?;
            let repo = guard
                .state
                .repos
                .get(&ws.repo)
                .cloned()
                .ok_or_else(|| BayouError::RepoNotFound(ws.repo.clone()))?;
            let ws_backing =
                ExpectedBacking::workspace(ws.base_image.clone(), ws.shadow_path.clone());
            match self.backend.mount_status(&ws.mount_point, &ws_backing)? {
                MountStatus::MountedExpected => {}
                MountStatus::NotMounted => {
                    return Err(BayouError::UnmountedWorkspace { name: key });
                }
                MountStatus::MountedForeign => {
                    return Err(BayouError::Backend(format!(
                        "refusing to push workspace '{key}': mount point '{}' is occupied by a different volume",
                        ws.mount_point.display()
                    )));
                }
            }
            let mount_pin = fs::File::open(&ws.mount_point)?;
            let branch = opts
                .branch
                .or_else(|| git::current_symbolic_branch(&ws.mount_point))
                .or_else(|| ws.branch.clone())
                .unwrap_or_else(|| ws.id.clone());
            let pinned_sha = git::resolve_ref(&ws.mount_point, "HEAD")?;
            (key, ws, repo, branch, pinned_sha, mount_pin)
        };

        let commit_sha = git::push_workspace_commit(
            &ws.mount_point,
            &repo.remote_name,
            &branch,
            &pinned_sha,
            opts.force_with_lease,
        )?;
        let pr_hint = git::github_pr_command_hint(
            repo.remote_push_urls
                .iter()
                .find(|u| u.contains("github.com"))
                .map(String::as_str)
                .or(repo.remote_url.as_deref()),
            &repo.base_branch,
            &branch,
        );

        Ok(PushResult {
            workspace_key: key,
            remote: repo.remote_name,
            branch,
            commit_sha,
            pr_hint,
        })
    }

    pub fn burn_workspace(&self, opts: BurnOptions) -> Result<BurnResult> {
        let mut guard = self.store().lock()?;
        let key = resolve_workspace_key(
            &guard.state,
            opts.target.as_deref(),
            opts.repo.as_deref(),
            &opts.cwd,
        )?;
        let prev_device = guard.state.workspaces.get(&key).map(|ws| ws.device.clone());
        let res = match self.burn_workspace_locked(
            &mut guard.state,
            &key,
            opts.force,
            opts.save_branch,
            opts.expected_instance_id.as_deref(),
        ) {
            Ok(pending) => pending,
            Err(err) => {
                // Persist updated device identifier if a failed burn had to re-attach the mount.
                let new_device = guard.state.workspaces.get(&key).map(|ws| ws.device.clone());
                if new_device != prev_device {
                    let _ = guard.save();
                }
                return Err(err);
            }
        };

        // Durable publish FIRST, while STILL holding the exclusive flock so a concurrent same-name
        // `bayou new` cannot reuse `shadow_to_delete` or `ws-<id>` before cleanup completes!
        guard.save()?;

        let shadow_deleted_bytes = res.reclaimed_bytes;
        let _ = fs::remove_file(&res.shadow_to_delete);
        git::unpin_host_ref(&res.host_path, &format!("{}/ws-{}", res.repo, res.ws_id));
        for suffix in res.refs_to_unpin {
            git::unpin_host_ref(&res.host_path, &format!("{}/{suffix}", res.repo));
        }

        // Only sweep unreferenced repo files if no `init`/`sync` currently holds the repo lock.
        let (reaped_files, extra_reclaimed) =
            if let Some(_repo_lock) = self.store().try_lock_repo(&res.repo)? {
                let mut paths_to_reap = collect_unreferenced_repo_files(
                    &self.backend,
                    &self.paths,
                    &guard.state,
                    &res.repo,
                )?;
                paths_to_reap.retain(|p| p != &res.shadow_to_delete);
                delete_files(&self.backend, &paths_to_reap)
            } else {
                (0, 0)
            };

        Ok(BurnResult {
            workspace_key: res.workspace_key,
            repo: res.repo,
            host_path: res.host_path,
            mount_point: res.mount_point,
            saved_branch: res.saved_branch,
            saved_commit: res.saved_commit,
            reclaimed_bytes: shadow_deleted_bytes + extra_reclaimed,
            reaped_files,
        })
    }

    fn burn_workspace_locked(
        &self,
        state: &mut BayouState,
        key: &str,
        force: bool,
        save_branch: Option<String>,
        expected_instance_id: Option<&str>,
    ) -> Result<PendingBurn> {
        let ws = state
            .workspaces
            .get(key)
            .cloned()
            .ok_or_else(|| BayouError::WorkspaceNotFound(key.to_string()))?;
        if let Some(expected_id) = expected_instance_id
            && ws.instance_id != expected_id
        {
            return Err(BayouError::WorkspaceNotFound(key.to_string()));
        }
        let repo = state
            .repos
            .get(&ws.repo)
            .cloned()
            .ok_or_else(|| BayouError::RepoNotFound(ws.repo.clone()))?;

        let base_tree_oid = repo
            .generations
            .iter()
            .find(|g| g.id == ws.generation_id && g.head_commit == ws.base_commit)
            .and_then(|g| g.base_tree_oid.clone());

        let mut saved_branch = None;
        let mut saved_commit = None;
        let ws_backing = ExpectedBacking::workspace(ws.base_image.clone(), ws.shadow_path.clone());
        let mount_status = self.backend.mount_status(&ws.mount_point, &ws_backing)?;

        match mount_status {
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "refusing to inspect or burn workspace '{key}': mount point '{}' is occupied by a different volume",
                    ws.mount_point.display()
                )));
            }
            MountStatus::MountedExpected => {
                // Check busy processes BEFORE inspection unless `--force` so we never SIGKILL an
                // active editor/agent holding unsaved buffers on a clean mount.
                if !force {
                    let busy = self.backend.open_processes(&ws.mount_point);
                    if !busy.is_empty() {
                        return Err(BayouError::BusyWorkspace {
                            name: key.to_string(),
                            detail: format!(
                                "active process(es) {:?} still have open files in {}",
                                busy,
                                ws.mount_point.display()
                            ),
                        });
                    }
                }

                // Capture APFS volume_modtime BEFORE running live Git inspection so any write that
                // lands during or after inspection strictly advances `frozen_vol_modtime` and
                // forces a full re-scan on the frozen mount!
                let live_vol_modtime = self.backend.volume_modtime(&ws.mount_point);

                // Fast pre-check while mounted so already-dirty workspaces fail immediately
                // without disturbing the user's mount.
                if !force {
                    let untouched_clean = save_branch.is_none()
                        && ws.clean_vol_modtime.is_some()
                        && live_vol_modtime == ws.clean_vol_modtime;
                    if !untouched_clean {
                        let status = git::inspect_workspace_git_with_tree(
                            &ws.mount_point,
                            &ws.base_commit,
                            base_tree_oid.as_deref(),
                            true,
                        )?;
                        if let Some(ref branch) = save_branch {
                            if status.has_work_outside_head() {
                                let reason = status
                                    .work_outside_head_reason()
                                    .unwrap_or_else(|| "unsaved work outside HEAD".to_string());
                                return Err(BayouError::DirtyWorkspace {
                                    name: key.to_string(),
                                    reason,
                                    hint: format!(
                                        "saving HEAD to '{branch}' would discard this work; resolve it first or pass `--force` to save HEAD anyway"
                                    ),
                                });
                            }
                        } else if let Some(reason) = status.unsaved_reason() {
                            return Err(BayouError::DirtyWorkspace {
                                name: key.to_string(),
                                reason,
                                hint: status.actionable_hint(key),
                            });
                        }
                    }
                }

                // Fast freeze-in-place for non-forced, non-`--save` burns: unmount the live mount
                // and remount the exact same attached APFS slice strictly read-only (~70ms total)
                // instead of detaching and re-attaching DiskImages2 (~600ms).
                let mut verified_frozen_in_place = false;
                let mut fallback_vol_modtime = live_vol_modtime;
                if !force && save_branch.is_none() {
                    self.paths.ensure_repo_dirs(&ws.repo)?;
                    let inspect_mount = self.paths.seed_mount_point(
                        &ws.repo,
                        &format!("inspect-{}-{}", ws.id, std::process::id()),
                    );
                    if let Some(frozen) = self.backend.freeze_mount_readonly(
                        &ws_backing,
                        &ws.mount_point,
                        &inspect_mount,
                    )? {
                        let frozen_vol_modtime = self.backend.volume_modtime(&frozen.inspect_mount);
                        let check_res = if live_vol_modtime.is_some()
                            && frozen_vol_modtime == live_vol_modtime
                        {
                            Ok(None)
                        } else {
                            self.inspect_and_save_frozen_mount(
                                &frozen.inspect_mount,
                                &ws,
                                &repo,
                                key,
                                false,
                                None,
                                false,
                                base_tree_oid.as_deref(),
                            )
                        };
                        match check_res {
                            Ok(_) => {
                                self.backend.finalize_frozen_mount(frozen)?;
                                verified_frozen_in_place = true;
                            }
                            Err(BayouError::DirtyWorkspace {
                                name,
                                reason,
                                mut hint,
                            }) => {
                                let restore_spec = AttachSpec {
                                    base_image: ws.base_image.clone(),
                                    readonly_shadows: ws.readonly_shadows.clone(),
                                    writable_shadow: Some(ws.shadow_path.clone()),
                                    mount_point: ws.mount_point.clone(),
                                    read_only: false,
                                };
                                match self.backend.restore_frozen_mount(frozen, &restore_spec) {
                                    Ok(Some(new_dev)) => {
                                        if let Some(ws_mut) = state.workspaces.get_mut(key) {
                                            ws_mut.device = new_dev;
                                        }
                                    }
                                    Ok(None) => {}
                                    Err(restore_err) => {
                                        hint = format!(
                                            "{hint} (note: workspace could not be remounted automatically: {restore_err}; run `bayou resume {key}` first)"
                                        );
                                    }
                                }
                                return Err(BayouError::DirtyWorkspace { name, reason, hint });
                            }
                            Err(_) => {
                                // Non-dirty error on read-only mount (e.g. a custom Git clean
                                // filter hitting EROFS): finalize detach and force full scratch
                                // verification below.
                                self.backend.finalize_frozen_mount(frozen)?;
                                fallback_vol_modtime = None;
                            }
                        }
                    }
                }

                if !verified_frozen_in_place {
                    // Detach mount first to freeze all writes to `ws.shadow_path` permanently
                    // (no-op if already detached by the read-only fallback path above).
                    self.backend
                        .detach(&ws_backing, &ws.mount_point, force, force)?;

                    // Re-verify (and perform `--save`) against the frozen read-only shadow so a
                    // late edit arriving between the mounted check and eject can never be lost!
                    if !force || save_branch.is_some() {
                        match self.verify_frozen_shadow(
                            &ws,
                            &repo,
                            key,
                            force,
                            save_branch.as_deref(),
                            false,
                            fallback_vol_modtime,
                            base_tree_oid.as_deref(),
                        ) {
                            Ok(saved) => {
                                if let Some((br, sha)) = saved {
                                    saved_branch = Some(br);
                                    saved_commit = Some(sha);
                                }
                            }
                            Err(mut err) => {
                                match self.backend.attach(&AttachSpec {
                                    base_image: ws.base_image.clone(),
                                    readonly_shadows: ws.readonly_shadows.clone(),
                                    writable_shadow: Some(ws.shadow_path.clone()),
                                    mount_point: ws.mount_point.clone(),
                                    read_only: false,
                                }) {
                                    Ok(restored) => {
                                        if let Some(ws_mut) = state.workspaces.get_mut(key) {
                                            ws_mut.device = restored.device;
                                        }
                                    }
                                    Err(restore_err) => {
                                        if let BayouError::DirtyWorkspace { ref mut hint, .. } = err
                                        {
                                            *hint = format!(
                                                "{hint} (note: workspace could not be remounted automatically: {restore_err}; run `bayou resume {key}` first)"
                                            );
                                        }
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                }
            }
            MountStatus::NotMounted => {
                // Strictly check shadow existence so an EACCES permission error is never mistaken
                // for a genuinely absent shadow file!
                let shadow_exists = file_exists_strict(&ws.shadow_path)?;
                if shadow_exists {
                    // Unmounted workspace (e.g. after reboot) whose shadow file STILL holds potential work!
                    if (save_branch.is_some() || !force)
                        && let Some((br, sha)) = self.verify_frozen_shadow(
                            &ws,
                            &repo,
                            key,
                            force,
                            save_branch.as_deref(),
                            true,
                            None,
                            base_tree_oid.as_deref(),
                        )?
                    {
                        saved_branch = Some(br);
                        saved_commit = Some(sha);
                    }
                } else if save_branch.is_some() {
                    return Err(BayouError::State(format!(
                        "cannot save workspace '{key}': shadow file '{}' is missing",
                        ws.shadow_path.display()
                    )));
                }
            }
        }

        let shadow_bytes = self.backend.physical_bytes(&ws.shadow_path);
        state.workspaces.remove(key);
        let refs_to_unpin = prune_unreferenced_generations(state, &ws.repo);

        Ok(PendingBurn {
            workspace_key: key.to_string(),
            ws_id: ws.id,
            repo: ws.repo,
            host_path: repo.host_path,
            mount_point: ws.mount_point,
            shadow_to_delete: ws.shadow_path,
            saved_branch,
            saved_commit,
            reclaimed_bytes: shadow_bytes,
            refs_to_unpin,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_frozen_shadow(
        &self,
        ws: &WorkspaceRecord,
        repo: &RepoRecord,
        key: &str,
        force: bool,
        save_branch: Option<&str>,
        was_unmounted: bool,
        live_vol_modtime: Option<(i64, i64)>,
        base_tree_oid: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        if !ws.base_image.exists() {
            return Err(BayouError::UnmountedWorkspace {
                name: key.to_string(),
            });
        }
        self.paths.ensure_repo_dirs(&ws.repo)?;
        let inspect_mount = self
            .paths
            .seed_mount_point(&ws.repo, &format!("inspect-{}", ws.id));
        let mut ro_chain = ws.readonly_shadows.clone();
        ro_chain.push(ws.shadow_path.clone());

        // Fast zero-scratch read-only verification when not performing `--save`.
        if save_branch.is_none() {
            let ro_spec = AttachSpec {
                base_image: ws.base_image.clone(),
                readonly_shadows: ro_chain.clone(),
                writable_shadow: None,
                mount_point: inspect_mount.clone(),
                read_only: true,
            };
            let ro_backing = ExpectedBacking::from_attach_spec(&ro_spec);
            let vol = self.backend.attach(&ro_spec).map_err(|err| {
                if was_unmounted {
                    BayouError::UnmountedWorkspace {
                        name: key.to_string(),
                    }
                } else {
                    err
                }
            })?;

            let frozen_vol_modtime = self.backend.volume_modtime(&vol.mount_point);
            let ro_res = if !was_unmounted
                && !force
                && live_vol_modtime.is_some()
                && frozen_vol_modtime == live_vol_modtime
            {
                // Volume modification time is bit-for-bit identical before live check and after
                // detach: zero bytes or metadata were written in the race window.
                Ok(None)
            } else {
                self.inspect_and_save_frozen_mount(
                    &vol.mount_point,
                    ws,
                    repo,
                    key,
                    force,
                    None,
                    was_unmounted,
                    base_tree_oid,
                )
            };

            let _ = self
                .backend
                .detach(&ro_backing, &vol.mount_point, false, true);
            match ro_res {
                Ok(saved) => return Ok(saved),
                Err(err @ BayouError::DirtyWorkspace { .. }) => return Err(err),
                Err(_) => {
                    // Fall back to a throwaway writable scratch shadow in case a custom Git clean
                    // filter or LFS hook requires writing temporary files under `.git/`.
                }
            }
        }

        // Stack a throwaway writable scratch shadow ON TOP of the frozen `ws.shadow_path` so
        // `ws.shadow_path` remains 100% immutable while Git LFS / clean filters that create
        // temporary files under `.git/` still work without failing with EROFS.
        let scratch_dir = InspectScratchDir::new(&self.paths.repo_checkpoints_dir(&ws.repo))?;
        let scratch_shadow = scratch_dir.0.join("inspect.shadow");
        let inspect_spec = AttachSpec {
            base_image: ws.base_image.clone(),
            readonly_shadows: ro_chain,
            writable_shadow: Some(scratch_shadow),
            mount_point: inspect_mount,
            read_only: false,
        };
        let inspect_backing = ExpectedBacking::from_attach_spec(&inspect_spec);
        let vol = self.backend.attach(&inspect_spec).map_err(|err| {
            if was_unmounted {
                BayouError::UnmountedWorkspace {
                    name: key.to_string(),
                }
            } else {
                err
            }
        })?;

        let inspect_res = self.inspect_and_save_frozen_mount(
            &vol.mount_point,
            ws,
            repo,
            key,
            force,
            save_branch,
            was_unmounted,
            base_tree_oid,
        );

        let _ = self
            .backend
            .detach(&inspect_backing, &vol.mount_point, false, true);
        inspect_res
    }

    #[allow(clippy::too_many_arguments)]
    fn inspect_and_save_frozen_mount(
        &self,
        mount_point: &Path,
        ws: &WorkspaceRecord,
        repo: &RepoRecord,
        key: &str,
        force: bool,
        save_branch: Option<&str>,
        was_unmounted: bool,
        base_tree_oid: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        let status = git::inspect_workspace_git_with_tree(
            mount_point,
            &ws.base_commit,
            base_tree_oid,
            true,
        )?;
        if let Some(branch) = save_branch {
            if status.has_work_outside_head() && !force {
                let reason = status
                    .work_outside_head_reason()
                    .unwrap_or_else(|| "unsaved work outside HEAD".to_string());
                let hint = if was_unmounted {
                    format!(
                        "saving HEAD to '{branch}' would discard this work; run `bayou resume {key}` first or pass `--force` to save HEAD anyway"
                    )
                } else {
                    format!(
                        "saving HEAD to '{branch}' would discard this work; resolve it first or pass `--force` to save HEAD anyway"
                    )
                };
                return Err(BayouError::DirtyWorkspace {
                    name: key.to_string(),
                    reason,
                    hint,
                });
            }
            let sha = git::save_workspace_head_to_host(
                mount_point,
                Some(&ws.mount_point),
                &repo.host_path,
                branch,
            )?;
            return Ok(Some((branch.to_string(), sha)));
        }
        if !force && let Some(reason) = status.unsaved_reason() {
            if was_unmounted {
                return Err(BayouError::DirtyWorkspace {
                    name: key.to_string(),
                    reason: format!("{reason} (workspace was unmounted)"),
                    hint: format!(
                        "run `bayou resume {key}` to inspect/push, `bayou burn {key} --save <branch>`, or `--force` to discard"
                    ),
                });
            }
            return Err(BayouError::DirtyWorkspace {
                name: key.to_string(),
                reason,
                hint: status.actionable_hint(key),
            });
        }
        Ok(None)
    }

    pub fn burn_all(&self, repo_filter: Option<&str>, force: bool) -> Result<BurnAllResult> {
        let state = self.store().load_readonly()?;
        let targets: Vec<(String, String)> = state
            .workspaces
            .values()
            .filter(|ws| repo_filter.is_none_or(|r| ws.repo == r))
            .map(|ws| (ws.key(), ws.instance_id.clone()))
            .collect();
        let mut burned = Vec::new();
        let mut skipped = Vec::new();
        for (key, instance_id) in targets {
            match self.burn_workspace(BurnOptions {
                target: Some(key.clone()),
                repo: None,
                cwd: PathBuf::from("."),
                force,
                save_branch: None,
                expected_instance_id: Some(instance_id),
            }) {
                Ok(res) => burned.push(res),
                Err(BayouError::WorkspaceNotFound(_)) => {
                    // Original workspace was already burned or replaced while batch was running;
                    // never touch a newer replacement sharing the same name.
                }
                Err(
                    BayouError::DirtyWorkspace { reason, .. }
                    | BayouError::BusyWorkspace { detail: reason, .. },
                ) => skipped.push(SkippedBurn {
                    workspace_key: key,
                    reason,
                }),
                Err(BayouError::UnmountedWorkspace { .. }) => skipped.push(SkippedBurn {
                    workspace_key: key,
                    reason: "unmounted (pass --force or resume)".to_string(),
                }),
                Err(err) => skipped.push(SkippedBurn {
                    workspace_key: key,
                    reason: err.to_string(),
                }),
            }
        }
        Ok(BurnAllResult { burned, skipped })
    }

    pub fn run_in_workspace(&self, opts: RunOptions) -> Result<RunResult> {
        if opts.command.is_empty() {
            return Err(BayouError::InvalidInput(
                "missing command after `--` (e.g. `bayou run -- claude`)".to_string(),
            ));
        }

        let created = self.create_workspace(CreateWorkspaceOptions {
            repo: opts.repo,
            cwd: opts.cwd.clone(),
            name: opts.name,
            git_ref: opts.git_ref,
            owner_pid: Some(std::process::id()),
        })?;
        let key = created.workspace.key();
        let instance_id = created.workspace.instance_id.clone();
        let mount_point = created.workspace.mount_point.clone();

        let mut cmd = Command::new(&opts.command[0]);
        cmd.args(&opts.command[1..])
            .current_dir(&mount_point)
            .envs(&created.env.vars)
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit());
        if opts.redirect_child_stdout_to_stderr {
            cmd.stdout(Stdio::from(std::io::stderr()));
        } else {
            cmd.stdout(Stdio::inherit());
        }

        // Spawn BEFORE ignoring SIGINT in the parent so the child inherits default SIGINT
        // behavior and actually receives Ctrl-C, while bayou survives to run cleanup.
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = self.burn_workspace(BurnOptions {
                    target: Some(key),
                    repo: None,
                    cwd: opts.cwd,
                    force: true,
                    save_branch: None,
                    expected_instance_id: Some(instance_id.clone()),
                });
                return Err(BayouError::CommandFailed {
                    cmd: opts.command[0].clone(),
                    code: None,
                    stderr: e.to_string(),
                });
            }
        };

        let _sigint_guard = IgnoreSigintGuard::install();
        let status = child.wait();
        drop(_sigint_guard);

        let exit_code = match status {
            Ok(st) => st.code().unwrap_or(130),
            Err(err) => {
                let _ = self.burn_workspace(BurnOptions {
                    target: Some(key),
                    repo: None,
                    cwd: opts.cwd,
                    force: true,
                    save_branch: None,
                    expected_instance_id: Some(instance_id.clone()),
                });
                return Err(err.into());
            }
        };

        match self.burn_workspace(BurnOptions {
            target: Some(key.clone()),
            repo: None,
            cwd: opts.cwd,
            force: opts.force_burn,
            save_branch: None,
            expected_instance_id: Some(instance_id),
        }) {
            Ok(_) => Ok(RunResult {
                workspace_key: key,
                mount_point,
                exit_code,
                burned: true,
                kept_reason: None,
            }),
            Err(BayouError::WorkspaceNotFound(_)) => Ok(RunResult {
                workspace_key: key,
                mount_point,
                exit_code,
                burned: false,
                kept_reason: Some("original workspace was already burned or replaced".to_string()),
            }),
            Err(
                BayouError::DirtyWorkspace { reason, .. }
                | BayouError::BusyWorkspace { detail: reason, .. },
            ) => Ok(RunResult {
                workspace_key: key,
                mount_point,
                exit_code,
                burned: false,
                kept_reason: Some(reason),
            }),
            Err(err) => Err(err),
        }
    }

    pub fn workspace_env(
        &self,
        target: Option<&str>,
        repo_filter: Option<&str>,
        cwd: &Path,
    ) -> Result<(WorkspaceRecord, SlotEnv, PathBuf)> {
        let state = self.store().load_readonly()?;
        let key = resolve_workspace_key(&state, target, repo_filter, cwd)?;
        let ws = state
            .workspaces
            .get(&key)
            .cloned()
            .ok_or(BayouError::WorkspaceNotFound(key))?;
        let repo = state
            .repos
            .get(&ws.repo)
            .ok_or_else(|| BayouError::RepoNotFound(ws.repo.clone()))?;
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &ws.repo,
            &repo.host_path,
        )?;
        let env = config::build_slot_env(&effective, &ws.repo, &ws.id, ws.slot, &ws.mount_point);
        Ok((ws, env, repo.host_path.clone()))
    }

    pub fn list_workspaces(
        &self,
        repo_filter: Option<&str>,
        fast: bool,
    ) -> Result<Vec<WorkspaceView>> {
        let state = self.store().load_readonly()?;
        let now = now_epoch();
        let mut views = Vec::new();
        for ws in state.workspaces.values() {
            if let Some(filter) = repo_filter
                && !ws.repo.eq_ignore_ascii_case(filter)
            {
                continue;
            }
            let ws_backing =
                ExpectedBacking::workspace(ws.base_image.clone(), ws.shadow_path.clone());
            let mount_res = self.backend.mount_status(&ws.mount_point, &ws_backing);
            let mounted = matches!(mount_res, Ok(MountStatus::MountedExpected));
            let shadow_bytes = self.backend.physical_bytes(&ws.shadow_path);
            let (git_status, git_error) = match mount_res {
                Ok(MountStatus::MountedExpected) if !fast => {
                    if ws.clean_vol_modtime.is_some()
                        && self.backend.volume_modtime(&ws.mount_point) == ws.clean_vol_modtime
                    {
                        (
                            Some(WorkspaceGitStatus {
                                head_sha: ws.base_commit.clone(),
                                current_branch: ws.branch.clone(),
                                dirty_files: 0,
                                untracked_files: 0,
                                commits_ahead_of_base: 0,
                                commits_outside_head: 0,
                                stash_count: 0,
                                local_tags: 0,
                                initialized_submodules: 0,
                                in_progress_git_op: false,
                                linked_worktrees: 0,
                            }),
                            None,
                        )
                    } else {
                        let base_tree_oid = state.repos.get(&ws.repo).and_then(|r| {
                            r.generations
                                .iter()
                                .find(|g| {
                                    g.id == ws.generation_id && g.head_commit == ws.base_commit
                                })
                                .and_then(|g| g.base_tree_oid.as_deref())
                        });
                        match git::inspect_workspace_git_with_tree(
                            &ws.mount_point,
                            &ws.base_commit,
                            base_tree_oid,
                            false,
                        ) {
                            Ok(st) => (Some(st), None),
                            Err(e) => (None, Some(e.to_string())),
                        }
                    }
                }
                Ok(MountStatus::MountedForeign) => {
                    (None, Some("foreign volume mounted at path".to_string()))
                }
                Err(e) => (None, Some(format!("mount check failed: {e}"))),
                _ => (None, None),
            };
            let port = state
                .repos
                .get(&ws.repo)
                .and_then(|r| {
                    config::resolve_effective_config(
                        &self.paths.global_config_path,
                        &ws.repo,
                        &r.host_path,
                    )
                    .ok()
                })
                .map(|cfg| {
                    config::build_slot_env(&cfg, &ws.repo, &ws.id, ws.slot, &ws.mount_point).port
                })
                .unwrap_or_else(|| {
                    let default_cfg = config::resolve_effective_config(
                        &self.paths.global_config_path,
                        &ws.repo,
                        Path::new("."),
                    );
                    default_cfg
                        .map(|c| {
                            config::build_slot_env(&c, &ws.repo, &ws.id, ws.slot, &ws.mount_point)
                                .port
                        })
                        .unwrap_or(3000 + (ws.slot % 5000) as u16 * 10)
                });

            let branch = git_status
                .as_ref()
                .and_then(|s| s.current_branch.clone())
                .or_else(|| ws.branch.clone());

            views.push(WorkspaceView {
                key: ws.key(),
                id: ws.id.clone(),
                repo: ws.repo.clone(),
                branch,
                slot: ws.slot,
                port,
                mount_point: ws.mount_point.clone(),
                device: ws.device.clone(),
                mounted,
                shadow_bytes,
                base_commit: ws.base_commit.clone(),
                age_secs: now.saturating_sub(ws.created_at_epoch),
                git_status,
                git_error,
            });
        }
        Ok(views)
    }

    pub fn list_repos(&self) -> Result<Vec<RepoView>> {
        let state = self.store().load_readonly()?;
        let mut views = Vec::new();
        for repo in state.repos.values() {
            let active_gen = repo.active_generation();
            let base_bytes = active_gen
                .map(|g| {
                    self.backend.physical_bytes(&g.base_image)
                        + g.sync_layers
                            .iter()
                            .map(|l| self.backend.physical_bytes(&l.path))
                            .sum::<u64>()
                })
                .unwrap_or(0);
            let active_workspaces = state
                .workspaces
                .values()
                .filter(|ws| ws.repo == repo.name)
                .count();
            views.push(RepoView {
                name: repo.name.clone(),
                host_path: repo.host_path.clone(),
                base_branch: repo.base_branch.clone(),
                head_commit: active_gen
                    .map(|g| g.head_commit.clone())
                    .unwrap_or_default(),
                active_generation: repo.active_generation_id.clone(),
                sync_depth: active_gen.map(BaseGeneration::depth).unwrap_or(0),
                base_bytes,
                active_workspaces,
            });
        }
        Ok(views)
    }

    pub fn remove_repo(&self, raw_repo_name: &str, force: bool) -> Result<RemoveRepoResult> {
        let repo_name = sanitize_slug(raw_repo_name)?;
        let _repo_lock = self.store().lock_repo(&repo_name)?;

        // Hold one exclusive global lock across eligibility check, workspace burning, and repo
        // removal so a concurrent `bayou new` can never race between check and deletion!
        let mut guard = self.store().lock()?;
        let repo_record = guard
            .state
            .repos
            .get(&repo_name)
            .cloned()
            .ok_or_else(|| BayouError::RepoNotFound(raw_repo_name.to_string()))?;

        let ws_keys: Vec<String> = guard
            .state
            .workspaces
            .values()
            .filter(|ws| ws.repo == repo_name)
            .map(WorkspaceRecord::key)
            .collect();

        if !ws_keys.is_empty() && !force {
            return Err(BayouError::InvalidInput(format!(
                "repository '{repo_name}' still has {} active workspace(s); pass `--force` to burn them and remove the repo",
                ws_keys.len()
            )));
        }

        let mut reclaimed_bytes = 0u64;
        for key in &ws_keys {
            let pending = self.burn_workspace_locked(&mut guard.state, key, true, None, None)?;
            reclaimed_bytes += pending.reclaimed_bytes;
        }

        let repo_dirs = [
            self.paths.repo_bases_dir(&repo_name),
            self.paths.repo_shadows_dir(&repo_name),
            self.paths.repo_checkpoints_dir(&repo_name),
            self.paths.repo_mounts_dir(&repo_name),
        ];
        // Verify NO foreign volume is mounted anywhere under this repo's directories BEFORE
        // removing state or touching the filesystem so `repos remove` can never wipe an external mount!
        for dir in &repo_dirs {
            if let Some(mounted_path) = find_mounted_descendant(&self.backend, dir)? {
                return Err(BayouError::Backend(format!(
                    "refusing to remove repository '{repo_name}': active mount still present at '{}'",
                    mounted_path.display()
                )));
            }
        }

        guard.state.repos.remove(&repo_name);
        guard.save()?;

        // Delete backing directories and host pin refs ONLY AFTER durable state commit!
        git::unpin_all_repo_refs(&repo_record.host_path, &repo_name);
        for dir in &repo_dirs {
            if dir.exists() {
                reclaimed_bytes += dir_physical_bytes(&self.backend, dir);
                let _ = remove_dir_no_cross_mount(&self.backend, dir);
            }
        }

        Ok(RemoveRepoResult {
            repo: repo_name,
            burned_workspaces: ws_keys.len(),
            reclaimed_bytes,
        })
    }

    pub fn gc(&self, dry_run: bool, prune_unmounted: bool) -> Result<GcResult> {
        let mut guard = self.store().lock()?;
        let mut stale_workspaces_removed = Vec::new();
        let mut unmounted_workspaces_preserved = Vec::new();
        let mut old_generations_removed = 0usize;
        let mut files_to_delete: Vec<PathBuf> = Vec::new();
        let mut host_unpins: Vec<(PathBuf, String)> = Vec::new();

        // 1. Inspect unmounted workspaces safely: NEVER destroy a live shadow file after reboot
        // unless the user explicitly passed `--prune-unmounted` (or the shadow file is already gone),
        // and NEVER touch a workspace whose mount identity is foreign or cannot be verified!
        let unmounted_keys: Vec<(String, Option<MountStatus>)> = guard
            .state
            .workspaces
            .iter()
            .filter_map(|(k, ws)| {
                let expected =
                    ExpectedBacking::workspace(ws.base_image.clone(), ws.shadow_path.clone());
                match self.backend.mount_status(&ws.mount_point, &expected) {
                    Ok(MountStatus::MountedExpected) => None,
                    Ok(st) => Some((k.clone(), Some(st))),
                    Err(_) => Some((k.clone(), None)),
                }
            })
            .collect();

        for (key, mstatus) in unmounted_keys {
            let Some(ws) = guard.state.workspaces.get(&key).cloned() else {
                continue;
            };
            if mstatus != Some(MountStatus::NotMounted) {
                unmounted_workspaces_preserved.push(key);
                continue;
            }
            // Strictly check shadow existence AND parent directory availability: a permission error
            // OR an offline/missing shadows parent directory MUST preserve the workspace record
            // unless `--prune-unmounted` is explicitly requested!
            let shadow_parent_online = ws
                .shadow_path
                .parent()
                .is_some_and(|p| fs::metadata(p).is_ok_and(|m| m.is_dir()));
            if !shadow_parent_online && !prune_unmounted {
                unmounted_workspaces_preserved.push(key);
                continue;
            }
            let shadow_exists = match file_exists_strict(&ws.shadow_path) {
                Ok(exists) => exists,
                Err(_) => {
                    unmounted_workspaces_preserved.push(key);
                    continue;
                }
            };
            if shadow_exists && !prune_unmounted {
                unmounted_workspaces_preserved.push(key);
                continue;
            }
            if shadow_exists {
                files_to_delete.push(ws.shadow_path.clone());
            }
            if !dry_run {
                let _ = fs::remove_dir(&ws.mount_point);
                guard.state.workspaces.remove(&key);
                if let Some(repo) = guard.state.repos.get(&ws.repo) {
                    host_unpins.push((repo.host_path.clone(), format!("{}/ws-{}", ws.repo, ws.id)));
                }
            }
            stale_workspaces_removed.push(key);
        }

        // 2. Reap unreferenced generations & orphan files across every registered repo that is
        // NOT currently running `init`/`sync` (non-blocking repo lock protects in-progress files).
        let repo_names: Vec<String> = guard.state.repos.keys().cloned().collect();
        let mut held_repo_locks = Vec::new();
        for repo_name in &repo_names {
            let Some(repo_lock) = self.store().try_lock_repo(repo_name)? else {
                continue;
            };
            held_repo_locks.push(repo_lock);
            if !dry_run {
                let unpinned = prune_unreferenced_generations(&mut guard.state, repo_name);
                old_generations_removed += unpinned.len();
                if let Some(repo) = guard.state.repos.get(repo_name) {
                    for suffix in unpinned {
                        host_unpins.push((repo.host_path.clone(), format!("{repo_name}/{suffix}")));
                    }
                }
            } else if let Some(repo) = guard.state.repos.get(repo_name) {
                let active_id = &repo.active_generation_id;
                let live_gen_ids: HashSet<&str> = guard
                    .state
                    .workspaces
                    .values()
                    .filter(|ws| ws.repo == *repo_name)
                    .map(|ws| ws.generation_id.as_str())
                    .collect();
                old_generations_removed += repo
                    .generations
                    .iter()
                    .filter(|g| g.id != *active_id && !live_gen_ids.contains(g.id.as_str()))
                    .count();
            }

            let orphans = collect_unreferenced_repo_files(
                &self.backend,
                &self.paths,
                &guard.state,
                repo_name,
            )?;
            files_to_delete.extend(orphans);
        }

        // Deduplicate paths before reporting/deleting.
        let mut seen = HashSet::new();
        files_to_delete.retain(|p| seen.insert(p.clone()));

        let reclaimed_bytes = if dry_run {
            files_to_delete
                .iter()
                .map(|p| self.backend.physical_bytes(p))
                .sum()
        } else {
            // Publish state FIRST, then delete files & unpin refs while STILL holding locks!
            guard.save()?;
            let (_, bytes) = delete_files(&self.backend, &files_to_delete);
            for (host_path, suffix) in host_unpins {
                git::unpin_host_ref(&host_path, &suffix);
            }
            bytes
        };
        drop(held_repo_locks);

        Ok(GcResult {
            dry_run,
            stale_workspaces_removed,
            unmounted_workspaces_preserved,
            old_generations_removed,
            orphan_files_removed: files_to_delete,
            reclaimed_bytes,
        })
    }

    pub fn doctor(&self) -> Result<DoctorReport> {
        let (platform_ok, platform_detail) = match self.backend.check_support() {
            Ok(()) => (true, "macOS 26+ ASIF shadow backend ready".to_string()),
            Err(e) => (false, e.to_string()),
        };
        let state = self.store().load_readonly()?;
        let unmounted_workspaces: Vec<String> = state
            .workspaces
            .values()
            .filter(|ws| {
                let expected =
                    ExpectedBacking::workspace(ws.base_image.clone(), ws.shadow_path.clone());
                self.backend
                    .mount_status(&ws.mount_point, &expected)
                    .unwrap_or(MountStatus::NotMounted)
                    != MountStatus::MountedExpected
            })
            .map(WorkspaceRecord::key)
            .collect();

        let mut orphan_files = 0usize;
        for repo_name in state.repos.keys() {
            if let Ok(orphans) =
                collect_unreferenced_repo_files(&self.backend, &self.paths, &state, repo_name)
            {
                orphan_files += orphans.len();
            }
        }

        let total_disk_bytes = if self.paths.root.exists() {
            dir_physical_bytes(&self.backend, &self.paths.root)
        } else {
            0
        };

        Ok(DoctorReport {
            platform_ok,
            platform_detail,
            bayou_home: self.paths.root.clone(),
            config_path: self.paths.global_config_path.clone(),
            config_exists: self.paths.global_config_path.exists(),
            repo_count: state.repos.len(),
            workspace_count: state.workspaces.len(),
            unmounted_workspaces,
            orphan_files,
            total_disk_bytes,
        })
    }
}

struct PendingBurn {
    workspace_key: String,
    ws_id: String,
    repo: String,
    host_path: PathBuf,
    mount_point: PathBuf,
    shadow_to_delete: PathBuf,
    saved_branch: Option<String>,
    saved_commit: Option<String>,
    reclaimed_bytes: u64,
    refs_to_unpin: Vec<String>,
}

struct IgnoreSigintGuard {
    prev: libc::sighandler_t,
}

impl IgnoreSigintGuard {
    fn install() -> Self {
        // SAFETY: Setting SIGINT disposition to SIG_IGN for the parent while waiting on a child
        // process is standard POSIX job handling; restored on Drop.
        let prev = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
        Self { prev }
    }
}

impl Drop for IgnoreSigintGuard {
    fn drop(&mut self) {
        // SAFETY: Restores the previous SIGINT handler captured in `install`.
        unsafe {
            libc::signal(libc::SIGINT, self.prev);
        }
    }
}

fn repo_exists_case_insensitive(state: &BayouState, repo_name: &str) -> bool {
    state
        .repos
        .keys()
        .any(|k| k.eq_ignore_ascii_case(repo_name))
}

fn workspace_exists_case_insensitive(state: &BayouState, repo_name: &str, ws_id: &str) -> bool {
    let target_key = workspace_key(repo_name, ws_id);
    state
        .workspaces
        .keys()
        .any(|k| k.eq_ignore_ascii_case(&target_key))
}

/// Remove unreferenced old generations from `state` and return their IDs (plus sync layer IDs)
/// to unpin from `refs/bayou/<repo>/...` after commit.
fn prune_unreferenced_generations(state: &mut BayouState, repo_name: &str) -> Vec<String> {
    let live_gen_ids: HashSet<String> = state
        .workspaces
        .values()
        .filter(|ws| ws.repo == repo_name)
        .map(|ws| ws.generation_id.clone())
        .collect();

    let mut unpin = Vec::new();
    if let Some(repo) = state.repos.get_mut(repo_name) {
        let active_id = repo.active_generation_id.clone();
        repo.generations.retain(|g| {
            let keep = g.id == active_id || live_gen_ids.contains(&g.id);
            if !keep {
                unpin.push(g.id.clone());
                for layer in &g.sync_layers {
                    unpin.push(layer.id.clone());
                }
            }
            keep
        });
    }
    unpin
}

fn collect_unreferenced_repo_files<B: StorageBackend>(
    backend: &B,
    paths: &BayouPaths,
    state: &BayouState,
    repo_name: &str,
) -> Result<Vec<PathBuf>> {
    // Canonicalize referenced paths so symlink aliases (e.g. `/tmp` vs `/private/tmp`) never
    // cause active base images, indexes, or shadows to be misclassified as orphans!
    let mut referenced = HashSet::new();
    for p in StateStore::referenced_files(state, repo_name) {
        if let Ok(canon) = fs::canonicalize(&p) {
            referenced.insert(canon);
        }
        referenced.insert(p);
    }
    let root_dev = fs::metadata(&paths.root).ok().map(|m| m.dev());
    let mut orphans = Vec::new();
    for dir in [
        paths.repo_bases_dir(repo_name),
        paths.repo_shadows_dir(repo_name),
        paths.repo_checkpoints_dir(repo_name),
    ] {
        if !dir.exists() || backend.is_mounted(&dir) {
            continue;
        }
        // Also refuse to sweep if a foreign volume was mounted ABOVE `dir` (e.g. on
        // `BAYOU_HOME/shadows` or `BAYOU_HOME/checkpoints`), which changes `dir.dev()` relative to
        // `BAYOU_HOME` even though `dir` and its immediate parent share the same device ID.
        if let Some(expected_dev) = root_dev
            && fs::metadata(&dir).is_ok_and(|m| m.dev() != expected_dev)
        {
            continue;
        }
        if dir.parent().is_some_and(|p| backend.is_mounted(p)) {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if path.is_file() && !referenced.contains(&path) && !referenced.contains(&canon) {
                orphans.push(path);
            }
        }
    }
    Ok(orphans)
}

/// Strictly distinguish `NotFound` (`Ok(false)`) from permission/IO errors (`Err`).
fn file_exists_strict(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

/// Generate a globally unique 128-bit workspace instance ID that never repeats across repo
/// removal + re-initialization or across processes.
fn generate_instance_id() -> String {
    use std::io::Read;
    let mut buf = [0u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom")
        && f.read_exact(&mut buf).is_ok()
    {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    static FALLBACK_SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = FALLBACK_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{nanos:x}-{}-{seq}", std::process::id())
}

fn delete_files<B: StorageBackend>(backend: &B, files: &[PathBuf]) -> (usize, u64) {
    let mut count = 0usize;
    let mut bytes = 0u64;
    for path in files {
        bytes += backend.physical_bytes(path);
        if fs::remove_file(path).is_ok() {
            count += 1;
        }
    }
    (count, bytes)
}

fn run_shell_command(cmd: &str, cwd: &Path) -> Result<()> {
    let output = Command::new("/bin/sh")
        .args(["-c", cmd])
        .current_dir(cwd)
        .output()?;
    if !output.status.success() {
        return Err(BayouError::CommandFailed {
            cmd: cmd.to_string(),
            code: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(())
}

/// Private `0o700` temporary directory holding a throwaway inspect shadow overlay; automatically
/// cleaned up when dropped.
struct InspectScratchDir(PathBuf);

impl InspectScratchDir {
    fn new(parent: &Path) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(parent)?;
        loop {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!(".bayou-inspect-{}-{id}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
    }
}

impl Drop for InspectScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn dir_physical_bytes<B: StorageBackend>(backend: &B, root: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(root) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_dir() {
            if !backend.is_mounted(&path) {
                total = total.saturating_add(dir_physical_bytes(backend, &path));
            }
        } else if ft.is_file() {
            total = total.saturating_add(backend.physical_bytes(&path));
        }
    }
    total
}

/// Recursively detect any active mounted volume at or beneath `root`. Propagates permission/stat
/// errors conservatively so an inaccessible mount cannot be silently bypassed.
fn find_mounted_descendant<B: StorageBackend>(backend: &B, root: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(root) {
        Ok(meta) if !meta.file_type().is_dir() => return Ok(None),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    if backend.is_mounted(root) {
        return Ok(Some(root.to_path_buf()));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir()
            && let Some(mounted) = find_mounted_descendant(backend, &entry.path())?
        {
            return Ok(Some(mounted));
        }
    }
    Ok(None)
}

/// Remove a directory tree without ever descending across a filesystem mount boundary.
fn remove_dir_no_cross_mount<B: StorageBackend>(backend: &B, root: &Path) -> Result<()> {
    match fs::symlink_metadata(root) {
        Ok(meta) if !meta.file_type().is_dir() => {
            fs::remove_file(root)?;
            return Ok(());
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.into()),
    }
    if backend.is_mounted(root) {
        return Err(BayouError::Backend(format!(
            "refusing to delete across mount boundary at '{}'",
            root.display()
        )));
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_dir() {
            remove_dir_no_cross_mount(backend, &path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(root)?;
    Ok(())
}

/// Infer which registered repo to operate on from an explicit `--repo` flag or `cwd`.
pub fn resolve_repo_name(state: &BayouState, explicit: Option<&str>, cwd: &Path) -> Result<String> {
    if let Some(raw) = explicit {
        if state.repos.contains_key(raw) {
            return Ok(raw.to_string());
        }
        if let Ok(slug) = sanitize_slug(raw)
            && state.repos.contains_key(&slug)
        {
            return Ok(slug);
        }
        return Err(BayouError::RepoNotFound(raw.to_string()));
    }

    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    if let Some(ws) = state
        .workspaces
        .values()
        .find(|ws| path_starts_with_canon(&canon_cwd, &ws.mount_point))
    {
        return Ok(ws.repo.clone());
    }

    let matching_repos: Vec<(&String, usize)> = state
        .repos
        .iter()
        .filter(|(_, r)| path_starts_with_canon(&canon_cwd, &r.host_path))
        .map(|(name, r)| (name, r.host_path.as_os_str().len()))
        .collect();
    if let Some(max_len) = matching_repos.iter().map(|(_, len)| *len).max() {
        let best: Vec<&str> = matching_repos
            .iter()
            .filter(|(_, len)| *len == max_len)
            .map(|(name, _)| name.as_str())
            .collect();
        match best.as_slice() {
            [only] => return Ok((*only).to_string()),
            many => {
                return Err(BayouError::InvalidInput(format!(
                    "multiple repositories share '{}'; pass `-r <repo>` (matching: {})",
                    cwd.display(),
                    many.join(", ")
                )));
            }
        }
    }

    if let Ok(root) = git::find_repo_root(&canon_cwd) {
        let root_matches: Vec<&str> = state
            .repos
            .iter()
            .filter(|(_, r)| r.host_path == root)
            .map(|(name, _)| name.as_str())
            .collect();
        match root_matches.as_slice() {
            [only] => return Ok((*only).to_string()),
            [] => {}
            many => {
                return Err(BayouError::InvalidInput(format!(
                    "multiple repositories share '{}'; pass `-r <repo>` (matching: {})",
                    root.display(),
                    many.join(", ")
                )));
            }
        }
    }

    if state.repos.is_empty() {
        Err(BayouError::RepoNotFound(
            "no repositories initialized yet".to_string(),
        ))
    } else {
        let names: Vec<&str> = state.repos.keys().map(String::as_str).collect();
        Err(BayouError::InvalidInput(format!(
            "cannot infer repository from '{}'; pass `-r <repo>` (available: {})",
            cwd.display(),
            names.join(", ")
        )))
    }
}

/// Resolve a workspace key (`"<repo>/<id>"`) from an optional user query, repo filter, or `cwd`.
pub fn resolve_workspace_key(
    state: &BayouState,
    query: Option<&str>,
    repo_filter: Option<&str>,
    cwd: &Path,
) -> Result<String> {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());

    let Some(q) = query else {
        // If caller explicitly passed `-r <repo>`, validate it FIRST so `-r wrong` never silently
        // targets a workspace in a different repo just because CWD is inside one!
        let required_repo = if let Some(raw_repo) = repo_filter {
            Some(resolve_repo_name(state, Some(raw_repo), &canon_cwd)?)
        } else {
            None
        };
        if let Some(ws) = state
            .workspaces
            .values()
            .find(|ws| path_starts_with_canon(&canon_cwd, &ws.mount_point))
        {
            if let Some(ref expected_repo) = required_repo
                && ws.repo != *expected_repo
            {
                return Err(BayouError::InvalidInput(format!(
                    "current directory is inside workspace '{}' (repo '{}'), not repo '{}'; specify a workspace name explicitly",
                    ws.key(),
                    ws.repo,
                    expected_repo
                )));
            }
            return Ok(ws.key());
        }
        return Err(BayouError::InvalidInput(
            "not inside a bayou workspace; specify a workspace name or run `bayou ls`".to_string(),
        ));
    };

    // 1. If the caller specified `-r <repo>`, enforce that scope FIRST so `burn -r app feat/login`
    // can never accidentally match a workspace named `login` in a different repo named `feat`!
    if let Some(raw_repo) = repo_filter {
        let repo = resolve_repo_name(state, Some(raw_repo), &canon_cwd)?;
        if let Some(stripped) = q.strip_prefix(&format!("{repo}/")) {
            let exact = workspace_key(&repo, stripped);
            if state.workspaces.contains_key(&exact) {
                return Ok(exact);
            }
        }
        let key = workspace_key(&repo, q);
        if state.workspaces.contains_key(&key) {
            return Ok(key);
        }
        if let Ok(slug) = sanitize_slug(q) {
            let slug_key = workspace_key(&repo, &slug);
            if state.workspaces.contains_key(&slug_key) {
                return Ok(slug_key);
            }
        }
        if let Some(ws) = state
            .workspaces
            .values()
            .find(|ws| ws.repo == repo && ws.branch.as_deref() == Some(q))
        {
            return Ok(ws.key());
        }
        let q_path = Path::new(q);
        let q_canon = fs::canonicalize(q_path).unwrap_or_else(|_| q_path.to_path_buf());
        if let Some(ws) = state
            .workspaces
            .values()
            .find(|ws| ws.repo == repo && path_equals_canon(&q_canon, &ws.mount_point))
        {
            return Ok(ws.key());
        }
        return Err(BayouError::WorkspaceNotFound(key));
    }

    // 2. Exact key match ("repo/id").
    if state.workspaces.contains_key(q) {
        return Ok(q.to_string());
    }

    // 3. Exact mount_point path match (safe because mount paths are unique per workspace ID).
    let q_path = Path::new(q);
    let q_canon = fs::canonicalize(q_path).unwrap_or_else(|_| q_path.to_path_buf());
    if let Some(ws) = state
        .workspaces
        .values()
        .find(|ws| path_equals_canon(&q_canon, &ws.mount_point))
    {
        return Ok(ws.key());
    }

    if let Ok(inferred_repo) = resolve_repo_name(state, None, &canon_cwd) {
        let key = workspace_key(&inferred_repo, q);
        if state.workspaces.contains_key(&key) {
            return Ok(key);
        }
        if let Ok(slug) = sanitize_slug(q) {
            let slug_key = workspace_key(&inferred_repo, &slug);
            if state.workspaces.contains_key(&slug_key) {
                return Ok(slug_key);
            }
        }
    }

    let slug = sanitize_slug(q).ok();
    let matches: Vec<&WorkspaceRecord> = state
        .workspaces
        .values()
        .filter(|ws| {
            ws.id == q || slug.as_deref() == Some(ws.id.as_str()) || ws.branch.as_deref() == Some(q)
        })
        .collect();
    match matches.as_slice() {
        [only] => Ok(only.key()),
        [] => Err(BayouError::WorkspaceNotFound(q.to_string())),
        many => {
            let keys: Vec<String> = many.iter().map(|w| w.key()).collect();
            Err(BayouError::InvalidInput(format!(
                "workspace name '{q}' is ambiguous across repos; specify one of: {}",
                keys.join(", ")
            )))
        }
    }
}

fn path_starts_with_canon(path: &Path, prefix: &Path) -> bool {
    let canon_prefix = fs::canonicalize(prefix).unwrap_or_else(|_| prefix.to_path_buf());
    path.starts_with(&canon_prefix) || path.starts_with(prefix)
}

fn path_equals_canon(path: &Path, target: &Path) -> bool {
    let canon_target = fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    path == canon_target || path == target
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::AttachedVolume;
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::TempDir;

    struct MockMount {
        backing: ExpectedBacking,
        writable_shadow: Option<PathBuf>,
        read_only: bool,
    }

    #[derive(Default)]
    struct MockBackend {
        mounts: Mutex<HashMap<PathBuf, MockMount>>,
        layers: Mutex<HashMap<PathBuf, HashMap<PathBuf, Vec<u8>>>>,
        busy_pids: Mutex<HashMap<PathBuf, Vec<u32>>>,
        next_disk: Mutex<u32>,
        fail_mount_status: Mutex<bool>,
        /// Optional one-shot file write injected right before `detach` snapshots the mount,
        /// simulating a racing editor writing between mounted check and eject.
        pre_detach_write: Mutex<Option<(PathBuf, PathBuf, Vec<u8>)>>,
    }

    impl MockBackend {
        fn simulate_reboot(&self) {
            let mounts: Vec<(PathBuf, MockMount)> = self.mounts.lock().unwrap().drain().collect();
            for (mnt, info) in mounts {
                if !info.read_only {
                    let target = info.writable_shadow.unwrap_or(info.backing.base_image);
                    let snap = Self::snapshot_dir(&mnt).expect("snapshot_dir");
                    self.layers.lock().unwrap().insert(target, snap);
                }
                let _ = fs::remove_dir_all(&mnt);
            }
        }

        fn mount_foreign(&self, mount_point: &Path, fake_base: PathBuf, fake_shadow: PathBuf) {
            fs::create_dir_all(mount_point).unwrap();
            self.mounts.lock().unwrap().insert(
                mount_point.to_path_buf(),
                MockMount {
                    backing: ExpectedBacking::workspace(fake_base, fake_shadow.clone()),
                    writable_shadow: Some(fake_shadow),
                    read_only: false,
                },
            );
        }

        fn snapshot_dir(root: &Path) -> Result<HashMap<PathBuf, Vec<u8>>> {
            let mut files = HashMap::new();
            fn walk(base: &Path, cur: &Path, out: &mut HashMap<PathBuf, Vec<u8>>) -> Result<()> {
                for entry in fs::read_dir(cur)? {
                    let entry = entry?;
                    let path = entry.path();
                    if entry.file_type()?.is_dir() {
                        walk(base, &path, out)?;
                    } else {
                        let rel = path.strip_prefix(base).unwrap().to_path_buf();
                        let bytes = fs::read(&path).map_err(|e| {
                            BayouError::State(format!("snapshot read {}: {e}", path.display()))
                        })?;
                        out.insert(rel, bytes);
                    }
                }
                Ok(())
            }
            if root.exists() {
                walk(root, root, &mut files)?;
            }
            Ok(files)
        }

        fn write_tree(root: &Path, files: &HashMap<PathBuf, Vec<u8>>) -> Result<()> {
            fs::create_dir_all(root)?;
            for (rel, bytes) in files {
                let dst = root.join(rel);
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&dst, bytes)?;
            }
            Ok(())
        }
    }

    impl StorageBackend for MockBackend {
        fn check_support(&self) -> Result<()> {
            Ok(())
        }

        fn create_blank_image(&self, image_path: &Path, _size: &str, _vol: &str) -> Result<()> {
            if let Some(p) = image_path.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(image_path, b"mock-asif")?;
            self.layers
                .lock()
                .unwrap()
                .insert(image_path.to_path_buf(), HashMap::new());
            Ok(())
        }

        fn seed_directory(&self, src: &Path, dst: &Path, excludes: &[String]) -> Result<()> {
            let mut files = Self::snapshot_dir(src)?;
            files.retain(|rel, _| {
                let top = rel.components().next().map(|c| c.as_os_str());
                top != Some(std::ffi::OsStr::new(".git"))
                    && !excludes.iter().any(|e| rel.starts_with(e))
            });
            Self::write_tree(dst, &files)?;
            fs::write(dst.join(".metadata_never_index"), "")?;
            Ok(())
        }

        fn attach(&self, spec: &AttachSpec) -> Result<AttachedVolume> {
            fs::create_dir_all(&spec.mount_point)?;
            let layers = self.layers.lock().unwrap();
            let mut merged = layers.get(&spec.base_image).cloned().unwrap_or_default();
            for ro in &spec.readonly_shadows {
                if let Some(delta) = layers.get(ro) {
                    merged.extend(delta.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            if !spec.read_only
                && let Some(ref w) = spec.writable_shadow
            {
                if let Some(p) = w.parent() {
                    fs::create_dir_all(p)?;
                }
                if !w.exists() {
                    fs::write(w, b"mock-shadow")?;
                }
                if let Some(delta) = layers.get(w) {
                    merged.extend(delta.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            drop(layers);
            Self::write_tree(&spec.mount_point, &merged)?;

            let mut next = self.next_disk.lock().unwrap();
            *next += 1;
            let dev = format!("/dev/mockdisk{}", *next);
            self.mounts.lock().unwrap().insert(
                spec.mount_point.clone(),
                MockMount {
                    backing: ExpectedBacking::from_attach_spec(spec),
                    writable_shadow: spec.writable_shadow.clone(),
                    read_only: spec.read_only,
                },
            );
            Ok(AttachedVolume {
                device: dev,
                mount_point: spec.mount_point.clone(),
            })
        }

        fn detach(
            &self,
            expected: &ExpectedBacking,
            mount_point: &Path,
            _kill_open_processes: bool,
            _force: bool,
        ) -> Result<()> {
            let mut mounts = self.mounts.lock().unwrap();
            if let Some(current) = mounts.get(mount_point)
                && &current.backing != expected
            {
                return Err(BayouError::Backend(format!(
                    "mock refusing to detach {}: foreign backing mounted",
                    mount_point.display()
                )));
            }
            let entry = mounts.remove(mount_point);
            drop(mounts);
            if let Some(mount) = entry
                && !mount.read_only
            {
                if let Some((target_mnt, rel_file, data)) =
                    self.pre_detach_write.lock().unwrap().take()
                {
                    if target_mnt == mount_point {
                        fs::write(mount_point.join(rel_file), data)?;
                    } else {
                        *self.pre_detach_write.lock().unwrap() = Some((target_mnt, rel_file, data));
                    }
                }
                let target = mount.writable_shadow.unwrap_or(mount.backing.base_image);
                let snap = Self::snapshot_dir(mount_point)?;
                self.layers.lock().unwrap().insert(target, snap);
            }
            let _ = fs::remove_dir_all(mount_point);
            Ok(())
        }

        fn compact(&self, base_image: &Path, shadows: &[PathBuf], dest_image: &Path) -> Result<()> {
            if let Some(p) = dest_image.parent() {
                fs::create_dir_all(p)?;
            }
            fs::write(dest_image, b"mock-compacted-asif")?;
            let mut layers = self.layers.lock().unwrap();
            let mut merged = layers.get(base_image).cloned().unwrap_or_default();
            for s in shadows {
                if let Some(delta) = layers.get(s) {
                    merged.extend(delta.iter().map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            layers.insert(dest_image.to_path_buf(), merged);
            Ok(())
        }

        fn clone_backing_file(&self, src: &Path, dst: &Path) -> Result<()> {
            if let Some(p) = dst.parent() {
                fs::create_dir_all(p)?;
            }
            fs::copy(src, dst)?;
            let mut layers = self.layers.lock().unwrap();
            if let Some(snap) = layers.get(src).cloned() {
                layers.insert(dst.to_path_buf(), snap);
            }
            Ok(())
        }

        fn is_mounted(&self, mount_point: &Path) -> bool {
            self.mounts.lock().unwrap().contains_key(mount_point)
        }

        fn mount_status(
            &self,
            mount_point: &Path,
            expected: &ExpectedBacking,
        ) -> Result<MountStatus> {
            if *self.fail_mount_status.lock().unwrap() {
                return Err(BayouError::Backend("simulated hdiutil failure".into()));
            }
            match self.mounts.lock().unwrap().get(mount_point) {
                None => Ok(MountStatus::NotMounted),
                Some(m) if &m.backing == expected => Ok(MountStatus::MountedExpected),
                Some(_) => Ok(MountStatus::MountedForeign),
            }
        }

        fn open_processes(&self, mount_point: &Path) -> Vec<u32> {
            self.busy_pids
                .lock()
                .unwrap()
                .get(mount_point)
                .cloned()
                .unwrap_or_default()
        }

        fn physical_bytes(&self, path: &Path) -> u64 {
            if path.exists() { 4096 } else { 0 }
        }

        fn exclude_from_backups(&self, _root: &Path) {}
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap();
        assert!(status.success(), "git {:?} failed", args);
    }

    fn setup_host_with_remote(tmp: &Path) -> (PathBuf, PathBuf) {
        let remote = tmp.join("origin.git");
        fs::create_dir_all(&remote).unwrap();
        run_git(&remote, &["init", "--bare", "-b", "main"]);

        let host = tmp.join("monorepo");
        fs::create_dir_all(host.join("node_modules/pkg")).unwrap();
        run_git(&host, &["init", "-b", "main"]);
        run_git(&host, &["config", "user.name", "Test"]);
        run_git(&host, &["config", "user.email", "test@bayou.local"]);
        fs::write(host.join("app.ts"), "export const v = 1;\n").unwrap();
        fs::write(host.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(host.join("node_modules/pkg/index.js"), "warm-dep\n").unwrap();
        run_git(&host, &["add", "."]);
        run_git(&host, &["commit", "-q", "-m", "v1"]);
        run_git(
            &host,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&host, &["push", "-q", "-u", "origin", "main"]);
        (host, remote)
    }

    #[test]
    fn reboot_preserves_unmounted_work_and_allows_resume_and_save() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("feat/login".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        assert_eq!(ws.workspace.id, "feat-login");
        assert_eq!(ws.workspace.branch.as_deref(), Some("feat/login"));
        assert!(ws.workspace.mount_point.ends_with("feat-login"));

        // Commit work in workspace, then simulate reboot (all mounts disappear!)
        fs::write(
            ws.workspace.mount_point.join("app.ts"),
            "export const v = 99;\n",
        )
        .unwrap();
        run_git(&ws.workspace.mount_point, &["add", "app.ts"]);
        run_git(
            &ws.workspace.mount_point,
            &["commit", "-q", "-m", "important work"],
        );
        engine.backend.simulate_reboot();

        // 1. GC MUST preserve unmounted workspace with shadow intact!
        let gc_res = engine.gc(false, false).unwrap();
        assert!(gc_res.stale_workspaces_removed.is_empty());
        assert_eq!(
            gc_res.unmounted_workspaces_preserved,
            vec!["monorepo/feat-login"]
        );
        assert!(ws.workspace.shadow_path.exists());

        // 2. Ordinary burn without --force MUST refuse (re-attaches RO, detects unpushed commit!)
        let burn_err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat-login".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(
            matches!(burn_err, BayouError::DirtyWorkspace { .. }),
            "expected DirtyWorkspace, got: {burn_err:?}"
        );
        assert!(ws.workspace.shadow_path.exists());

        // 3. `burn --save recovered` on an unmounted workspace MUST recover the commit!
        let saved = engine
            .burn_workspace(BurnOptions {
                target: Some("feat-login".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("recovered".into()),
                expected_instance_id: None,
            })
            .unwrap();
        assert_eq!(saved.saved_branch.as_deref(), Some("recovered"));
        assert!(saved.saved_commit.is_some());
        assert!(git::resolve_ref(&host, "refs/heads/recovered").is_ok());
    }

    #[test]
    fn case_alias_init_cannot_delete_existing_repo_base() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        let init = engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: Some("Sample".into()),
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        assert_eq!(init.repo.name, "sample");
        let base_path = init.repo.active_generation().unwrap().base_image.clone();
        assert!(base_path.exists());

        let dup = engine.init_repo(InitOptions {
            repo_path: host,
            name: Some("SAMPLE".into()),
            size: None,
            warm_cmd: None,
            remote: None,
        });
        assert!(matches!(dup, Err(BayouError::RepoAlreadyExists(_))));
        assert!(
            base_path.exists(),
            "existing base image must never be deleted"
        );
    }

    #[test]
    fn busy_mount_refuses_ordinary_burn_until_forced() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("active".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();

        engine
            .backend
            .busy_pids
            .lock()
            .unwrap()
            .insert(ws.workspace.mount_point.clone(), vec![4242]);

        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("active".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::BusyWorkspace { .. }));

        // Forced burn succeeds
        engine
            .burn_workspace(BurnOptions {
                target: Some("active".into()),
                repo: None,
                cwd: host,
                force: true,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();
    }

    #[test]
    fn full_engine_lifecycle_sync_compaction_and_gc() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        // Dirty host before init -> base image must still be pristine HEAD!
        fs::write(host.join("app.ts"), "HOST UNCOMMITTED WIP\n").unwrap();

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        let init = engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        assert_eq!(init.repo.name, "monorepo");

        let ws0 = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("fix-a".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        assert_eq!(ws0.workspace.slot, 0);
        // Must have clean v1 (NOT host's uncommitted WIP!) + warm node_modules
        assert_eq!(
            fs::read_to_string(ws0.workspace.mount_point.join("app.ts")).unwrap(),
            "export const v = 1;\n"
        );
        assert!(
            ws0.workspace
                .mount_point
                .join("node_modules/pkg/index.js")
                .exists()
        );

        // Push & clean burn
        fs::write(
            ws0.workspace.mount_point.join("app.ts"),
            "export const v = 2;\n",
        )
        .unwrap();
        run_git(&ws0.workspace.mount_point, &["add", "app.ts"]);
        run_git(&ws0.workspace.mount_point, &["commit", "-q", "-m", "pr"]);
        let pushed = engine
            .push_workspace(PushOptions {
                target: Some("fix-a".into()),
                repo: None,
                cwd: host.clone(),
                branch: None,
                force_with_lease: false,
            })
            .unwrap();
        assert_eq!(pushed.branch, "fix-a");

        engine
            .burn_workspace(BurnOptions {
                target: Some("fix-a".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();

        // Sync stacking + compaction
        fs::write(
            tmp.path().join("config.toml"),
            "[repos.monorepo]\nmax_sync_depth = 2\n",
        )
        .unwrap();
        run_git(&host, &["checkout", "--", "app.ts"]);
        fs::write(host.join("app.ts"), "export const v = 10;\n").unwrap();
        run_git(&host, &["add", "app.ts"]);
        run_git(&host, &["commit", "-q", "-m", "upstream v10"]);
        run_git(&host, &["push", "-q", "origin", "main"]);
        let s1 = engine
            .sync_repo(SyncOptions {
                repo: None,
                cwd: host.clone(),
                branch: None,
                no_compact: false,
                force_warm: false,
            })
            .unwrap();
        assert!(s1.updated && !s1.compacted && s1.sync_depth == 1);

        fs::write(host.join("app.ts"), "export const v = 11;\n").unwrap();
        run_git(&host, &["add", "app.ts"]);
        run_git(&host, &["commit", "-q", "-m", "upstream v11"]);
        run_git(&host, &["push", "-q", "origin", "main"]);
        let s2 = engine
            .sync_repo(SyncOptions {
                repo: None,
                cwd: host.clone(),
                branch: None,
                no_compact: false,
                force_warm: false,
            })
            .unwrap();
        assert!(s2.updated && s2.compacted && s2.sync_depth == 0);

        let orphan = engine
            .paths
            .repo_shadows_dir("monorepo")
            .join("orphan.shadow");
        fs::write(&orphan, b"stale").unwrap();
        let gc = engine.gc(false, false).unwrap();
        assert_eq!(gc.orphan_files_removed, vec![orphan.clone()]);
        assert!(!orphan.exists());
    }

    fn git_output(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn burn_save_protects_stashes_side_branches_and_tags() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("feat/guard".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();

        // Commit on HEAD, plus a stash on a clean working tree.
        fs::write(mnt.join("app.ts"), "export const v = 2;\n").unwrap();
        run_git(&mnt, &["add", "app.ts"]);
        run_git(&mnt, &["commit", "-q", "-m", "head work"]);
        let head_sha = git_output(&mnt, &["rev-parse", "HEAD"]);
        fs::write(mnt.join("app.ts"), "export const v = 3;\n").unwrap();
        run_git(&mnt, &["stash", "push", "-q", "-m", "wip stash"]);

        // Mounted `burn --save` MUST refuse when a stash exists.
        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-head".into()),
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::DirtyWorkspace { .. }));

        // Unmounted `burn --save` MUST also refuse when a stash exists.
        engine.backend.simulate_reboot();
        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-head".into()),
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::DirtyWorkspace { .. }));

        // Resume, drop stash, add a side branch commit, switch back to feat/guard.
        engine
            .resume_workspace(Some("feat/guard"), None, &host)
            .unwrap();
        run_git(&mnt, &["stash", "drop", "-q"]);
        run_git(&mnt, &["checkout", "-q", "-b", "side-exp"]);
        fs::write(mnt.join("side.txt"), "side\n").unwrap();
        run_git(&mnt, &["add", "side.txt"]);
        run_git(&mnt, &["commit", "-q", "-m", "side commit"]);
        run_git(&mnt, &["checkout", "-q", "feat/guard"]);

        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-head".into()),
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::DirtyWorkspace { .. }));

        // Delete side branch, create a tag-only detached commit, switch back to feat/guard.
        run_git(&mnt, &["branch", "-D", "side-exp"]);
        run_git(&mnt, &["checkout", "-q", "--detach"]);
        fs::write(mnt.join("tagged.txt"), "tagged\n").unwrap();
        run_git(&mnt, &["add", "tagged.txt"]);
        run_git(&mnt, &["commit", "-q", "-m", "tag-only work"]);
        run_git(&mnt, &["tag", "keep-tag"]);
        run_git(&mnt, &["checkout", "-q", "feat/guard"]);
        // Push HEAD so only the tag-only commit remains unpushed.
        engine
            .push_workspace(PushOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                branch: None,
                force_with_lease: false,
            })
            .unwrap();

        // Ordinary burn AND `burn --save` MUST both protect the tag-only commit!
        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::DirtyWorkspace { .. }));

        let err = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-head".into()),
                expected_instance_id: None,
            })
            .unwrap_err();
        assert!(matches!(err, BayouError::DirtyWorkspace { .. }));

        // Explicit `--force` with `--save` saves HEAD and burns cleanly.
        let burned = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/guard".into()),
                repo: None,
                cwd: host.clone(),
                force: true,
                save_branch: Some("saved-head".into()),
                expected_instance_id: None,
            })
            .unwrap();
        assert_eq!(burned.saved_commit.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            git_output(&host, &["rev-parse", "refs/heads/saved-head"]),
            head_sha
        );
    }

    #[test]
    fn separate_relative_pushurl_publishes_to_push_repo() {
        let tmp = TempDir::new().unwrap();
        let (host, fetch_remote) = setup_host_with_remote(tmp.path());
        let push_remote = tmp.path().join("push.git");
        fs::create_dir_all(&push_remote).unwrap();
        run_git(&push_remote, &["init", "--bare", "-b", "main"]);
        // Configure a host-relative pushurl (`../push.git`) distinct from fetch URL (`origin.git`).
        run_git(
            &host,
            &["remote", "set-url", "--push", "origin", "../push.git"],
        );

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("feat/push-dest".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();
        fs::write(mnt.join("app.ts"), "export const v = 42;\n").unwrap();
        run_git(&mnt, &["add", "app.ts"]);
        run_git(&mnt, &["commit", "-q", "-m", "push to pushurl"]);
        let expected_sha = git_output(&mnt, &["rev-parse", "HEAD"]);

        engine
            .push_workspace(PushOptions {
                target: Some("feat/push-dest".into()),
                repo: None,
                cwd: host.clone(),
                branch: None,
                force_with_lease: false,
            })
            .unwrap();

        // Branch MUST exist at expected_sha in push_remote and NOT exist in fetch_remote!
        assert_eq!(
            git_output(&push_remote, &["rev-parse", "refs/heads/feat/push-dest"]),
            expected_sha
        );
        let fetch_has_branch = Command::new("git")
            .arg("-C")
            .arg(&fetch_remote)
            .args(["rev-parse", "--verify", "refs/heads/feat/push-dest"])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap()
            .status
            .success();
        assert!(!fetch_has_branch);
    }

    #[test]
    fn explicit_repo_filter_prevents_cross_repo_slash_collision() {
        let tmp = TempDir::new().unwrap();
        let app_dir = tmp.path().join("app");
        let feat_dir = tmp.path().join("feat");
        for dir in [&app_dir, &feat_dir] {
            fs::create_dir_all(dir).unwrap();
            run_git(dir, &["init", "-b", "main"]);
            run_git(dir, &["config", "user.name", "Test"]);
            run_git(dir, &["config", "user.email", "test@bayou.local"]);
            fs::write(dir.join("f.txt"), "init\n").unwrap();
            run_git(dir, &["add", "."]);
            run_git(dir, &["commit", "-q", "-m", "init"]);
        }

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        for (dir, name) in [(&app_dir, "app"), (&feat_dir, "feat")] {
            engine
                .init_repo(InitOptions {
                    repo_path: dir.clone(),
                    name: Some(name.into()),
                    size: None,
                    warm_cmd: None,
                    remote: None,
                })
                .unwrap();
        }

        engine
            .create_workspace(CreateWorkspaceOptions {
                repo: Some("app".into()),
                cwd: app_dir.clone(),
                name: Some("feat/login".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        engine
            .create_workspace(CreateWorkspaceOptions {
                repo: Some("feat".into()),
                cwd: feat_dir.clone(),
                name: Some("login".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();

        let burned = engine
            .burn_workspace(BurnOptions {
                target: Some("feat/login".into()),
                repo: Some("app".into()),
                cwd: tmp.path().to_path_buf(),
                force: true,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();
        assert_eq!(burned.workspace_key, "app/feat-login");
        let remaining = engine.list_workspaces(None, true).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, "feat/login");
    }

    #[test]
    fn burn_force_discards_corrupted_git_head_and_refuses_foreign_mount() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        // 1. Corrupted `.git/HEAD` can still be force-burned.
        let ws1 = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("broken-git".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        fs::write(ws1.workspace.mount_point.join(".git/HEAD"), "garbage\n").unwrap();
        assert!(
            engine
                .burn_workspace(BurnOptions {
                    target: Some("broken-git".into()),
                    repo: None,
                    cwd: host.clone(),
                    force: false,
                    save_branch: None,
                    expected_instance_id: None,
                })
                .is_err()
        );
        engine
            .burn_workspace(BurnOptions {
                target: Some("broken-git".into()),
                repo: None,
                cwd: host.clone(),
                force: true,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();

        // 2. Foreign volume mounted at an ejected workspace path is refused by burn/fork/push/resume
        // AND preserved untouched by gc!
        let ws2 = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("swap-test".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        engine.backend.simulate_reboot();
        engine.backend.mount_foreign(
            &ws2.workspace.mount_point,
            tmp.path().join("stranger.asif"),
            tmp.path().join("stranger.shadow"),
        );

        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("swap-test".into()),
                repo: None,
                cwd: host.clone(),
                force: true,
                save_branch: None,
                expected_instance_id: None,
            }),
            Err(BayouError::Backend(_))
        ));
        assert!(matches!(
            engine.resume_workspace(Some("swap-test"), None, &host),
            Err(BayouError::Backend(_))
        ));
        assert!(matches!(
            engine.push_workspace(PushOptions {
                target: Some("swap-test".into()),
                repo: None,
                cwd: host.clone(),
                branch: None,
                force_with_lease: false,
            }),
            Err(BayouError::Backend(_))
        ));
        assert!(matches!(
            engine.fork_workspace(ForkOptions {
                source: Some("swap-test".into()),
                repo: None,
                cwd: host.clone(),
                new_name: Some("child".into()),
            }),
            Err(BayouError::Backend(_))
        ));
        let gc = engine.gc(false, true).unwrap();
        assert!(
            gc.unmounted_workspaces_preserved
                .contains(&"monorepo/swap-test".to_string())
        );
        assert!(ws2.workspace.shadow_path.exists());
    }

    #[test]
    fn gc_skips_in_progress_files_while_repo_lock_is_held() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let pending_shadow = engine.paths.sync_shadow_path("monorepo", "sync-99");
        let pending_index = engine.paths.index_path("monorepo", "sync-99");
        fs::write(&pending_shadow, b"in-flight").unwrap();
        fs::write(&pending_index, b"in-flight").unwrap();

        // While repo lock is held (simulating live `sync`), GC must NOT touch the repo's files.
        let lock = engine.store().lock_repo("monorepo").unwrap();
        let gc_during = engine.gc(false, false).unwrap();
        assert!(gc_during.orphan_files_removed.is_empty());
        assert!(pending_shadow.exists());
        assert!(pending_index.exists());
        drop(lock);

        // Once lock is released, genuine orphans are swept cleanly.
        let gc_after = engine.gc(false, false).unwrap();
        assert_eq!(gc_after.orphan_files_removed.len(), 2);
        assert!(!pending_shadow.exists());
        assert!(!pending_index.exists());
    }

    #[test]
    fn sha256_repository_full_lifecycle_works() {
        let tmp = TempDir::new().unwrap();
        let remote = tmp.path().join("origin256.git");
        let host = tmp.path().join("repo256");
        fs::create_dir_all(&remote).unwrap();
        fs::create_dir_all(&host).unwrap();
        run_git(
            &remote,
            &["init", "--bare", "--object-format=sha256", "-b", "main"],
        );
        run_git(&host, &["init", "--object-format=sha256", "-b", "main"]);
        run_git(&host, &["config", "user.name", "Test"]);
        run_git(&host, &["config", "user.email", "test@bayou.local"]);
        fs::write(host.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        run_git(&host, &["add", "."]);
        run_git(&host, &["commit", "-q", "-m", "init sha256"]);
        run_git(
            &host,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&host, &["push", "-q", "-u", "origin", "main"]);

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        let init = engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        assert_eq!(init.repo.object_format, "sha256");

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("feat/sha256".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();
        fs::write(mnt.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        run_git(&mnt, &["add", "lib.rs"]);
        run_git(&mnt, &["commit", "-q", "-m", "sha256 change"]);
        let expected_sha = git_output(&mnt, &["rev-parse", "HEAD"]);
        assert_eq!(expected_sha.len(), 64);

        engine
            .push_workspace(PushOptions {
                target: Some("feat/sha256".into()),
                repo: None,
                cwd: host.clone(),
                branch: None,
                force_with_lease: false,
            })
            .unwrap();
        assert_eq!(
            git_output(&remote, &["rev-parse", "refs/heads/feat/sha256"]),
            expected_sha
        );

        engine
            .burn_workspace(BurnOptions {
                target: Some("feat/sha256".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();
    }

    #[test]
    fn strict_burn_catches_assume_unchanged_expired_stash_notes_and_late_write() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("hardened".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();

        // 1. `assume-unchanged` modified tracked file MUST block ordinary burn!
        run_git(&mnt, &["update-index", "--assume-unchanged", "app.ts"]);
        fs::write(mnt.join("app.ts"), "export const v = 999;\n").unwrap();
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        // Restore file & clear assume-unchanged.
        fs::write(mnt.join("app.ts"), "export const v = 1;\n").unwrap();
        run_git(&mnt, &["update-index", "--no-assume-unchanged", "app.ts"]);

        // 2. Stash with EXPIRED reflog (`refs/stash` still exists!) MUST block burn AND burn --save!
        fs::write(mnt.join("app.ts"), "export const v = 2;\n").unwrap();
        run_git(&mnt, &["stash", "push", "-q", "-m", "expiring"]);
        run_git(&mnt, &["reflog", "expire", "--expire=now", "--all"]);
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-after-stash".into()),
                expected_instance_id: None,
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["update-ref", "-d", "refs/stash"]);

        // 3. Git notes (`refs/notes/commits`) MUST block burn AND burn --save!
        run_git(&mnt, &["notes", "add", "-m", "important review note"]);
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: Some("saved-after-note".into()),
                expected_instance_id: None,
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["update-ref", "-d", "refs/notes/commits"]);

        // 4. Late write arriving AFTER mounted check but BEFORE eject completes MUST be caught by
        // frozen read-only verification and leave the workspace re-mounted with the edit intact!
        *engine.backend.pre_detach_write.lock().unwrap() = Some((
            mnt.clone(),
            PathBuf::from("late-edit.txt"),
            b"do-not-lose-me\n".to_vec(),
        ));
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host.clone(),
                force: false,
                save_branch: None,
                expected_instance_id: None,
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(engine.backend.pre_detach_write.lock().unwrap().is_none());
        assert!(engine.backend.is_mounted(&mnt));
        assert_eq!(
            fs::read_to_string(mnt.join("late-edit.txt")).unwrap(),
            "do-not-lose-me\n"
        );
        assert!(ws.workspace.shadow_path.exists());
        fs::remove_file(mnt.join("late-edit.txt")).unwrap();

        // 5. Explicit `-r <other-repo>` with omitted target inside workspace MUST fail!
        assert!(
            engine
                .burn_workspace(BurnOptions {
                    target: None,
                    repo: Some("nowhere".into()),
                    cwd: mnt.clone(),
                    force: true,
                    save_branch: None,
                    expected_instance_id: None,
                })
                .is_err()
        );
        assert!(engine.backend.is_mounted(&mnt));

        // 6. When `mount_status` fails, `gc --prune-unmounted` MUST preserve workspace + shadow!
        *engine.backend.fail_mount_status.lock().unwrap() = true;
        let gc = engine.gc(false, true).unwrap();
        assert!(
            gc.unmounted_workspaces_preserved
                .contains(&"monorepo/hardened".to_string())
        );
        assert!(ws.workspace.shadow_path.exists());
        *engine.backend.fail_mount_status.lock().unwrap() = false;

        // Clean burn succeeds once everything is clean.
        engine
            .burn_workspace(BurnOptions {
                target: Some("hardened".into()),
                repo: None,
                cwd: host,
                force: false,
                save_branch: None,
                expected_instance_id: None,
            })
            .unwrap();
    }

    #[test]
    fn fork_rolls_back_on_branch_conflict_and_isolates_replacement_shadow_namespace() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let parent = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("topic/one".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();

        // Forking `topic/one` as `topic` hits a Git ref D/F conflict (`refs/heads/topic/one` vs
        // `refs/heads/topic`). Fork MUST fail cleanly without creating a misbranched child!
        assert!(
            engine
                .fork_workspace(ForkOptions {
                    source: Some("topic/one".into()),
                    repo: None,
                    cwd: host.clone(),
                    new_name: Some("topic".into()),
                })
                .is_err()
        );
        let workspaces = engine.list_workspaces(None, true).unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].key, "monorepo/topic-one");

        // Valid fork succeeds and places parent's replacement writable shadow inside checkpoints/,
        // NEVER in user-named shadows/!
        let child = engine
            .fork_workspace(ForkOptions {
                source: Some("topic/one".into()),
                repo: None,
                cwd: host.clone(),
                new_name: Some("topic/two".into()),
            })
            .unwrap();
        assert_eq!(
            git_output(
                &child.workspace.mount_point,
                &["symbolic-ref", "--short", "HEAD"]
            ),
            "topic/two"
        );
        let state = engine.store().load_readonly().unwrap();
        let updated_parent = state.workspaces.get("monorepo/topic-one").unwrap();
        assert!(
            updated_parent
                .shadow_path
                .starts_with(engine.paths.repo_checkpoints_dir("monorepo")),
            "expected replacement shadow in checkpoints dir, got {:?}",
            updated_parent.shadow_path
        );
        assert_ne!(updated_parent.shadow_path, parent.workspace.shadow_path);
    }

    #[test]
    fn multiple_pushurls_publish_to_all_configured_push_destinations() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let push1 = tmp.path().join("push1.git");
        let push2 = tmp.path().join("push2.git");
        for p in [&push1, &push2] {
            fs::create_dir_all(p).unwrap();
            run_git(p, &["init", "--bare", "-b", "main"]);
        }
        run_git(
            &host,
            &[
                "remote",
                "set-url",
                "--push",
                "--add",
                "origin",
                "../push1.git",
            ],
        );
        run_git(
            &host,
            &[
                "remote",
                "set-url",
                "--push",
                "--add",
                "origin",
                "../push2.git",
            ],
        );

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("feat/multi-push".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();
        fs::write(mnt.join("app.ts"), "export const v = 55;\n").unwrap();
        run_git(&mnt, &["add", "app.ts"]);
        run_git(&mnt, &["commit", "-q", "-m", "multi push"]);
        let expected_sha = git_output(&mnt, &["rev-parse", "HEAD"]);

        engine
            .push_workspace(PushOptions {
                target: Some("feat/multi-push".into()),
                repo: None,
                cwd: host,
                branch: None,
                force_with_lease: false,
            })
            .unwrap();
        assert_eq!(
            git_output(&push1, &["rev-parse", "refs/heads/feat/multi-push"]),
            expected_sha
        );
        assert_eq!(
            git_output(&push2, &["rev-parse", "refs/heads/feat/multi-push"]),
            expected_sha
        );
    }

    #[test]
    fn burn_protects_annotated_tags_submodules_colon_files_and_run_instance_identity() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        // Add a tracked filename starting with `:` so assume-unchanged verification proves
        // pathspec magic cannot skip it.
        fs::write(host.join(":colon.txt"), "orig\n").unwrap();
        run_git(&host, &["add", "--", "./:colon.txt"]);
        run_git(&host, &["commit", "-q", "-m", "add colon file"]);
        run_git(&host, &["push", "-q", "origin", "main"]);

        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());
        engine
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();

        let ws = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("round4".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws.workspace.mount_point.clone();

        // 1. Annotated tag on base_commit MUST block ordinary burn AND burn --save!
        run_git(&mnt, &["tag", "-a", "v1.0-local", "-m", "release notes"]);
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                save_branch: Some("saved-tag".into()),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["tag", "-d", "v1.0-local"]);

        // 2. Colon-prefixed tracked file marked `assume-unchanged` and edited MUST block burn!
        run_git(
            &mnt,
            &["update-index", "--assume-unchanged", "--", ":colon.txt"],
        );
        fs::write(mnt.join(":colon.txt"), "edited\n").unwrap();
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::write(mnt.join(":colon.txt"), "orig\n").unwrap();
        run_git(
            &mnt,
            &["update-index", "--no-assume-unchanged", "--", ":colon.txt"],
        );

        // 3. Initialized submodule under `.git/modules`, in-progress rebase autostash, and linked
        // worktrees under `.git/worktrees` MUST all block burn AND burn --save!
        fs::create_dir_all(mnt.join(".git/modules/sub")).unwrap();
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::remove_dir_all(mnt.join(".git/modules")).unwrap();

        fs::create_dir_all(mnt.join(".git/rebase-merge")).unwrap();
        fs::write(mnt.join(".git/rebase-merge/autostash"), "deadbeef\n").unwrap();
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                save_branch: Some("saved-rebase".into()),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::remove_dir_all(mnt.join(".git/rebase-merge")).unwrap();

        let ext_wt = tmp.path().join("linked-wt");
        run_git(
            &mnt,
            &["worktree", "add", "--detach", ext_wt.to_str().unwrap()],
        );
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(
            &mnt,
            &["worktree", "remove", "--force", ext_wt.to_str().unwrap()],
        );

        // Embedded nested Git repository (mode 160000 gitlink with inner `.git`, no `.gitmodules`)
        // MUST block both ordinary burn and `burn --save`!
        let vendor = mnt.join("vendor");
        fs::create_dir_all(&vendor).unwrap();
        run_git(&vendor, &["init", "-b", "main"]);
        run_git(&vendor, &["config", "user.name", "Test"]);
        run_git(&vendor, &["config", "user.email", "test@bayou.local"]);
        fs::write(vendor.join("mod.rs"), "pub fn inner() {}\n").unwrap();
        run_git(&vendor, &["add", "."]);
        run_git(&vendor, &["commit", "-q", "-m", "inner commit"]);
        run_git(&mnt, &["add", "vendor"]);
        run_git(&mnt, &["commit", "-q", "-m", "add embedded repo"]);
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                save_branch: Some("saved-nested".into()),
                ..Default::default()
            }),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["reset", "--hard", "HEAD~1"]);
        fs::remove_dir_all(&vendor).unwrap();

        // 4. Stale `expected_instance_id` (simulating delayed `bayou run --force` cleanup after a
        // workspace was burned and recreated with the same name) MUST NOT burn the replacement!
        let old_instance_id = ws.workspace.instance_id.clone();
        engine
            .burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                expected_instance_id: Some(old_instance_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let replacement = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("round4".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        assert_ne!(replacement.workspace.instance_id, old_instance_id);
        assert!(matches!(
            engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host.clone(),
                force: true,
                expected_instance_id: Some(old_instance_id),
                ..Default::default()
            }),
            Err(BayouError::WorkspaceNotFound(_))
        ));
        assert!(
            engine
                .backend
                .is_mounted(&replacement.workspace.mount_point)
        );

        // Clean up replacement, then mount a foreign volume under `mounts/monorepo/foreign` with
        // ZERO registered workspaces -> `repos remove` MUST refuse and preserve foreign files!
        engine
            .burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: host,
                force: true,
                ..Default::default()
            })
            .unwrap();
        let foreign_mnt = engine.paths.repo_mounts_dir("monorepo").join("foreign");
        engine.backend.mount_foreign(
            &foreign_mnt,
            tmp.path().join("stranger.asif"),
            tmp.path().join("stranger.shadow"),
        );
        fs::write(foreign_mnt.join("precious.txt"), "keep-me\n").unwrap();
        assert!(matches!(
            engine.remove_repo("monorepo", false),
            Err(BayouError::Backend(_))
        ));
        assert_eq!(
            fs::read_to_string(foreign_mnt.join("precious.txt")).unwrap(),
            "keep-me\n"
        );
    }

    #[test]
    fn burn_save_preserves_local_lfs_objects_and_aliased_host_repos_require_explicit_repo() {
        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let paths = BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
        let engine = BayouEngine::new(paths, MockBackend::default());

        // Register TWO bayou repos (`alpha` and `beta`) backed by the same host directory.
        for name in ["alpha", "beta"] {
            engine
                .init_repo(InitOptions {
                    repo_path: host.clone(),
                    name: Some(name.into()),
                    size: None,
                    warm_cmd: None,
                    remote: None,
                })
                .unwrap();
        }

        // From `host`, repo inference MUST reject ambiguity rather than silently picking `beta`.
        let state = engine.store().load_readonly().unwrap();
        assert!(matches!(
            resolve_repo_name(&state, None, &host),
            Err(BayouError::InvalidInput(_))
        ));

        let ws_alpha = engine
            .create_workspace(CreateWorkspaceOptions {
                repo: Some("alpha".into()),
                cwd: host.clone(),
                name: Some("worker".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let mnt = ws_alpha.workspace.mount_point.clone();

        // From inside `alpha/worker`, repo inference unambiguously selects `alpha`.
        let state = engine.store().load_readonly().unwrap();
        assert_eq!(resolve_repo_name(&state, None, &mnt).unwrap(), "alpha");

        // Simulate an ABSOLUTE `lfs.storage` pointing inside the workspace's original mount path
        // (which moves to `.inspect-*` during frozen burn-save verification) AND verify rebase works!
        let abs_ws_lfs = mnt.join(".git/custom-abs-lfs");
        run_git(
            &mnt,
            &["config", "lfs.storage", abs_ws_lfs.to_str().unwrap()],
        );
        let lfs_rel = Path::new("ab/cd/abcdef0123456789");
        let ws_lfs_obj = abs_ws_lfs.join("objects").join(lfs_rel);
        fs::create_dir_all(ws_lfs_obj.parent().unwrap()).unwrap();
        fs::write(&ws_lfs_obj, b"binary-lfs-payload").unwrap();
        fs::write(mnt.join("app.ts"), "export const v = 88;\n").unwrap();
        run_git(&mnt, &["add", "app.ts"]);
        run_git(&mnt, &["commit", "-q", "-m", "lfs asset commit"]);

        // An unreadable non-ignored directory inside the workspace MUST block ordinary burn!
        use std::os::unix::fs::PermissionsExt;
        let locked_dir = mnt.join("secret-drafts");
        fs::create_dir_all(&locked_dir).unwrap();
        fs::write(locked_dir.join("draft.txt"), "private\n").unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let burn_unreadable = engine.burn_workspace(BurnOptions {
            target: Some("alpha/worker".into()),
            cwd: host.clone(),
            ..Default::default()
        });
        let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&locked_dir);
        assert!(
            burn_unreadable.is_err(),
            "ordinary burn must refuse when git status cannot read a directory"
        );

        engine
            .burn_workspace(BurnOptions {
                target: Some("alpha/worker".into()),
                cwd: host.clone(),
                save_branch: Some("saved-lfs".into()),
                ..Default::default()
            })
            .unwrap();

        let host_lfs_obj = host.join(".git/lfs/objects").join(lfs_rel);
        assert_eq!(
            fs::read(&host_lfs_obj).unwrap(),
            b"binary-lfs-payload",
            "burn --save must copy custom lfs.storage objects into host .git/lfs/objects"
        );

        // A foreign volume mounted ABOVE `checkpoints/alpha` (at `BAYOU_HOME/checkpoints`) must
        // NEVER have files inside `checkpoints/alpha` swept as orphans by GC!
        let ckpt_parent = engine.paths.checkpoints_root();
        let ckpt_dir = engine.paths.repo_checkpoints_dir("alpha");
        engine.backend.mount_foreign(
            &ckpt_parent,
            tmp.path().join("foreign-ckpt-root.asif"),
            tmp.path().join("foreign-ckpt-root.shadow"),
        );
        fs::create_dir_all(&ckpt_dir).unwrap();
        let foreign_file = ckpt_dir.join("unrelated.txt");
        fs::write(&foreign_file, "keep-foreign\n").unwrap();
        let gc = engine.gc(false, false).unwrap();
        assert!(!gc.orphan_files_removed.contains(&foreign_file));
        assert_eq!(fs::read_to_string(&foreign_file).unwrap(), "keep-foreign\n");
    }

    #[test]
    fn gc_handles_symlinked_bayou_home_unreadable_shadow_and_instance_id_across_reinit() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let tmp = TempDir::new().unwrap();
        let (host, _) = setup_host_with_remote(tmp.path());
        let real_home = tmp.path().join("real-home");
        let alias_home = tmp.path().join("alias-home");
        fs::create_dir_all(&real_home).unwrap();
        symlink(&real_home, &alias_home).unwrap();

        let cfg = tmp.path().join("config.toml");
        let engine_alias = BayouEngine::new(
            BayouPaths::with_root(alias_home, cfg.clone()),
            MockBackend::default(),
        );
        engine_alias
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        let ws1 = engine_alias
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host.clone(),
                name: Some("task".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        let first_instance_id = ws1.workspace.instance_id.clone();

        // 1. Running GC through the canonical `real_home` path alias MUST find ZERO orphans!
        let engine_real = BayouEngine::new(
            BayouPaths::with_root(real_home.clone(), cfg),
            MockBackend::default(),
        );
        let gc_alias = engine_real.gc(true, false).unwrap();
        assert!(
            gc_alias.orphan_files_removed.is_empty(),
            "symlink path alias must never mark live files as orphans: {:?}",
            gc_alias.orphan_files_removed
        );

        // 2. Removing search permission (`0o600`) from shadows/<repo> makes `stat` return EACCES
        // while `read_dir` still succeeds: GC MUST preserve the workspace record and delete nothing!
        engine_alias.backend.simulate_reboot();
        let shadows_dir = engine_alias.paths.repo_shadows_dir("monorepo");
        fs::set_permissions(&shadows_dir, fs::Permissions::from_mode(0o600)).unwrap();
        let gc_no_search = engine_alias.gc(false, false).unwrap();
        let burn_no_search = engine_alias.burn_workspace(BurnOptions {
            target: Some("task".into()),
            cwd: host.clone(),
            ..Default::default()
        });
        let _ = fs::set_permissions(&shadows_dir, fs::Permissions::from_mode(0o700));
        assert!(
            gc_no_search
                .unmounted_workspaces_preserved
                .contains(&"monorepo/task".to_string())
        );
        assert!(gc_no_search.stale_workspaces_removed.is_empty());
        assert!(gc_no_search.orphan_files_removed.is_empty());
        assert!(burn_no_search.is_err());
        assert!(ws1.workspace.shadow_path.exists());

        // 2b. Moving the entire shadows/<repo> directory offline MUST also preserve the workspace
        // record on plain `bayou gc`, so restoring it later does not orphan-delete the shadow!
        let offline_dir = tmp.path().join("shadows-offline");
        fs::rename(&shadows_dir, &offline_dir).unwrap();
        let gc_offline = engine_alias.gc(false, false).unwrap();
        fs::rename(&offline_dir, &shadows_dir).unwrap();
        assert!(
            gc_offline
                .unmounted_workspaces_preserved
                .contains(&"monorepo/task".to_string())
        );
        assert!(gc_offline.stale_workspaces_removed.is_empty());
        let gc_restored = engine_alias.gc(false, false).unwrap();
        assert!(gc_restored.orphan_files_removed.is_empty());
        assert!(ws1.workspace.shadow_path.exists());

        // 3. Removing and reinitializing the same repo MUST produce a distinct `instance_id` for a
        // new workspace with the exact same name!
        engine_alias.remove_repo("monorepo", true).unwrap();
        engine_alias
            .init_repo(InitOptions {
                repo_path: host.clone(),
                name: None,
                size: None,
                warm_cmd: None,
                remote: None,
            })
            .unwrap();
        let ws2 = engine_alias
            .create_workspace(CreateWorkspaceOptions {
                repo: None,
                cwd: host,
                name: Some("task".into()),
                git_ref: None,
                owner_pid: None,
            })
            .unwrap();
        assert_ne!(ws2.workspace.instance_id, first_instance_id);
    }
}
