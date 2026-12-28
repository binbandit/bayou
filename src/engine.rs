use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::backend::{
    AttachSpec, AttachedVolume, ExpectedBacking, MountStatus, OpenProcess, StorageBackend,
    in_use_by,
};
use crate::config;
use crate::error::{BayouError, Result};
use crate::git;
use crate::model::{
    BaseGeneration, BayouState, EffectiveRepoConfig, LayerRef, RepoRecord, SlotEnv, SpareRecord,
    WorkspaceGitStatus, WorkspaceRecord, now_epoch, workspace_key,
};
use crate::paths::{BayouPaths, PrivateTempDir, default_repo_name, sanitize_slug};
use crate::state::StateStore;

pub struct BayouEngine<B: StorageBackend> {
    pub paths: BayouPaths,
    pub backend: B,
    background: Option<Background>,
}

/// How long programs started by a warm command get to finish after it.
const WARM_COMMAND_GRACE: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 10 });

/// Starts slow work without waiting for it.
#[derive(Clone, Copy)]
pub struct Background {
    /// Run `refill_spares` for a repository.
    pub refill: fn(&BayouPaths, &str),
    /// Eject the image with this backing once nothing uses it. Fails if it could not be started.
    pub eject: fn(&ExpectedBacking) -> std::io::Result<()>,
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
    /// Fork only this instance, not a newer workspace of the same name.
    pub expected_instance_id: Option<String>,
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
    /// Kept because a program is still using it, which `--force` does not change.
    #[serde(skip)]
    pub in_use: bool,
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
    pub spare_workspaces: usize,
    pub unmounted_workspaces: Vec<String>,
    pub orphan_files: usize,
    pub total_disk_bytes: u64,
}

impl<B: StorageBackend> BayouEngine<B> {
    pub fn new(paths: BayouPaths, backend: B) -> Self {
        Self {
            paths,
            backend,
            background: None,
        }
    }

    /// Keep spare workspaces ready and finish ejecting burned ones after returning.
    pub fn with_background(mut self, background: Background) -> Self {
        self.background = Some(background);
        self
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
        // Still here if an earlier warm command left a program running in it.
        if self.backend.is_mounted(&seed_mount) {
            self.detach_warmed(&seed_backing, &seed_mount)?;
        }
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
                git::RepoGitContext {
                    objects_dir: &host_info.objects_dir,
                    object_format: &host_info.object_format,
                    host_exclude: Some(&host_exclude),
                },
                &host_info.index_path,
                &vol.mount_point,
                &host_info.head_sha,
                &index_path,
                host_tracked_clean && !ran_warm,
            )?;
            created_index = true;

            self.detach_warmed(&seed_backing, &vol.mount_point)?;
            attached_seed = false;
            Ok((ran_warm, base_meta))
        })();

        let (warm_cmd_ran, base_meta) = match setup_res {
            Ok(res) => res,
            Err(err) => {
                if attached_seed {
                    // If it is in use, the next `init` detaches it. A background eject could reach
                    // that one's volume instead, because it uses the same path.
                    let _ = self.backend.detach(&seed_backing, &seed_mount);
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
            spares: Vec::new(),
        };
        let base_bytes = self.backend.physical_bytes(&base_image);
        guard.state.repos.insert(repo_name, repo.clone());
        guard.commit()?;
        self.request_refill(&repo, &effective);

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

        // Preserve raw branch name (e.g. `feat/login`) if the user named the workspace with a
        // valid Git branch name, while using a lowercase slug for filesystem paths.
        let (ws_id, branch_name) = allocate_workspace_name(
            &mut guard.state,
            &repo_name,
            &repo_snapshot.host_path,
            opts.name.as_deref(),
            "ws",
            None,
        )?;
        let key = workspace_key(&repo_name, &ws_id);

        let slot = StateStore::allocate_slot(&guard.state, &repo_name);
        self.paths.ensure_repo_dirs(&repo_name)?;
        let mount_point = self.paths.workspace_mount_point(&repo_name, &ws_id);
        let instance_id = generate_instance_id();
        let mut shadow_path = self
            .paths
            .workspace_shadow_path(&repo_name, &ws_id, &instance_id);
        let readonly_shadows = active_gen.readonly_shadow_paths();

        let pin_suffix = format!("{repo_name}/ws-{ws_id}");
        let attach_spec = AttachSpec {
            base_image: active_gen.base_image.clone(),
            readonly_shadows: readonly_shadows.clone(),
            writable_shadow: Some(shadow_path.clone()),
            mount_point: mount_point.clone(),
            read_only: false,
        };
        let spare = repo_snapshot
            .spares
            .iter()
            .find(|spare| effective.spare_workspaces > 0 && self.can_claim(spare, &active_gen));
        // Everything the host can answer overlaps with the slower `diskutil image attach`.
        let (attached, setup_res) = std::thread::scope(|scope| {
            let host_handle = scope.spawn(|| -> Result<_> {
                let tags = scope.spawn(|| git::host_tags(&repo_snapshot.git_objects_dir));
                let config =
                    scope.spawn(|| git::workspace_config(&repo_snapshot, branch_name.as_deref()));
                let target_commit = match opts.git_ref {
                    Some(ref r) => git::resolve_ref(&repo_snapshot.host_path, r)?,
                    // The host may have pulled since the last sync. Start from what it has now.
                    None => {
                        let branch = effective
                            .base_branch
                            .as_deref()
                            .unwrap_or(&repo_snapshot.base_branch);
                        git::newer_host_commit(&repo_snapshot, branch, &active_gen.head_commit)
                            .unwrap_or_else(|| active_gen.head_commit.clone())
                    }
                };
                let mut config = config.join().unwrap()?;
                config.host_tags = tags.join().unwrap()?;
                // The base's own commit stays pinned for as long as a workspace uses the base.
                let pinned = target_commit != active_gen.head_commit;
                if pinned {
                    git::pin_host_commit(&repo_snapshot.host_path, &pin_suffix, &target_commit)?;
                }
                Ok((target_commit, pinned, config))
            });
            let attached = match spare {
                Some(_) => None,
                None => Some(self.backend.attach(&attach_spec)),
            };
            (attached, host_handle.join().unwrap())
        });
        // Work on a spare where it is and move it last, so nobody can see an unfinished workspace.
        let spare = spare.filter(|spare| self.can_claim(spare, &active_gen));
        let attach_res = match (spare, attached) {
            (Some(spare), _) => {
                shadow_path = spare.shadow_path.clone();
                Ok(AttachedVolume {
                    device: spare.device.clone(),
                    mount_point: spare.mount_point.clone(),
                })
            }
            (None, Some(attached)) => attached,
            (None, None) => self.backend.attach(&attach_spec),
        };

        let vol = match attach_res {
            Ok(v) => v,
            Err(err) => {
                if matches!(setup_res, Ok((_, true, _))) {
                    git::unpin_host_ref(&repo_snapshot.host_path, &pin_suffix);
                }
                return Err(err);
            }
        };

        let ws_backing =
            ExpectedBacking::workspace(active_gen.base_image.clone(), shadow_path.clone());
        let discard_volume = || {
            // Setup may have changed a spare. If so, its seal is broken and a refill replaces it.
            if spare.is_some() {
                self.request_refill(&repo_snapshot, &effective);
                return;
            }
            self.discard_volume(&ws_backing, &vol.mount_point);
            let _ = fs::remove_file(&shadow_path);
        };
        let (target_commit, pinned, git_config) = setup_res.inspect_err(|_| discard_volume())?;

        let host_exclude = host_exclude_path(&repo_snapshot.git_objects_dir);

        if let Err(err) = git::setup_workspace_git(
            &vol.mount_point,
            git::RepoGitContext {
                objects_dir: &repo_snapshot.git_objects_dir,
                object_format: &repo_snapshot.object_format,
                host_exclude: host_exclude.as_deref(),
            },
            &active_gen.index_path,
            &active_gen.head_commit,
            &target_commit,
            branch_name.as_deref(),
            git_config,
        ) {
            if pinned {
                git::unpin_host_ref(&repo_snapshot.host_path, &pin_suffix);
            }
            discard_volume();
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

        let env = config::build_slot_env(&effective, &repo_name, &ws_id, slot, &mount_point);
        let workspace = WorkspaceRecord {
            id: ws_id,
            repo: repo_name,
            instance_id,
            branch: branch_name,
            slot,
            mount_point,
            device: vol.device,
            base_image: active_gen.base_image,
            readonly_shadows,
            shadow_path,
            pending_shadows: Vec::new(),
            generation_id: active_gen.id,
            base_commit: target_commit,
            pinned,
            clean_vol_modtime,
            owner_pid: opts.owner_pid,
            created_at_epoch: now_epoch(),
        };

        if let Some(repo) = guard.state.repos.get_mut(&workspace.repo) {
            repo.spares
                .retain(|spare| spare.shadow_path != workspace.shadow_path);
        }
        guard
            .state
            .workspaces
            .insert(key.clone(), workspace.clone());
        guard.save()?;
        if let Some(spare) = spare
            && let Err(err) = self
                .backend
                .rename_mount(&spare.mount_point, &workspace.mount_point)
        {
            guard.state.workspaces.remove(&key);
            if let Some(repo) = guard.state.repos.get_mut(&workspace.repo) {
                repo.spares.push(SpareRecord {
                    ready: false,
                    ..spare.clone()
                });
            }
            guard.save()?;
            if pinned {
                git::unpin_host_ref(&repo_snapshot.host_path, &pin_suffix);
            }
            self.request_refill(&repo_snapshot, &effective);
            return Err(err);
        }
        drop(guard);
        self.request_refill(&repo_snapshot, &effective);

        Ok(CreateWorkspaceResult { workspace, env })
    }

    /// Whether a spare is still mounted, untouched, and what a new workspace on `generation` needs.
    fn can_claim(&self, spare: &SpareRecord, generation: &BaseGeneration) -> bool {
        spare.ready
            && spare.is_built_from(generation)
            && self.backend.is_mounted(&spare.mount_point)
            && spare.sealed_vol_modtime.is_some()
            && self.backend.volume_modtime(&spare.mount_point) == spare.sealed_vol_modtime
            && spare.shadow_path.exists()
    }

    fn request_refill(&self, repo: &RepoRecord, config: &EffectiveRepoConfig) {
        if let Some(background) = self.background
            && (config.spare_workspaces > 0 || !repo.spares.is_empty())
        {
            (background.refill)(&self.paths, &repo.name);
        }
    }

    /// Throw away the spares `bayou new` can no longer use, then build the missing ones.
    ///
    /// Holding the repository lock throughout keeps `sync` from changing the base meanwhile, and
    /// `burn` and `gc` from sweeping files that are still being built.
    pub fn refill_spares(&self, repo_name: &str) -> Result<()> {
        // The home can be gone by now. Taking a lock would bring its folder back.
        if !self.paths.state_file().exists() {
            return Ok(());
        }
        // One refill waiting is enough. It sees every change made before its turn comes.
        let Some(turn) = self.store().try_queue_refill(repo_name)? else {
            return Ok(());
        };
        let _repo_lock = self.store().lock_repo(repo_name)?;
        drop(turn);

        let Some(repo) = self.store().load_readonly()?.repos.remove(repo_name) else {
            return Ok(());
        };
        let config = config::resolve_effective_config(
            &self.paths.global_config_path,
            repo_name,
            &repo.host_path,
        )?;
        self.retire_unusable_spares(repo_name, config.spare_workspaces)?;
        let built = self.build_missing_spares(repo_name, &config);

        // `sync` had to keep an old base that a spare was built on, and `burn` leaves files alone
        // while this holds the repository lock.
        let guard = self.store().lock()?;
        let orphans =
            collect_unreferenced_repo_files(&self.backend, &self.paths, &guard.state, repo_name)?;
        delete_files(&self.backend, &orphans);
        built
    }

    fn build_missing_spares(&self, repo_name: &str, config: &EffectiveRepoConfig) -> Result<()> {
        while self.make_room_for_spare(repo_name, config)? {
            let Some((repo, generation, spare)) = self.reserve_spare(repo_name, config)? else {
                break;
            };
            self.build_spare(&repo, &generation, spare)?;
        }
        Ok(())
    }

    fn retire_unusable_spares(&self, repo_name: &str, wanted: usize) -> Result<usize> {
        let mut kept = 0;
        self.retire_spares(repo_name, |spare, generation| {
            let keep = kept < wanted && self.can_claim(spare, generation);
            kept += usize::from(keep);
            keep
        })
    }

    /// Eject and delete the spares `keep` turns down, and return how many are gone. The caller
    /// holds the repository lock.
    fn retire_spares(
        &self,
        repo_name: &str,
        mut keep: impl FnMut(&SpareRecord, &BaseGeneration) -> bool,
    ) -> Result<usize> {
        let mut guard = self.store().lock()?;
        let Some(repo) = guard.state.repos.get_mut(repo_name) else {
            return Ok(0);
        };
        let Some(generation) = repo.active_generation().cloned() else {
            return Ok(0);
        };
        // Save this first, so `bayou new` can't claim a spare while it is being ejected.
        for spare in &mut repo.spares {
            spare.ready = spare.ready && keep(spare, &generation);
        }
        let mut retired: Vec<_> = repo.spares.iter().filter(|s| !s.ready).cloned().collect();
        if retired.is_empty() {
            return Ok(0);
        }
        guard.commit()?;
        // One that is in use stays on record, and the next refill tries again.
        retired.retain(|spare| self.discard_spare(spare).is_ok());
        self.update_spares(repo_name, |spares| {
            spares.retain(|spare| !retired.contains(spare));
        })?;
        Ok(retired.len())
    }

    fn update_spares(
        &self,
        repo_name: &str,
        update: impl FnOnce(&mut Vec<SpareRecord>),
    ) -> Result<()> {
        let mut guard = self.store().lock()?;
        if let Some(repo) = guard.state.repos.get_mut(repo_name) {
            update(&mut repo.spares);
        }
        guard.commit()
    }

    /// While the limit across all repositories is reached, take spares from whichever has most.
    /// Returns whether another spare may be built.
    ///
    /// A repository without any always gets one. After that it only takes from one that still has as
    /// many left, so repositories in use at once don't keep taking each other's.
    fn make_room_for_spare(&self, repo_name: &str, config: &EffectiveRepoConfig) -> Result<bool> {
        let count = |repo: &RepoRecord| repo.spares.len();
        loop {
            let state = self.store().load_readonly()?;
            let own = state.repos.get(repo_name).map_or(0, count);
            if own >= config.spare_workspaces {
                return Ok(false);
            }
            if state.repos.values().map(count).sum::<usize>() < config.max_spare_workspaces {
                return Ok(true);
            }
            let mut candidates: Vec<_> = state
                .repos
                .values()
                .filter(|repo| repo.name != repo_name)
                .filter(|repo| count(repo) > own + usize::from(own > 0))
                .flat_map(|repo| repo.spares.iter().map(move |spare| (repo, spare)))
                .collect();
            candidates.sort_by_key(|(repo, spare)| (Reverse(count(repo)), spare.created_at_epoch));
            let mut freed = 0;
            for (giver, candidate) in candidates {
                // Never wait for another repository: its own refill may be waiting for this one.
                if let Some(_giver_lock) = self.store().try_lock_repo(&giver.name)? {
                    freed = self.retire_spares(&giver.name, |spare, _| {
                        spare.shadow_path != candidate.shadow_path
                    })?;
                }
                // One that is in use can't be ejected, so try the next.
                if freed > 0 {
                    break;
                }
            }
            if freed == 0 {
                return Ok(false);
            }
        }
    }

    /// Record a spare before it exists, so a refill that dies halfway leaves something for the next
    /// one to find and clean up.
    fn reserve_spare(
        &self,
        repo_name: &str,
        config: &EffectiveRepoConfig,
    ) -> Result<Option<(RepoRecord, BaseGeneration, SpareRecord)>> {
        let mut guard = self.store().lock()?;
        let total: usize = guard.state.repos.values().map(|r| r.spares.len()).sum();
        let Some(repo) = guard.state.repos.get_mut(repo_name) else {
            return Ok(None);
        };
        let Some(generation) = repo.active_generation().cloned() else {
            return Ok(None);
        };
        if total >= config.max_spare_workspaces {
            return Ok(None);
        }
        let id = format!("spare-{}", generate_instance_id());
        let spare = SpareRecord {
            mount_point: self.paths.seed_mount_point(repo_name, &id),
            device: String::new(),
            base_image: generation.base_image.clone(),
            readonly_shadows: generation.readonly_shadow_paths(),
            shadow_path: self.paths.checkpoint_shadow_path(repo_name, &id),
            sealed_vol_modtime: None,
            ready: false,
            created_at_epoch: now_epoch(),
        };
        repo.spares.push(spare.clone());
        let repo = repo.clone();
        guard.commit()?;
        Ok(Some((repo, generation, spare)))
    }

    fn build_spare(
        &self,
        repo: &RepoRecord,
        generation: &BaseGeneration,
        reserved: SpareRecord,
    ) -> Result<()> {
        let built = self.backend.attach(&reserved.attach_spec()).map(|volume| {
            let sealed_vol_modtime = self.backend.volume_modtime(&volume.mount_point);
            git::warm_file_cache(
                &volume.mount_point,
                &repo.git_objects_dir,
                &generation.index_path,
            );
            SpareRecord {
                device: volume.device,
                sealed_vol_modtime,
                ready: true,
                ..reserved.clone()
            }
        });
        let abandoned = built.is_err() && self.discard_spare(&reserved).is_ok();
        self.update_spares(&repo.name, |spares| {
            if let Ok(built) = &built
                && let Some(spare) = spares.iter_mut().find(|spare| **spare == reserved)
            {
                *spare = built.clone();
            }
            spares.retain(|spare| !(abandoned && *spare == reserved));
        })?;
        built.map(drop)
    }

    /// Eject a spare wherever it is mounted, then delete it. Nothing using it is stopped: the error
    /// leaves it alone instead.
    fn discard_spare(&self, spare: &SpareRecord) -> Result<()> {
        self.backend.eject(&spare.backing())?;
        let _ = fs::remove_dir(&spare.mount_point);
        if file_exists_strict(&spare.shadow_path)? {
            fs::remove_file(&spare.shadow_path)?;
        }
        Ok(())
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
        let (mut updated, repo) = load_ws_and_repo(&guard.state, &key)?;
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &updated.repo,
            &repo.host_path,
        )?;
        if let Some(device) = self.remount(&updated)? {
            updated.device = device.clone();
            if let Some(ws_mut) = guard.state.workspaces.get_mut(&key) {
                ws_mut.device = device;
            }
            guard.commit()?;
            self.request_refill(&repo, &effective);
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

    /// Mount a workspace at its own path again. Returns its new device, or `None` if it never left.
    fn remount(&self, ws: &WorkspaceRecord) -> Result<Option<String>> {
        let key = ws.key();
        match self.backend.mount_status(&ws.mount_point, &ws.backing())? {
            MountStatus::MountedExpected => return Ok(None),
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "cannot resume workspace '{key}': mount point '{}' is currently occupied by a different volume",
                    ws.mount_point.display()
                )));
            }
            MountStatus::NotMounted => {}
        }
        if !ws.base_image.exists() {
            return Err(BayouError::State(format!(
                "base image '{}' for workspace '{key}' is missing",
                ws.base_image.display()
            )));
        }
        if !ws.shadow_path.exists() {
            return Err(BayouError::State(format!(
                "shadow file '{}' for workspace '{key}' is missing",
                ws.shadow_path.display()
            )));
        }
        // Unmounting a volume leaves its image attached, and it can't be attached twice.
        self.backend
            .eject(&ws.backing())
            .map_err(|error| error.for_workspace(&key))?;
        Ok(Some(self.backend.attach(&ws.attach_spec())?.device))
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

        let repo_snapshot = self
            .store()
            .load_readonly()?
            .repos
            .remove(&repo_name)
            .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;
        let active_gen = repo_snapshot.active_generation().ok_or_else(|| {
            BayouError::State(format!(
                "repository '{repo_name}' has no active base generation"
            ))
        })?;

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
        // Git can resolve a short name to a tag before the identically named branch.
        let branch_ref = if branch.starts_with("refs/") || branch == "HEAD" {
            branch.clone()
        } else {
            format!("refs/heads/{branch}")
        };
        let new_commit = if repo_snapshot.remote_url.is_some() {
            git::fetch_remote(
                &repo_snapshot.host_path,
                &repo_snapshot.remote_name,
                &branch_ref,
            )?
        } else {
            git::resolve_ref(&repo_snapshot.host_path, &branch_ref)?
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

        // Reserve IDs only when we actually need a new layer. An unchanged sync
        // needs neither an exclusive state lock nor a durable state rewrite.
        let (layer_id, compact_gen_id) = {
            let mut guard = self.store().lock()?;
            let repo = guard
                .state
                .repos
                .get_mut(&repo_name)
                .ok_or_else(|| BayouError::RepoNotFound(repo_name.clone()))?;
            let ids = (repo.next_id("sync"), repo.next_id("gen"));
            guard.commit()?;
            ids
        };
        let sync_mount = self.paths.seed_mount_point(&repo_name, &layer_id);
        let layer_shadow =
            self.paths
                .sync_shadow_path(&repo_name, &layer_id, &generate_instance_id());
        let new_index = self.paths.index_path(&repo_name, &layer_id);

        let sync_spec = AttachSpec {
            base_image: active_gen.base_image.clone(),
            readonly_shadows: active_gen.readonly_shadow_paths(),
            writable_shadow: Some(layer_shadow.clone()),
            mount_point: sync_mount.clone(),
            read_only: false,
        };
        let (vol, config) = std::thread::scope(|scope| {
            let config = scope.spawn(|| git::workspace_config(&repo_snapshot, None));
            (self.backend.attach(&sync_spec), config.join().unwrap())
        });
        let vol = vol?;

        let host_exclude = host_exclude_path(&repo_snapshot.git_objects_dir);
        let sync_backing =
            ExpectedBacking::workspace(active_gen.base_image.clone(), layer_shadow.clone());
        let sync_res = (|| -> Result<git::BaseIndexMetadata> {
            let sync_meta = git::sync_base_to_commit(
                &vol.mount_point,
                git::RepoGitContext {
                    objects_dir: &repo_snapshot.git_objects_dir,
                    object_format: &repo_snapshot.object_format,
                    host_exclude: host_exclude.as_deref(),
                },
                git::BaseSyncSource {
                    index_path: &active_gen.index_path,
                    commit: &prev_commit,
                    is_clean: active_gen.base_is_clean,
                    config: Some(config?),
                },
                &new_commit,
                &new_index,
                // A subsequent warm command invalidates any pre-warm clean scan.
                warm_cmd.is_none(),
            )?;
            if let Some(ref cmd) = warm_cmd {
                run_shell_command(cmd, &vol.mount_point)?;
            }
            self.detach_warmed(&sync_backing, &vol.mount_point)?;
            Ok(sync_meta)
        })();

        let sync_meta = match sync_res {
            Ok(meta) => meta,
            Err(err) => {
                self.discard_volume(&sync_backing, &vol.mount_point);
                let _ = fs::remove_file(&layer_shadow);
                let _ = fs::remove_file(&new_index);
                return Err(err);
            }
        };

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
                        base_is_clean: sync_meta.is_clean,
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
                    gen_mut.base_is_clean = sync_meta.is_clean;
                    gen_mut.index_path = new_index;
                    (false, gen_mut.depth())
                };

            let (_, refs_to_unpin) =
                prune_unreferenced_generations(&mut guard.state, &repo_name, false);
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
        // Replace outdated spares, but don't build the first ones for a repository nobody uses.
        if !repo_snapshot.spares.is_empty() {
            self.request_refill(&repo_snapshot, &effective);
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
        let (src_ws, repo_snapshot) = load_ws_and_repo(&guard.state, &src_key)?;
        if opts
            .expected_instance_id
            .is_some_and(|expected| src_ws.instance_id != expected)
        {
            return Err(BayouError::WorkspaceNotFound(src_key));
        }
        let repo_name = src_ws.repo.clone();

        // Validate ALL inputs & config BEFORE detaching or mutating the source workspace!
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &repo_name,
            &repo_snapshot.host_path,
        )?;
        let (child_id, child_branch) = allocate_workspace_name(
            &mut guard.state,
            &repo_name,
            &repo_snapshot.host_path,
            opts.new_name.as_deref(),
            "fork",
            src_ws.branch.clone(),
        )?;
        let child_key = workspace_key(&repo_name, &child_id);
        let child_slot = StateStore::allocate_slot(&guard.state, &repo_name);
        let child_mount = self.paths.workspace_mount_point(&repo_name, &child_id);
        let instance_id = generate_instance_id();
        let child_shadow = self
            .paths
            .workspace_shadow_path(&repo_name, &child_id, &instance_id);

        self.paths.ensure_repo_dirs(&repo_name)?;
        let repo_mut = guard.state.repos.get_mut(&repo_name).unwrap();
        let ckpt_path = self
            .paths
            .checkpoint_shadow_path(&repo_name, &repo_mut.next_id("ckpt"));
        let new_src_shadow = self
            .paths
            .fork_live_shadow_path(&repo_name, &generate_instance_id());
        if ckpt_path.exists() || new_src_shadow.exists() {
            return Err(BayouError::State(format!(
                "refusing to overwrite existing fork shadow artifact for '{src_key}'"
            )));
        }

        leave(&src_ws.mount_point);
        let src_backing = src_ws.backing();
        self.check_no_unfinished_fork(&src_ws)?;
        let shadow_exists = self.shadow_exists(&src_ws)?;
        let status = self
            .backend
            .mount_status(&src_ws.mount_point, &src_backing)?;
        let was_mounted = status == MountStatus::MountedExpected;
        match status {
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "refusing to fork workspace '{}': mount point '{}' is occupied by a different volume",
                    src_ws.key(),
                    src_ws.mount_point.display()
                )));
            }
            MountStatus::MountedExpected => {
                let open = self.backend.open_processes(&src_ws.mount_point);
                self.check_not_in_use(&src_ws, open)?;
                self.backend
                    .detach(&src_backing, &src_ws.mount_point)
                    .map_err(|error| error.for_workspace(&src_key))?;
            }
            MountStatus::NotMounted => {
                if !shadow_exists {
                    return Err(BayouError::UnmountedWorkspace { name: src_ws.key() });
                }
                // Never copy a shadow that is still in use at another path.
                self.backend
                    .eject(&src_backing)
                    .map_err(|error| error.for_workspace(&src_key))?;
            }
        }

        let mut new_readonly_chain = src_ws.readonly_shadows.clone();
        new_readonly_chain.push(ckpt_path.clone());
        let promoted = (|| {
            // CoW-clone source's shadow to checkpoint while keeping original `src_ws.shadow_path`
            // intact until AFTER durable state commit so an interruption never loses the parent's data.
            self.backend
                .clone_backing_file(&src_ws.shadow_path, &ckpt_path)?;

            // Write-ahead pin `ckpt_path` and `new_src_shadow` BEFORE remounting the parent onto
            // `new_src_shadow` so even a crash between remount and final commit can NEVER allow GC to
            // classify the parent's active replacement shadow or checkpoint as orphans!
            if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
                ws_mut.pending_shadows = vec![ckpt_path.clone(), new_src_shadow.clone()];
            }
            guard.save()?;

            // Re-attach source on top of checkpoint with a fresh writable shadow.
            self.backend.attach(&AttachSpec {
                base_image: src_ws.base_image.clone(),
                readonly_shadows: new_readonly_chain.clone(),
                writable_shadow: Some(new_src_shadow.clone()),
                mount_point: src_ws.mount_point.clone(),
                read_only: false,
            })
        })();
        let src_vol = match promoted {
            Ok(vol) => vol,
            Err(mut err) => {
                // Its own shadow is as it was, so mount that again.
                let _ = fs::remove_file(&new_src_shadow);
                let _ = fs::remove_file(&ckpt_path);
                if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
                    ws_mut.pending_shadows.clear();
                }
                if was_mounted {
                    let restored = self.remount(&src_ws);
                    apply_restore_result(&mut guard.state, &src_key, restored, &mut err);
                }
                let _ = guard.save();
                return Err(err);
            }
        };

        let src_backing =
            ExpectedBacking::workspace(src_ws.base_image.clone(), new_src_shadow.clone());
        let child_backing =
            ExpectedBacking::workspace(src_ws.base_image.clone(), child_shadow.clone());
        let child_pin = format!("{repo_name}/ws-{child_id}");
        let mut pinned = false;
        let forked = (|| {
            // Durably commit the parent's promoted checkpoint + new writable shadow and clear the
            // write-ahead markers.
            if let Some(ws_mut) = guard.state.workspaces.get_mut(&src_key) {
                ws_mut.device = src_vol.device;
                ws_mut.readonly_shadows = new_readonly_chain.clone();
                ws_mut.shadow_path = new_src_shadow;
                ws_mut.clean_vol_modtime = None;
                ws_mut.pending_shadows.clear();
            }
            guard.save()?;
            let _ = fs::remove_file(&src_ws.shadow_path);

            // Attach child workspace stacked on the exact same checkpoint.
            let child_vol = self.backend.attach(&AttachSpec {
                base_image: src_ws.base_image.clone(),
                readonly_shadows: new_readonly_chain.clone(),
                writable_shadow: Some(child_shadow.clone()),
                mount_point: child_mount.clone(),
                read_only: false,
            })?;

            // Give the forked child its own host object pin independent of the parent's lifetime.
            git::pin_host_commit(&repo_snapshot.host_path, &child_pin, &src_ws.base_commit)?;
            pinned = true;

            // If caller requested a new branch name for the fork, create/switch it inside the child
            // and fail cleanly if Git rejects it (e.g. ref D/F conflict with parent branch).
            if let Some(ref br) = child_branch
                && git::current_symbolic_branch(&child_mount).as_deref() != Some(br.as_str())
            {
                git::checkout_branch_checked(&child_mount, br)?;
            }

            let env =
                config::build_slot_env(&effective, &repo_name, &child_id, child_slot, &child_mount);
            let child_ws = WorkspaceRecord {
                id: child_id,
                repo: repo_name,
                instance_id,
                branch: child_branch,
                slot: child_slot,
                mount_point: child_mount.clone(),
                device: child_vol.device,
                base_image: src_ws.base_image.clone(),
                readonly_shadows: new_readonly_chain,
                shadow_path: child_shadow.clone(),
                pending_shadows: Vec::new(),
                generation_id: src_ws.generation_id.clone(),
                base_commit: src_ws.base_commit.clone(),
                pinned: true,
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
        })();
        if forked.is_err() {
            if pinned {
                git::unpin_host_ref(&repo_snapshot.host_path, &child_pin);
            }
            self.discard_volume(&child_backing, &child_mount);
            let _ = fs::remove_file(&child_shadow);
            if !was_mounted {
                let _ = self.backend.detach(&src_backing, &src_ws.mount_point);
            }
        }
        forked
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
            let (ws, repo) = load_ws_and_repo(&guard.state, &key)?;
            match self.backend.mount_status(&ws.mount_point, &ws.backing())? {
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
        // A missing planned target must not be reinterpreted as an ambiguous
        // slug or branch after the original instance has been burned.
        if let (Some(expected), Some(target)) = (&opts.expected_instance_id, &opts.target)
            && !guard.state.workspaces.contains_key(target)
            && !guard
                .state
                .workspaces
                .values()
                .any(|ws| &ws.instance_id == expected)
        {
            return Err(BayouError::WorkspaceNotFound(target.clone()));
        }
        let key = resolve_burn_key(
            &guard.state,
            opts.target.as_deref(),
            opts.repo.as_deref(),
            &opts.cwd,
        )?;
        let before = guard.state.clone();
        let ws = &before.workspaces[&key];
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
                if guard.state.workspaces[&key].device != ws.device {
                    let _ = guard.save();
                }
                return Err(err.for_workspace(&key));
            }
        };

        // Durable publish FIRST, while STILL holding the exclusive flock so a concurrent same-name
        // `bayou new` cannot reuse `ws-<id>` before cleanup completes!
        if let Err(mut err) = guard.save() {
            // It is still on record, so nothing has been burned.
            if res.was_mounted {
                let restored = self.remount(ws);
                guard.state = before;
                apply_restore_result(&mut guard.state, &key, restored, &mut err);
                let _ = guard.save();
            }
            return Err(err);
        }

        // Ejecting flushes the whole shadow to disk, which takes longer than the rest of a burn and
        // is wasted on a file we are deleting.
        if let Some(backing) = &res.still_attached
            && !self
                .background
                .is_some_and(|background| (background.eject)(backing).is_ok())
        {
            let _ = self.backend.eject(backing);
        }
        let shadow_deleted_bytes = res.reclaimed_bytes;
        let _ = fs::remove_file(&res.shadow_to_delete);
        if res.pinned {
            git::unpin_host_ref(&res.host_path, &format!("{}/ws-{}", res.repo, res.ws_id));
        }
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

    /// Detach a base volume once whatever its warm command left running in it has finished.
    fn detach_warmed(&self, backing: &ExpectedBacking, mount_point: &Path) -> Result<()> {
        let deadline = Instant::now() + WARM_COMMAND_GRACE;
        loop {
            let open = self.backend.open_processes(mount_point);
            let users = if open.is_empty() {
                match self.backend.detach(backing, mount_point) {
                    Err(BayouError::BusyWorkspace { detail, .. }) => detail,
                    result => return result,
                }
            } else {
                in_use_by(&open)
            };
            if Instant::now() >= deadline {
                return Err(BayouError::Config(format!(
                    "the base image is still {users}; make sure the warm command stops everything it starts, then try again"
                )));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Detach a volume that nothing will refer to. If it is in use, that is left to the background,
    /// so nothing else may ever be attached with the same backing.
    fn discard_volume(&self, backing: &ExpectedBacking, mount_point: &Path) {
        if self.backend.detach(backing, mount_point).is_err()
            && let Some(background) = self.background
        {
            let _ = (background.eject)(backing);
        }
    }

    /// Refuse to go on while a program is using a workspace, whatever the user asked for. Only for a
    /// mount that is known to be the workspace's.
    fn check_not_in_use(&self, ws: &WorkspaceRecord, mut open: Vec<OpenProcess>) -> Result<()> {
        // Git starts a file system monitor by itself, which is nobody's work and stops when Git asks
        // it to. Leave even that alone while something else is in the way.
        let only_git = !open.is_empty() && open.iter().all(|process| process.name == "git");
        if only_git && git::stop_file_monitor(&ws.mount_point) {
            // It stops answering a little before it exits.
            for _ in 0..20 {
                open = self.backend.open_processes(&ws.mount_point);
                if open.is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        if open.is_empty() {
            return Ok(());
        }
        Err(BayouError::BusyWorkspace {
            name: ws.key(),
            detail: in_use_by(&open),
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
        let (ws, repo) = load_ws_and_repo(state, key)?;
        if let Some(expected_id) = expected_instance_id
            && ws.instance_id != expected_id
        {
            return Err(BayouError::WorkspaceNotFound(key.to_string()));
        }

        let base_tree_oid = ws_base_tree_oid(&repo, &ws).map(str::to_owned);
        let mut saved_branch = None;
        let mut saved_commit = None;
        let mut still_attached = None;
        let ws_backing = ws.backing();
        if !force {
            self.check_no_unfinished_fork(&ws)?;
        }
        let shadow_exists = self.shadow_exists(&ws)?;
        leave(&ws.mount_point);
        let device = self.backend.hold_device(&ws.mount_point);
        let (mount_status, open) = std::thread::scope(|scope| {
            let open = scope.spawn(|| self.backend.open_processes(&ws.mount_point));
            let status = self.backend.mount_status(&ws.mount_point, &ws_backing);
            (status, open.join().unwrap())
        });

        let mount_status = mount_status?;
        match mount_status {
            MountStatus::MountedForeign => {
                return Err(BayouError::Backend(format!(
                    "refusing to inspect or burn workspace '{key}': mount point '{}' is occupied by a different volume",
                    ws.mount_point.display()
                )));
            }
            MountStatus::MountedExpected => {
                self.check_not_in_use(&ws, open)?;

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
                            Some(&repo.host_path),
                            true,
                        )?;
                        check_status_burnable(&status, key, save_branch.as_deref(), false, false)?;
                        // That can take a while, so look again before unmounting anything.
                        if self.backend.mount_status(&ws.mount_point, &ws_backing)?
                            != MountStatus::MountedExpected
                        {
                            return Err(BayouError::Backend(format!(
                                "refusing to burn workspace '{key}': its volume changed while it was being checked"
                            )));
                        }
                    }
                }

                // Fast freeze-in-place for non-forced, non-`--save` burns: unmount the live mount
                // and remount the exact same attached APFS slice strictly read-only (~70ms total)
                // instead of detaching and re-attaching DiskImages2 (~600ms).
                let check = BurnCheck {
                    ws: &ws,
                    repo: &repo,
                    key,
                    force,
                    save_branch: save_branch.as_deref(),
                    was_unmounted: false,
                    base_tree_oid: base_tree_oid.as_deref(),
                };
                let mut fallback_vol_modtime = live_vol_modtime;
                let device = device.filter(|_| save_branch.is_none());
                if let Some(device) = device {
                    // If it was moved just now, `detach` finds it and checks that nothing uses it.
                    if force {
                        if self.backend.unmount(device, &ws.mount_point)? {
                            still_attached = Some(ws_backing.clone());
                        }
                    } else {
                        self.paths.ensure_repo_dirs(&ws.repo)?;
                        let inspect_mount = self.paths.seed_mount_point(
                            &ws.repo,
                            &format!("inspect-{}-{}", ws.id, std::process::id()),
                        );
                        let frozen = self
                            .backend
                            .freeze_mount_readonly(
                                device,
                                &ws_backing,
                                &ws.mount_point,
                                &inspect_mount,
                            )
                            .map_err(|mut err| {
                                apply_restore_result(state, key, self.remount(&ws), &mut err);
                                err
                            })?;
                        if let Some(frozen) = frozen {
                            let frozen_vol_modtime =
                                self.backend.volume_modtime(&frozen.inspect_mount);
                            let check_res = if live_vol_modtime.is_some()
                                && frozen_vol_modtime == live_vol_modtime
                            {
                                Ok(None)
                            } else {
                                self.inspect_and_save_frozen_mount(&frozen.inspect_mount, check)
                            };
                            match check_res {
                                Ok(_) => {
                                    self.backend.release_frozen_mount(frozen)?;
                                    still_attached = Some(ws_backing.clone());
                                }
                                Err(mut err @ BayouError::DirtyWorkspace { .. }) => {
                                    let restore_res = self
                                        .backend
                                        .restore_frozen_mount(frozen, &ws.attach_spec());
                                    apply_restore_result(state, key, restore_res, &mut err);
                                    return Err(err);
                                }
                                Err(_) => {
                                    // Non-dirty error on read-only mount (e.g. a custom Git clean
                                    // filter hitting EROFS): force full scratch verification below.
                                    self.backend.release_frozen_mount(frozen)?;
                                    fallback_vol_modtime = None;
                                }
                            }
                        }
                    }
                }

                if still_attached.is_none() {
                    // Detach mount first to freeze all writes to `ws.shadow_path` permanently, then
                    // re-verify (and perform `--save`) against the frozen read-only shadow so a
                    // late edit arriving between the mounted check and eject can never be lost!
                    let verified =
                        self.backend
                            .detach(&ws_backing, &ws.mount_point)
                            .and_then(|()| {
                                if force && save_branch.is_none() {
                                    return Ok(FrozenCheck::default());
                                }
                                self.verify_frozen_shadow(check, fallback_vol_modtime)
                            });
                    match verified {
                        Ok(checked) => {
                            (saved_branch, saved_commit) = checked.saved.unzip();
                            still_attached = checked.still_attached;
                        }
                        Err(mut err) => {
                            apply_restore_result(state, key, self.remount(&ws), &mut err);
                            return Err(err);
                        }
                    }
                }
            }
            MountStatus::NotMounted => {
                // A `bayou new` that died on its last step leaves the volume at its hidden path.
                self.backend.eject(&ws_backing)?;
                if shadow_exists {
                    // Unmounted workspace (e.g. after reboot) whose shadow file STILL holds potential work!
                    let check = BurnCheck {
                        ws: &ws,
                        repo: &repo,
                        key,
                        force,
                        save_branch: save_branch.as_deref(),
                        was_unmounted: true,
                        base_tree_oid: base_tree_oid.as_deref(),
                    };
                    if save_branch.is_some() || !force {
                        let checked = self.verify_frozen_shadow(check, None)?;
                        (saved_branch, saved_commit) = checked.saved.unzip();
                        still_attached = checked.still_attached;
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
        let (_, refs_to_unpin) = prune_unreferenced_generations(state, &ws.repo, false);

        Ok(PendingBurn {
            workspace_key: key.to_string(),
            ws_id: ws.id,
            repo: ws.repo,
            host_path: repo.host_path,
            mount_point: ws.mount_point,
            shadow_to_delete: ws.shadow_path,
            was_mounted: mount_status == MountStatus::MountedExpected,
            still_attached,
            pinned: ws.pinned,
            saved_branch,
            saved_commit,
            reclaimed_bytes: shadow_bytes,
            refs_to_unpin,
        })
    }

    /// Whether a workspace's changes are still on disk. A recorded path can lead somewhere else, for
    /// example once a symlink it went through has moved, so a different file of that name in this
    /// home is an error: forgetting the workspace would sweep the only copy away.
    fn shadow_exists(&self, ws: &WorkspaceRecord) -> Result<bool> {
        let exists = file_exists_strict(&ws.shadow_path)?;
        let recorded = fs::canonicalize(&ws.shadow_path).ok();
        let name = ws.shadow_path.file_name().unwrap_or_default();
        for dir in [
            self.paths.repo_shadows_dir(&ws.repo),
            self.paths.repo_checkpoints_dir(&ws.repo),
        ] {
            let here = dir.join(name);
            if file_exists_strict(&here)? && fs::canonicalize(&here).ok() != recorded {
                return Err(BayouError::State(format!(
                    "the changes in workspace '{}' were recorded at '{}', but this home has them at '{}'; make the recorded path lead there again",
                    ws.key(),
                    ws.shadow_path.display(),
                    here.display()
                )));
            }
        }
        Ok(exists)
    }

    /// Loading the state finishes a `fork` that died. If its shadow is still pending, both that and
    /// the workspace's own can hold work, but only the workspace's own is ever checked.
    fn check_no_unfinished_fork(&self, ws: &WorkspaceRecord) -> Result<()> {
        let Some(shadow) = ws.pending_shadows.last() else {
            return Ok(());
        };
        let name = shadow.file_name().unwrap_or_default();
        let here = self.paths.repo_checkpoints_dir(&ws.repo).join(name);
        for path in [shadow, &here] {
            if file_exists_strict(path)? {
                return Err(BayouError::State(format!(
                    "a fork of workspace '{}' was interrupted and left more of its changes at '{}'; `bayou burn {} --force` discards both",
                    ws.key(),
                    path.display(),
                    ws.key()
                )));
            }
        }
        Ok(())
    }

    fn verify_frozen_shadow(
        &self,
        check: BurnCheck<'_>,
        live_vol_modtime: Option<(i64, i64)>,
    ) -> Result<FrozenCheck> {
        let ws = check.ws;
        if !ws.base_image.exists() {
            return Err(BayouError::UnmountedWorkspace {
                name: check.key.to_string(),
            });
        }
        self.paths.ensure_repo_dirs(&ws.repo)?;
        let inspect_mount = self.paths.seed_mount_point(
            &ws.repo,
            &format!("inspect-{}-{}", ws.id, std::process::id()),
        );
        let mut ro_chain = ws.readonly_shadows.clone();
        ro_chain.push(ws.shadow_path.clone());
        let map_attach_err = |err| {
            if check.was_unmounted {
                BayouError::UnmountedWorkspace {
                    name: check.key.to_string(),
                }
            } else {
                err
            }
        };

        let run_attached = |spec: AttachSpec, skip_if_unmodified: bool| -> Result<FrozenCheck> {
            let backing = ExpectedBacking::from_attach_spec(&spec);
            let vol = self.backend.attach(&spec).map_err(map_attach_err)?;
            let res = if skip_if_unmodified
                && !check.was_unmounted
                && !check.force
                && live_vol_modtime.is_some()
                && self.backend.volume_modtime(&vol.mount_point) == live_vol_modtime
            {
                // Volume modification time is bit-for-bit identical before live check and
                // after detach: zero bytes or metadata were written in the race window.
                Ok(None)
            } else {
                self.inspect_and_save_frozen_mount(&vol.mount_point, check)
            };
            let mut still_attached = None;
            if !spec.read_only {
                self.discard_volume(&backing, &vol.mount_point);
            } else if self.backend.detach(&backing, &vol.mount_point).is_err() {
                // This is the workspace's own shadow, so nothing may eject it in the background
                // before the burn is saved. Without that, `resume` and the next burn eject it.
                still_attached = Some(backing);
            }
            Ok(FrozenCheck {
                saved: res?,
                still_attached,
            })
        };

        // Fast zero-scratch read-only verification when not performing `--save`.
        if check.save_branch.is_none() {
            let ro_spec = AttachSpec {
                base_image: ws.base_image.clone(),
                readonly_shadows: ro_chain.clone(),
                writable_shadow: None,
                mount_point: inspect_mount.clone(),
                read_only: true,
            };
            let ro_backing = ExpectedBacking::from_attach_spec(&ro_spec);
            match run_attached(ro_spec, true) {
                Ok(checked) => return Ok(checked),
                Err(err @ BayouError::DirtyWorkspace { .. }) => return Err(err),
                Err(_) => {
                    // Fall back to a throwaway writable scratch shadow in case a custom Git clean
                    // filter or LFS hook requires writing temporary files under `.git/`. That is
                    // mounted at the same path, so this one has to be gone.
                    self.backend.detach(&ro_backing, &inspect_mount)?;
                }
            }
        }

        // Stack a throwaway writable scratch shadow ON TOP of the frozen `ws.shadow_path` so
        // `ws.shadow_path` remains 100% immutable while Git LFS / clean filters that create
        // temporary files under `.git/` still work without failing with EROFS.
        let scratch_dir =
            PrivateTempDir::new(&self.paths.repo_checkpoints_dir(&ws.repo), "inspect")?;
        run_attached(
            AttachSpec {
                base_image: ws.base_image.clone(),
                readonly_shadows: ro_chain,
                writable_shadow: Some(scratch_dir.path().join("inspect.shadow")),
                mount_point: inspect_mount,
                read_only: false,
            },
            false,
        )
    }

    fn inspect_and_save_frozen_mount(
        &self,
        mount_point: &Path,
        check: BurnCheck<'_>,
    ) -> Result<Option<(String, String)>> {
        let status = git::inspect_workspace_git_with_tree(
            mount_point,
            &check.ws.base_commit,
            check.base_tree_oid,
            Some(&check.repo.host_path),
            true,
        )?;
        check_status_burnable(
            &status,
            check.key,
            check.save_branch,
            check.force,
            check.was_unmounted,
        )?;
        if let Some(branch) = check.save_branch {
            let sha = git::save_workspace_head_to_host(
                mount_point,
                &status.head_sha,
                Some(&check.ws.mount_point),
                &check.repo.host_path,
                branch,
            )?;
            return Ok(Some((branch.to_string(), sha)));
        }
        Ok(None)
    }

    pub fn burn_all(&self, repo_filter: Option<&str>, force: bool) -> Result<BurnAllResult> {
        self.burn_all_checked(repo_filter, force, None)
    }

    pub(crate) fn burn_all_checked(
        &self,
        repo_filter: Option<&str>,
        force: bool,
        expected_instance_id: Option<&str>,
    ) -> Result<BurnAllResult> {
        let state = self.store().load_readonly()?;
        let targets: Vec<(String, String)> = state
            .workspaces
            .values()
            .filter(|ws| repo_filter.is_none_or(|r| ws.repo == r))
            .map(|ws| (ws.key(), ws.instance_id.clone()))
            .collect();
        // Check the same snapshot used to pin each target below. The shell may
        // have left its workspace before another process replaced it.
        if let Some(expected) = expected_instance_id
            && !targets.iter().any(|(_, id)| id == expected)
        {
            return Err(BayouError::WorkspaceNotFound("current".into()));
        }
        let mut burned = Vec::new();
        let mut skipped = Vec::new();
        for (key, instance_id) in targets {
            match self.burn_workspace(BurnOptions {
                target: Some(key.clone()),
                cwd: PathBuf::from("."),
                force,
                expected_instance_id: Some(instance_id),
                ..Default::default()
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
            .env(
                "BAYOU_EXPORTED_VARS",
                created
                    .env
                    .vars
                    .keys()
                    .map(String::as_str)
                    .chain(std::iter::once("BAYOU_EXPORTED_VARS"))
                    .collect::<Vec<_>>()
                    .join(" "),
            )
            .stdin(Stdio::inherit())
            .stderr(Stdio::inherit());
        if opts.redirect_child_stdout_to_stderr {
            cmd.stdout(Stdio::from(std::io::stderr()));
        } else {
            cmd.stdout(Stdio::inherit());
        }

        let burn_owned = |force: bool| {
            self.burn_workspace(BurnOptions {
                target: Some(key.clone()),
                cwd: opts.cwd.clone(),
                force,
                expected_instance_id: Some(instance_id.clone()),
                ..Default::default()
            })
        };

        // Spawn BEFORE ignoring SIGINT in the parent so the child inherits default SIGINT
        // behavior and actually receives Ctrl-C, while bayou survives to run cleanup.
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = burn_owned(true);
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
                let _ = burn_owned(true);
                return Err(err.into());
            }
        };

        match burn_owned(opts.force_burn) {
            // The original instance is gone after an in-shell burn, even if
            // another workspace now uses its name. Never suggest forcing that one.
            Ok(_) | Err(BayouError::WorkspaceNotFound(_)) => Ok(RunResult {
                workspace_key: key,
                mount_point,
                exit_code,
                burned: true,
                kept_reason: None,
                in_use: false,
            }),
            Err(err) => {
                let in_use = matches!(err, BayouError::BusyWorkspace { .. });
                let (BayouError::DirtyWorkspace { reason, .. }
                | BayouError::BusyWorkspace { detail: reason, .. }) = err
                else {
                    return Err(err);
                };
                Ok(RunResult {
                    workspace_key: key,
                    mount_point,
                    exit_code,
                    burned: false,
                    kept_reason: Some(reason),
                    in_use,
                })
            }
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
        let (ws, repo) = load_ws_and_repo(&state, &key)?;
        let effective = config::resolve_effective_config(
            &self.paths.global_config_path,
            &ws.repo,
            &repo.host_path,
        )?;
        let env = config::build_slot_env(&effective, &ws.repo, &ws.id, ws.slot, &ws.mount_point);
        Ok((ws, env, repo.host_path))
    }

    pub fn is_mounted(&self, ws: &WorkspaceRecord) -> bool {
        self.backend.is_mounted(&ws.mount_point)
    }

    pub fn list_workspaces(
        &self,
        repo_filter: Option<&str>,
        fast: bool,
    ) -> Result<Vec<WorkspaceView>> {
        let state = self.store().load_readonly()?;
        let now = now_epoch();
        let workspaces: Vec<_> = state
            .workspaces
            .values()
            .filter(|ws| repo_filter.is_none_or(|filter| ws.repo.eq_ignore_ascii_case(filter)))
            .collect();
        let mounts: Vec<_> = workspaces
            .iter()
            .map(|ws| (ws.mount_point.as_path(), ws.backing()))
            .collect();
        let mut configs = HashMap::new();
        let mut views = Vec::with_capacity(workspaces.len());
        let mut pending = Vec::new();
        for (ws, mount_res) in workspaces
            .into_iter()
            .zip(self.backend.mount_statuses(&mounts))
        {
            let mounted = matches!(mount_res, Ok(MountStatus::MountedExpected));
            let shadow_bytes = self.backend.physical_bytes(&ws.shadow_path);
            let (git_status, git_error) = match mount_res {
                Ok(MountStatus::MountedExpected) if !fast => {
                    if ws.clean_vol_modtime.is_some()
                        && self.backend.volume_modtime(&ws.mount_point) == ws.clean_vol_modtime
                    {
                        (
                            Some(WorkspaceGitStatus::clean(
                                ws.base_commit.clone(),
                                ws.branch.clone(),
                            )),
                            None,
                        )
                    } else {
                        let base_tree_oid = state
                            .repos
                            .get(&ws.repo)
                            .and_then(|r| ws_base_tree_oid(r, ws));
                        pending.push((views.len(), ws, base_tree_oid));
                        (None, None)
                    }
                }
                Ok(MountStatus::MountedForeign) => {
                    (None, Some("foreign volume mounted at path".to_string()))
                }
                Err(e) => (None, Some(format!("mount check failed: {e}"))),
                _ => (None, None),
            };
            let config = configs.entry(&ws.repo).or_insert_with(|| {
                let host_path = state
                    .repos
                    .get(&ws.repo)
                    .map_or(Path::new("."), |r| r.host_path.as_path());
                config::resolve_effective_config(
                    &self.paths.global_config_path,
                    &ws.repo,
                    host_path,
                )
                .ok()
            });
            let port = config
                .as_ref()
                .map(|c| config::build_slot_env(c, &ws.repo, &ws.id, ws.slot, &ws.mount_point).port)
                .unwrap_or(3000 + (ws.slot % 5000) as u16 * 10);

            views.push(WorkspaceView {
                key: ws.key(),
                id: ws.id.clone(),
                repo: ws.repo.clone(),
                branch: ws.branch.clone(),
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
        if pending.is_empty() {
            return Ok(views);
        }

        // Only scan workspaces that missed the clean-volume shortcut. Divide the
        // directory workers between scans and fill the rows in their original order.
        let budget = crate::fast_git::worker_count(16);
        let scans = pending.len().min(6).min(budget);
        let views = std::sync::Mutex::new(views);
        crate::fast_git::parallel_slice(
            &pending,
            scans,
            || (),
            |&(index, ws, base_tree_oid), ()| {
                let status = git::inspect_workspace_git_with_workers(
                    &ws.mount_point,
                    &ws.base_commit,
                    base_tree_oid,
                    state
                        .repos
                        .get(&ws.repo)
                        .map(|repo| repo.host_path.as_path()),
                    false,
                    budget / scans,
                );
                let mut rows = views.lock().unwrap();
                let row = &mut rows[index];
                match status {
                    Ok(st) => {
                        if let Some(branch) = &st.current_branch {
                            row.branch = Some(branch.clone());
                        }
                        row.git_status = Some(st);
                    }
                    Err(e) => row.git_error = Some(e.to_string()),
                }
                true
            },
            |()| (),
        );
        Ok(views.into_inner().unwrap())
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

        // One that is in use stops the removal, so find out before unmounting anything.
        let mut mounted = Vec::new();
        for key in &ws_keys {
            let ws = &guard.state.workspaces[key];
            leave(&ws.mount_point);
            if self.backend.mount_status(&ws.mount_point, &ws.backing())?
                == MountStatus::MountedExpected
            {
                self.check_not_in_use(ws, self.backend.open_processes(&ws.mount_point))?;
                mounted.push(key);
            }
        }
        let before = guard.state.clone();
        let repo_dirs = [
            self.paths.repo_bases_dir(&repo_name),
            self.paths.repo_shadows_dir(&repo_name),
            self.paths.repo_checkpoints_dir(&repo_name),
            self.paths.repo_mounts_dir(&repo_name),
        ];
        let removed = (|| -> Result<u64> {
            let mut reclaimed_bytes = 0;
            for key in &ws_keys {
                let pending = self
                    .burn_workspace_locked(&mut guard.state, key, true, None, None)
                    .map_err(|error| error.for_workspace(key))?;
                if let Some(backing) = &pending.still_attached {
                    self.backend
                        .eject(backing)
                        .map_err(|error| error.for_workspace(key))?;
                }
                reclaimed_bytes += pending.reclaimed_bytes;
            }
            for spare in &repo_record.spares {
                self.discard_spare(spare)
                    .map_err(|error| error.for_workspace(&spare.mount_point.to_string_lossy()))?;
            }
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
            Ok(reclaimed_bytes)
        })();
        let mut reclaimed_bytes = match removed {
            Ok(bytes) => bytes,
            Err(mut error) => {
                // No workspace was deleted or saved as gone. Mount them again before letting go of the
                // lock, or `gc --prune-unmounted` could take them for abandoned.
                guard.state = before;
                for key in mounted {
                    let restored = self.remount(&guard.state.workspaces[key]);
                    apply_restore_result(&mut guard.state, key, restored, &mut error);
                }
                // Some spares may be gone. The next refill replaces them all.
                for spare in &mut guard.state.repos.get_mut(&repo_name).unwrap().spares {
                    spare.ready = false;
                }
                let _ = guard.save();
                return Err(error);
            }
        };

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
        // An outdated spare would otherwise keep its whole base image from being reclaimed.
        if !dry_run {
            let state = self.store().load_readonly()?;
            let mut total = 0usize;
            for repo in state.repos.values().filter(|r| !r.spares.is_empty()) {
                let others = total;
                total += repo.spares.len();
                // One project's broken config must not stop the others from being cleaned up.
                let Ok(config) = config::resolve_effective_config(
                    &self.paths.global_config_path,
                    &repo.name,
                    &repo.host_path,
                ) else {
                    continue;
                };
                if let Some(_repo_lock) = self.store().try_lock_repo(&repo.name)? {
                    let room = config.max_spare_workspaces.saturating_sub(others);
                    let wanted = config.spare_workspaces.min(room);
                    let removed = self.retire_unusable_spares(&repo.name, wanted)?;
                    total = total.saturating_sub(removed);
                }
            }
        }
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
            .filter_map(
                |(k, ws)| match self.backend.mount_status(&ws.mount_point, &ws.backing()) {
                    Ok(MountStatus::MountedExpected) => None,
                    Ok(st) => Some((k.clone(), Some(st))),
                    Err(_) => Some((k.clone(), None)),
                },
            )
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
            let shadow_exists = match self.shadow_exists(&ws) {
                Ok(exists) => exists,
                Err(_) => {
                    unmounted_workspaces_preserved.push(key);
                    continue;
                }
            };
            let has_changes = shadow_exists || self.check_no_unfinished_fork(&ws).is_err();
            if has_changes && !prune_unmounted {
                unmounted_workspaces_preserved.push(key);
                continue;
            }
            // The volume can still be attached somewhere else. Its record is what finds it again.
            if !dry_run && self.backend.eject(&ws.backing()).is_err() {
                unmounted_workspaces_preserved.push(key);
                continue;
            }
            if shadow_exists {
                files_to_delete.push(ws.shadow_path.clone());
            }
            if !dry_run {
                let _ = fs::remove_dir(&ws.mount_point);
                guard.state.workspaces.remove(&key);
                if let Some(repo) = guard.state.repos.get(&ws.repo).filter(|_| ws.pinned) {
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
            let (removed_gens, unpinned) =
                prune_unreferenced_generations(&mut guard.state, repo_name, dry_run);
            old_generations_removed += removed_gens;
            if !dry_run && let Some(repo) = guard.state.repos.get(repo_name) {
                for suffix in unpinned {
                    host_unpins.push((repo.host_path.clone(), format!("{repo_name}/{suffix}")));
                }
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
                self.backend
                    .mount_status(&ws.mount_point, &ws.backing())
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
            spare_workspaces: state
                .repos
                .values()
                .flat_map(|repo| &repo.spares)
                .filter(|spare| spare.ready && self.backend.is_mounted(&spare.mount_point))
                .count(),
            unmounted_workspaces,
            orphan_files,
            total_disk_bytes,
        })
    }
}

#[derive(Clone, Copy)]
struct BurnCheck<'a> {
    ws: &'a WorkspaceRecord,
    repo: &'a RepoRecord,
    key: &'a str,
    force: bool,
    save_branch: Option<&'a str>,
    was_unmounted: bool,
    base_tree_oid: Option<&'a str>,
}

/// What checking an unmounted workspace came to.
#[derive(Default)]
struct FrozenCheck {
    /// The branch and commit its work was saved to.
    saved: Option<(String, String)>,
    /// The workspace's volume, if something kept it from being ejected.
    still_attached: Option<ExpectedBacking>,
}

struct PendingBurn {
    workspace_key: String,
    ws_id: String,
    repo: String,
    host_path: PathBuf,
    mount_point: PathBuf,
    shadow_to_delete: PathBuf,
    was_mounted: bool,
    /// The volume is unmounted, but its image is still to be ejected.
    still_attached: Option<ExpectedBacking>,
    pinned: bool,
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

fn load_ws_and_repo(state: &BayouState, key: &str) -> Result<(WorkspaceRecord, RepoRecord)> {
    let ws = state
        .workspaces
        .get(key)
        .cloned()
        .ok_or_else(|| BayouError::WorkspaceNotFound(key.to_string()))?;
    let repo = state
        .repos
        .get(&ws.repo)
        .cloned()
        .ok_or_else(|| BayouError::RepoNotFound(ws.repo.clone()))?;
    Ok((ws, repo))
}

fn host_exclude_path(git_objects_dir: &Path) -> Option<PathBuf> {
    git_objects_dir
        .parent()
        .map(|common| common.join("info/exclude"))
}

fn ws_base_tree_oid<'a>(repo: &'a RepoRecord, ws: &WorkspaceRecord) -> Option<&'a str> {
    repo.generations
        .iter()
        .find(|g| g.id == ws.generation_id && g.head_commit == ws.base_commit)
        .and_then(|g| g.base_tree_oid.as_deref())
}

fn allocate_workspace_name(
    state: &mut BayouState,
    repo_name: &str,
    host_path: &Path,
    raw_name: Option<&str>,
    auto_prefix: &str,
    default_branch: Option<String>,
) -> Result<(String, Option<String>)> {
    if let Some(raw) = raw_name {
        let slug = sanitize_slug(raw)?;
        if workspace_exists_case_insensitive(state, repo_name, &slug) {
            return Err(BayouError::WorkspaceAlreadyExists(workspace_key(
                repo_name, &slug,
            )));
        }
        let branch =
            git::is_valid_branch_name(host_path, raw.trim()).then(|| raw.trim().to_string());
        Ok((slug, branch))
    } else {
        let id = loop {
            let candidate = state.repos.get_mut(repo_name).unwrap().next_id(auto_prefix);
            if !workspace_exists_case_insensitive(state, repo_name, &candidate) {
                break candidate;
            }
        };
        Ok((id, default_branch))
    }
}

fn check_status_burnable(
    status: &WorkspaceGitStatus,
    key: &str,
    save_branch: Option<&str>,
    force: bool,
    was_unmounted: bool,
) -> Result<()> {
    if force {
        return Ok(());
    }
    if let Some(branch) = save_branch {
        if status.has_work_outside_head() {
            let reason = status
                .work_outside_head_reason()
                .unwrap_or_else(|| "unsaved work outside HEAD".to_string());
            let action = if was_unmounted {
                format!("run `bayou resume {key}` first")
            } else {
                "resolve it first".to_string()
            };
            return Err(BayouError::DirtyWorkspace {
                name: key.to_string(),
                reason,
                hint: format!(
                    "saving HEAD to '{branch}' would discard this work; {action} or pass `--force` to save HEAD anyway"
                ),
            });
        }
    } else if let Some(reason) = status.unsaved_reason() {
        return Err(if was_unmounted {
            BayouError::DirtyWorkspace {
                name: key.to_string(),
                reason: format!("{reason} (workspace was unmounted)"),
                hint: format!(
                    "run `bayou resume {key}` to inspect/push, `bayou burn {key} --save <branch>`, or `--force` to discard"
                ),
            }
        } else {
            BayouError::DirtyWorkspace {
                name: key.to_string(),
                reason,
                hint: status.actionable_hint(key),
            }
        });
    }
    Ok(())
}

fn apply_restore_result(
    state: &mut BayouState,
    key: &str,
    restore_res: Result<Option<String>>,
    err: &mut BayouError,
) {
    match restore_res {
        Ok(Some(new_dev)) => {
            if let Some(ws_mut) = state.workspaces.get_mut(key) {
                ws_mut.device = new_dev;
            }
        }
        Ok(None) => {}
        Err(restore_err) => {
            let note = format!(
                "(note: workspace could not be remounted automatically: {restore_err}; run `bayou resume {key}` first)"
            );
            match err {
                BayouError::DirtyWorkspace { hint, .. } => *hint = format!("{hint} {note}"),
                BayouError::BusyWorkspace { detail, .. } => *detail = format!("{detail} {note}"),
                _ => *err = BayouError::Backend(format!("{err} {note}")),
            }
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

/// Find (and when `!dry_run`, remove) unreferenced old generations from `state`, returning
/// `(removed_generation_count, ref_suffixes_to_unpin)`.
fn prune_unreferenced_generations(
    state: &mut BayouState,
    repo_name: &str,
    dry_run: bool,
) -> (usize, Vec<String>) {
    let live_gen_ids: HashSet<String> = state
        .workspaces
        .values()
        .filter(|ws| ws.repo == repo_name)
        .map(|ws| ws.generation_id.clone())
        .collect();

    let mut removed_gens = 0usize;
    let mut unpin = Vec::new();
    if let Some(repo) = state.repos.get_mut(repo_name) {
        let active_id = repo.active_generation_id.clone();
        let is_live = |g: &BaseGeneration| g.id == active_id || live_gen_ids.contains(&g.id);
        for g in repo.generations.iter().filter(|g| !is_live(g)) {
            removed_gens += 1;
            unpin.push(g.id.clone());
            unpin.extend(g.sync_layers.iter().map(|l| l.id.clone()));
        }
        if !dry_run {
            repo.generations.retain(is_live);
        }
    }
    (removed_gens, unpin)
}

fn collect_unreferenced_repo_files<B: StorageBackend>(
    backend: &B,
    paths: &BayouPaths,
    state: &BayouState,
    repo_name: &str,
) -> Result<Vec<PathBuf>> {
    // Compare names, which are unique within a repository. A recorded path can stop resolving, for
    // example once a symlink it went through is gone, and must not make live work look unused.
    let referenced: HashSet<_> = StateStore::referenced_files(state, repo_name)
        .iter()
        .filter_map(|path| path.file_name().map(ToOwned::to_owned))
        .collect();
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
            if path.is_file() && !referenced.contains(&entry.file_name()) {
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
        return crate::fast_git::hex_encode(&buf);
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

/// Run a command to its end. A pipe would also wait for anything it left running, so its errors go to
/// a file.
fn run_shell_command(cmd: &str, cwd: &Path) -> Result<()> {
    let scratch = PrivateTempDir::new(&std::env::temp_dir(), "warm")?;
    let errors = scratch.path().join("stderr");
    let status = Command::new("/bin/sh")
        .args(["-c", cmd])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&errors)?)
        .status()?;
    if !status.success() {
        return Err(BayouError::CommandFailed {
            cmd: cmd.to_string(),
            code: status.code(),
            stderr: String::from_utf8_lossy(&fs::read(&errors)?)
                .trim()
                .to_string(),
        });
    }
    Ok(())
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

fn pick_unique_repo(matches: &[&str], dir: &Path) -> Result<Option<String>> {
    match matches {
        [] => Ok(None),
        [only] => Ok(Some((*only).to_string())),
        many => Err(BayouError::InvalidInput(format!(
            "multiple repositories share '{}'; pass `-r <repo>` (matching: {})",
            dir.display(),
            many.join(", ")
        ))),
    }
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

    let matching_repos: Vec<(&str, usize)> = state
        .repos
        .iter()
        .filter(|(_, r)| path_starts_with_canon(&canon_cwd, &r.host_path))
        .map(|(name, r)| (name.as_str(), r.host_path.as_os_str().len()))
        .collect();
    if let Some(max_len) = matching_repos.iter().map(|(_, len)| *len).max() {
        let best: Vec<&str> = matching_repos
            .iter()
            .filter(|(_, len)| *len == max_len)
            .map(|(name, _)| *name)
            .collect();
        if let Some(repo) = pick_unique_repo(&best, cwd)? {
            return Ok(repo);
        }
    }

    if let Ok(root) = git::find_repo_root(&canon_cwd) {
        let root_matches: Vec<&str> = state
            .repos
            .iter()
            .filter(|(_, r)| r.host_path == root)
            .map(|(name, _)| name.as_str())
            .collect();
        if let Some(repo) = pick_unique_repo(&root_matches, &root)? {
            return Ok(repo);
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

fn find_workspace_in_repo(
    state: &BayouState,
    repo: &str,
    q: &str,
    q_canon: &Path,
) -> Option<String> {
    let candidates = [
        q.strip_prefix(&format!("{repo}/"))
            .map(|s| workspace_key(repo, s)),
        Some(workspace_key(repo, q)),
        sanitize_slug(q).ok().map(|s| workspace_key(repo, &s)),
    ];
    for key in candidates.into_iter().flatten() {
        if state.workspaces.contains_key(&key) {
            return Some(key);
        }
    }
    state
        .workspaces
        .values()
        .find(|ws| {
            ws.repo == repo
                && (ws.branch.as_deref() == Some(q) || path_equals_canon(q_canon, &ws.mount_point))
        })
        .map(WorkspaceRecord::key)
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
        let required_repo = repo_filter
            .map(|raw| resolve_repo_name(state, Some(raw), &canon_cwd))
            .transpose()?;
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

    let q_path = Path::new(q);
    let q_canon = fs::canonicalize(q_path).unwrap_or_else(|_| q_path.to_path_buf());

    // 1. If the caller specified `-r <repo>`, enforce that scope FIRST so `burn -r app feat/login`
    // can never accidentally match a workspace named `login` in a different repo named `feat`!
    if let Some(raw_repo) = repo_filter {
        let repo = resolve_repo_name(state, Some(raw_repo), &canon_cwd)?;
        return find_workspace_in_repo(state, &repo, q, &q_canon)
            .ok_or_else(|| BayouError::WorkspaceNotFound(workspace_key(&repo, q)));
    }

    // 2. Exact key match ("repo/id") or unique mount_point path match.
    if state.workspaces.contains_key(q) {
        return Ok(q.to_string());
    }
    if let Some(ws) = state
        .workspaces
        .values()
        .find(|ws| path_equals_canon(&q_canon, &ws.mount_point))
    {
        return Ok(ws.key());
    }

    // 3. Match within the inferred repository if `cwd` maps unambiguously to one.
    if let Ok(inferred_repo) = resolve_repo_name(state, None, &canon_cwd)
        && let Some(found) = find_workspace_in_repo(state, &inferred_repo, q, &q_canon)
    {
        return Ok(found);
    }

    // 4. Cross-repo unambiguous match on id, slug, or branch name.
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

/// Resolve the workspace that a burn names. `resolve_workspace_key` finds the best match among the
/// workspaces there are. Here a target means one workspace, whether or not it still exists, so that
/// repeating a burn never burns a different one.
pub fn resolve_burn_key(
    state: &BayouState,
    target: Option<&str>,
    repo_filter: Option<&str>,
    cwd: &Path,
) -> Result<String> {
    let Some(target) = target else {
        return resolve_workspace_key(state, None, repo_filter, cwd);
    };
    let explicit_repo = repo_filter
        .map(|raw| resolve_repo_name(state, Some(raw), cwd))
        .transpose()?;

    // No name starts with a dot or a slash.
    let path = Path::new(target);
    if path.is_absolute() || target.starts_with('.') {
        let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        return state
            .workspaces
            .values()
            .filter(|ws| explicit_repo.as_ref().is_none_or(|repo| *repo == ws.repo))
            .find(|ws| path_equals_canon(&path, &ws.mount_point))
            .map(WorkspaceRecord::key)
            .ok_or_else(|| BayouError::WorkspaceNotFound(target.to_owned()));
    }

    // `-r app feat/login` is a name in `app`, even if there is a repository called `feat`.
    let full_name = target
        .split_once('/')
        .filter(|(repo, _)| match &explicit_repo {
            Some(explicit) => repo == explicit,
            None => state.repos.contains_key(*repo),
        });
    let (repo, id) = match (full_name, explicit_repo) {
        // A full name holds the ID itself, which an older Bayou may have formed differently.
        (Some((repo, id)), _) => (Some(repo.to_owned()), id.to_owned()),
        (None, Some(repo)) => (Some(repo), sanitize_slug(target)?),
        (None, None) => (current_repo(state, cwd)?, sanitize_slug(target)?),
    };
    let mut named = state
        .workspaces
        .values()
        .filter(|ws| ws.id == id && repo.as_ref().is_none_or(|repo| *repo == ws.repo));
    if let (Some(ws), None) = (named.next(), named.next()) {
        return Ok(ws.key());
    }
    let target = target.to_owned();
    match resolve_workspace_key(state, Some(&target), repo_filter, cwd) {
        Ok(found) => Err(BayouError::OtherWorkspace { target, found }),
        // Only one workspace could have been meant, however many have a similar name.
        Err(_) if repo.is_some() => Err(BayouError::WorkspaceNotFound(target)),
        Err(error) => Err(error),
    }
}

/// The repository `cwd` belongs to, or `None` outside of all of them. Fails if several share it.
fn current_repo(state: &BayouState, cwd: &Path) -> Result<Option<String>> {
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    match resolve_repo_name(state, None, cwd) {
        Ok(repo) => Ok(Some(repo)),
        Err(error) => {
            let shared = state
                .repos
                .values()
                .any(|repo| path_starts_with_canon(&canon_cwd, &repo.host_path));
            if shared { Err(error) } else { Ok(None) }
        }
    }
}

/// Move Bayou itself out of a workspace, so that it and the tools it starts don't keep it in use.
fn leave(mount_point: &Path) {
    // A folder that has been deleted has no path, but still counts as being in there.
    let elsewhere =
        std::env::current_dir().is_ok_and(|cwd| !path_starts_with_canon(&cwd, mount_point));
    if !elsewhere {
        let _ = std::env::set_current_dir("/");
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
    use crate::backend::{FrozenMountHandle, HeldDevice};
    use std::collections::HashMap;
    use std::fs::{File, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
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
        open_processes: Mutex<HashMap<PathBuf, Vec<OpenProcess>>>,
        next_disk: Mutex<u32>,
        fail_mount_status: Mutex<bool>,
        fail_attach: Mutex<bool>,
        vol_modtime: Mutex<Option<(i64, i64)>>,
        /// Optional one-shot file write injected right before `detach` snapshots the mount,
        /// simulating a racing editor writing between mounted check and eject.
        pre_detach_write: Mutex<Option<(PathBuf, PathBuf, Vec<u8>)>>,
        /// Another program moves this mount to the second path right before it is unmounted.
        moved_before_unmount: Mutex<Option<(PathBuf, PathBuf)>>,
        /// Runs once, when a volume is next attached.
        on_attach: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Unmount a volume that is to be checked, but fail to mount it for that.
        fail_freeze: Mutex<bool>,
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

        fn volume_modtime(&self, _mount_point: &Path) -> Option<(i64, i64)> {
            *self.vol_modtime.lock().unwrap()
        }

        fn attach(&self, spec: &AttachSpec) -> Result<AttachedVolume> {
            if *self.fail_attach.lock().unwrap() {
                return Err(BayouError::Backend("simulated attach failure".into()));
            }
            if let Some(on_attach) = self.on_attach.lock().unwrap().take() {
                on_attach();
            }
            fs::create_dir_all(&spec.mount_point)?;
            let layers = self.layers.lock().unwrap();
            let mut merged = merge_layers(&layers, &spec.base_image, &spec.readonly_shadows);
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

        fn rename_mount(&self, from: &Path, to: &Path) -> Result<()> {
            let mut mounts = self.mounts.lock().unwrap();
            fs::rename(from, to)?;
            let mount = mounts.remove(from).expect("renaming an unmounted path");
            mounts.insert(to.to_path_buf(), mount);
            Ok(())
        }

        fn eject(&self, expected: &ExpectedBacking) -> Result<()> {
            let mounts = self.mounts.lock().unwrap();
            let mount_point = mounts
                .iter()
                .find_map(|(path, mount)| (&mount.backing == expected).then(|| path.clone()));
            drop(mounts);
            let Some(mount_point) = mount_point else {
                return Ok(());
            };
            self.detach(expected, &mount_point)
        }

        fn hold_device(&self, mount_point: &Path) -> Option<HeldDevice> {
            let moved = self.moved_before_unmount.lock().unwrap();
            let will_move = moved.as_ref().is_some_and(|(from, _)| from == mount_point);
            (will_move || *self.fail_freeze.lock().unwrap()).then(|| HeldDevice {
                path: "/dev/mockdisk1s1".to_owned(),
                file: File::open("/dev/null").unwrap(),
            })
        }

        fn freeze_mount_readonly(
            &self,
            _device: HeldDevice,
            expected: &ExpectedBacking,
            _mount_point: &Path,
            _inspect_mount: &Path,
        ) -> Result<Option<FrozenMountHandle>> {
            self.eject(expected)?;
            Err(BayouError::Backend("simulated mount failure".into()))
        }

        fn unmount(&self, _device: HeldDevice, _mount_point: &Path) -> Result<bool> {
            let (from, to) = self.moved_before_unmount.lock().unwrap().take().unwrap();
            self.rename_mount(&from, &to)?;
            Ok(false)
        }

        fn detach(&self, expected: &ExpectedBacking, mount_point: &Path) -> Result<()> {
            let open = self.open_processes(mount_point);
            if !open.is_empty() {
                return Err(BayouError::BusyWorkspace {
                    name: mount_point.display().to_string(),
                    detail: in_use_by(&open),
                });
            }
            if !self.is_mounted(mount_point) {
                return self.eject(expected);
            }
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
            let merged = merge_layers(&layers, base_image, shadows);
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

        fn open_processes(&self, mount_point: &Path) -> Vec<OpenProcess> {
            self.open_processes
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

    fn merge_layers(
        layers: &HashMap<PathBuf, HashMap<PathBuf, Vec<u8>>>,
        base: &Path,
        shadows: &[PathBuf],
    ) -> HashMap<PathBuf, Vec<u8>> {
        let mut merged = layers.get(base).cloned().unwrap_or_default();
        for s in shadows {
            if let Some(delta) = layers.get(s) {
                merged.extend(delta.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
        }
        merged
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let _ = git_output(dir, args);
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

    fn commit_file(dir: &Path, rel: &str, content: &str, msg: &str) -> String {
        fs::write(dir.join(rel), content).unwrap();
        run_git(dir, &["add", "--", rel]);
        run_git(dir, &["commit", "-q", "-m", msg]);
        git_output(dir, &["rev-parse", "HEAD"])
    }

    fn init_simple_repo(dir: &Path, extra_init: &[&str]) {
        fs::create_dir_all(dir).unwrap();
        let mut args = vec!["init", "-b", "main"];
        args.extend_from_slice(extra_init);
        run_git(dir, &args);
        run_git(dir, &["config", "user.name", "Test"]);
        run_git(dir, &["config", "user.email", "test@bayou.local"]);
    }

    fn setup_host_with_remote(tmp: &Path) -> (PathBuf, PathBuf) {
        let remote = tmp.join("origin.git");
        fs::create_dir_all(&remote).unwrap();
        run_git(&remote, &["init", "--bare", "-b", "main"]);

        let host = tmp.join("monorepo");
        fs::create_dir_all(host.join("node_modules/pkg")).unwrap();
        init_simple_repo(&host, &[]);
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

    struct TestCtx {
        tmp: TempDir,
        host: PathBuf,
        remote: PathBuf,
        engine: BayouEngine<MockBackend>,
    }

    impl TestCtx {
        fn uninit() -> Self {
            let tmp = TempDir::new().unwrap();
            let (host, remote) = setup_host_with_remote(tmp.path());
            let paths =
                BayouPaths::with_root(tmp.path().join("bayou"), tmp.path().join("config.toml"));
            Self {
                tmp,
                host,
                remote,
                engine: BayouEngine::new(paths, MockBackend::default()),
            }
        }

        fn new() -> Self {
            let ctx = Self::uninit();
            ctx.init(&ctx.host, None).unwrap();
            ctx
        }

        fn init(&self, repo_path: &Path, name: Option<&str>) -> Result<InitResult> {
            self.engine.init_repo(InitOptions {
                repo_path: repo_path.to_path_buf(),
                name: name.map(str::to_owned),
                size: None,
                warm_cmd: None,
                remote: None,
            })
        }

        fn new_ws(&self, name: &str) -> CreateWorkspaceResult {
            self.new_ws_in(None, &self.host, name)
        }

        fn new_ws_in(&self, repo: Option<&str>, cwd: &Path, name: &str) -> CreateWorkspaceResult {
            self.engine
                .create_workspace(CreateWorkspaceOptions {
                    repo: repo.map(str::to_owned),
                    cwd: cwd.to_path_buf(),
                    name: Some(name.into()),
                    git_ref: None,
                    owner_pid: None,
                })
                .unwrap()
        }

        fn burn(&self, target: &str) -> Result<BurnResult> {
            self.engine.burn_workspace(BurnOptions {
                target: Some(target.into()),
                cwd: self.host.clone(),
                ..Default::default()
            })
        }

        fn burn_force(&self, target: &str) -> Result<BurnResult> {
            self.engine.burn_workspace(BurnOptions {
                target: Some(target.into()),
                cwd: self.host.clone(),
                force: true,
                ..Default::default()
            })
        }

        fn burn_save(&self, target: &str, branch: &str, force: bool) -> Result<BurnResult> {
            self.engine.burn_workspace(BurnOptions {
                target: Some(target.into()),
                cwd: self.host.clone(),
                force,
                save_branch: Some(branch.into()),
                ..Default::default()
            })
        }

        fn push(&self, target: &str) -> Result<PushResult> {
            self.engine.push_workspace(PushOptions {
                target: Some(target.into()),
                repo: None,
                cwd: self.host.clone(),
                branch: None,
                force_with_lease: false,
            })
        }

        fn fork(&self, source: &str, new_name: &str) -> Result<CreateWorkspaceResult> {
            self.engine.fork_workspace(ForkOptions {
                source: Some(source.into()),
                repo: None,
                cwd: self.host.clone(),
                new_name: Some(new_name.into()),
                expected_instance_id: None,
            })
        }

        fn sync(&self) -> SyncResult {
            self.engine
                .sync_repo(SyncOptions {
                    repo: None,
                    cwd: self.host.clone(),
                    branch: None,
                    no_compact: false,
                    force_warm: false,
                })
                .unwrap()
        }
    }

    impl TestCtx {
        fn spares(&self, repo: &str) -> Vec<SpareRecord> {
            let state = self.engine.store().load_readonly().unwrap();
            state.repos[repo].spares.clone()
        }

        fn refill(&self) -> Vec<SpareRecord> {
            self.engine.refill_spares("monorepo").unwrap();
            self.spares("monorepo")
        }

        fn set_modtime(&self, time: i64) {
            *self.engine.backend.vol_modtime.lock().unwrap() = Some((time, 0));
        }

        fn set_config(&self, toml: &str) {
            fs::write(self.tmp.path().join("config.toml"), toml).unwrap();
        }

        fn set_busy(&self, mount_point: &Path) {
            let mut busy = self.engine.backend.open_processes.lock().unwrap();
            let node = OpenProcess {
                pid: 4242,
                name: "node".into(),
            };
            busy.insert(mount_point.to_path_buf(), vec![node]);
        }
    }

    #[test]
    fn new_claims_a_spare_and_a_mistyped_ref_does_not_waste_it() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        let spares = ctx.refill();
        assert_eq!(spares.len(), 2);

        let mistyped = ctx.engine.create_workspace(CreateWorkspaceOptions {
            repo: None,
            cwd: ctx.host.clone(),
            name: Some("typo".into()),
            git_ref: Some("no-such-ref".into()),
            owner_pid: None,
        });
        assert!(mistyped.is_err());
        assert_eq!(ctx.spares("monorepo"), spares);

        let ws = ctx.new_ws("feat/login").workspace;
        assert_eq!(ws.shadow_path, spares[0].shadow_path);
        assert!(!spares[0].mount_point.exists());
        assert!(ws.mount_point.join("node_modules/pkg/index.js").exists());
        assert_eq!(git_output(&ws.mount_point, &["status", "--porcelain"]), "");
        assert_eq!(ctx.spares("monorepo"), spares[1..]);

        // The usual protection applies, and cleaning up leaves the other spare alone.
        fs::write(ws.mount_point.join("app.ts"), "work\n").unwrap();
        ctx.set_modtime(2);
        assert!(matches!(
            ctx.burn("feat-login"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&ws.mount_point, &["checkout", "--", "app.ts"]);
        ctx.burn("feat-login").unwrap();
        ctx.set_modtime(1);
        ctx.engine.gc(false, false).unwrap();
        assert_eq!(ctx.refill()[0], spares[1]);
        assert!(spares[1].shadow_path.exists());
    }

    #[test]
    fn only_untouched_current_spares_are_claimed_and_the_rest_are_replaced() {
        let ctx = TestCtx::new();
        let assert_replaced = |old: &[SpareRecord], name: &str| {
            let shadow = ctx.new_ws(name).workspace.shadow_path;
            assert!(old.iter().all(|spare| spare.shadow_path != shadow));
            let new = ctx.refill();
            assert_eq!(new.len(), 2);
            for spare in old {
                assert!(!new.contains(spare) && !spare.shadow_path.exists());
                assert!(!ctx.engine.backend.is_mounted(&spare.mount_point));
            }
            new
        };

        // Without a seal there is no telling whether anything wrote to it.
        let spares = ctx.refill();
        assert_ne!(
            ctx.new_ws("no-seal").workspace.shadow_path,
            spares[0].shadow_path
        );

        ctx.set_modtime(1);
        let spares = assert_replaced(&spares, "sealed");
        ctx.set_modtime(2);
        let spares = assert_replaced(&spares, "after-a-write");

        commit_file(&ctx.host, "app.ts", "export const v = 2;\n", "v2");
        run_git(&ctx.host, &["push", "-q", "origin", "main"]);
        ctx.sync();
        let spares = assert_replaced(&spares, "after-a-sync");

        ctx.engine.backend.simulate_reboot();
        assert_replaced(&spares, "after-a-reboot");
    }

    #[test]
    fn refill_cleans_up_after_a_crash_or_a_failed_build() {
        let ctx = TestCtx::new();
        *ctx.engine.backend.fail_attach.lock().unwrap() = true;
        assert!(ctx.engine.refill_spares("monorepo").is_err());
        assert!(ctx.spares("monorepo").is_empty());
        *ctx.engine.backend.fail_attach.lock().unwrap() = false;

        // A refill died while building the second one.
        ctx.set_modtime(1);
        let spares = ctx.refill();
        ctx.engine
            .update_spares("monorepo", |spares| spares[1].ready = false)
            .unwrap();
        let rebuilt = ctx.refill();
        assert_eq!((rebuilt.len(), &rebuilt[0]), (2, &spares[0]));
        assert!(!spares[1].shadow_path.exists());
        assert!(!ctx.engine.backend.is_mounted(&spares[1].mount_point));
    }

    #[test]
    fn a_new_that_died_before_moving_its_spare_can_be_resumed_or_cleaned_up() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        // The workspace is on record, but its volume is still at the spare's hidden path.
        let die_before_the_move = |name: &str| {
            let spare = ctx.refill().remove(0);
            let ws = ctx.new_ws(name).workspace;
            assert_eq!(ws.shadow_path, spare.shadow_path);
            let backend = &ctx.engine.backend;
            backend
                .rename_mount(&ws.mount_point, &spare.mount_point)
                .unwrap();
            (ws, spare.mount_point)
        };
        let is_gone = |(ws, hidden): &(WorkspaceRecord, PathBuf)| {
            !ctx.engine.backend.is_mounted(hidden) && !ws.shadow_path.exists()
        };

        let resumed = die_before_the_move("resumed");
        ctx.engine
            .resume_workspace(Some("resumed"), None, &ctx.host)
            .unwrap();
        assert!(ctx.engine.backend.is_mounted(&resumed.0.mount_point));

        let forked = die_before_the_move("forked");
        ctx.set_busy(&forked.1);
        assert!(ctx.fork("forked", "child").is_err());
        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.fork("forked", "child").unwrap();
        assert!(!ctx.engine.backend.is_mounted(&forked.1));

        let burned = die_before_the_move("burned");
        ctx.burn("burned").unwrap();
        assert!(is_gone(&burned));

        // Its record is what finds the volume, so it stays for as long as the volume does.
        let pruned = die_before_the_move("pruned");
        ctx.set_busy(&pruned.1);
        let kept = ctx.engine.gc(false, true).unwrap();
        assert_eq!(kept.unmounted_workspaces_preserved, ["monorepo/pruned"]);
        assert!(pruned.0.shadow_path.exists());
        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.engine.gc(false, true).unwrap();
        assert!(is_gone(&pruned));

        ctx.engine.remove_repo("monorepo", true).unwrap();
        assert!(ctx.engine.backend.mounts.lock().unwrap().is_empty());
    }

    #[test]
    fn work_left_by_an_interrupted_fork_is_only_discarded_by_force() {
        let ctx = TestCtx::new();
        let checkpoints = ctx.engine.paths.repo_checkpoints_dir("monorepo");
        fs::create_dir_all(&checkpoints).unwrap();
        let left_behind = checkpoints.join("fork-live-x.shadow");
        // Once where it was recorded, and once where a symlink on the way there is gone.
        for recorded in [checkpoints.clone(), ctx.tmp.path().join("gone")] {
            let shadow = ctx.new_ws("work").workspace.shadow_path;
            fs::write(&left_behind, b"mock-shadow").unwrap();
            let mut guard = ctx.engine.store().lock().unwrap();
            let ws = guard.state.workspaces.get_mut("monorepo/work").unwrap();
            ws.pending_shadows = ["ckpt-x.shadow", "fork-live-x.shadow"]
                .map(|name| recorded.join(name))
                .to_vec();
            guard.commit().unwrap();

            for refused in [
                ctx.burn("work").unwrap_err(),
                ctx.fork("work", "copy").unwrap_err(),
            ] {
                assert!(refused.to_string().contains("interrupted"), "{refused}");
            }
            ctx.engine.backend.simulate_reboot();
            fs::remove_file(&shadow).unwrap();
            let kept = ctx.engine.gc(false, false).unwrap();
            assert_eq!(kept.unmounted_workspaces_preserved, ["monorepo/work"]);
            assert!(left_behind.exists());

            ctx.burn_force("work").unwrap();
            assert!(!left_behind.exists());
        }
    }

    #[test]
    fn a_shadow_that_is_not_where_it_was_recorded_is_never_swept() {
        let ctx = TestCtx::new();
        let shadow = ctx.new_ws("work").workspace.shadow_path;
        ctx.engine.backend.simulate_reboot();
        // As when `BAYOU_HOME` was a symlink that now leads to another home.
        let elsewhere = ctx.tmp.path().join("other-home/shadows/monorepo");
        fs::create_dir_all(&elsewhere).unwrap();
        let mut guard = ctx.engine.store().lock().unwrap();
        let ws = guard.state.workspaces.get_mut("monorepo/work").unwrap();
        ws.shadow_path = elsewhere.join(shadow.file_name().unwrap());
        let ws = ws.clone();
        guard.commit().unwrap();

        // The other home may even have a file of the same name.
        let namesake = elsewhere.join(shadow.file_name().unwrap());
        for namesake_exists in [false, true] {
            if namesake_exists {
                fs::write(&namesake, b"mock-shadow").unwrap();
            }
            for prune in [false, true] {
                let kept = ctx.engine.gc(false, prune).unwrap();
                assert_eq!(kept.unmounted_workspaces_preserved, ["monorepo/work"]);
            }
            let refused = ctx.burn("work").unwrap_err().to_string();
            assert!(refused.contains(shadow.to_str().unwrap()), "{refused}");
            assert!(shadow.exists());
        }
        // Which can be the one that is mounted.
        let backend = &ctx.engine.backend;
        backend.mount_foreign(&ws.mount_point, ws.base_image, ws.shadow_path);
        for refused in [
            ctx.burn_force("work").unwrap_err(),
            ctx.fork("work", "copy").unwrap_err(),
        ] {
            let refused = refused.to_string();
            assert!(refused.contains(shadow.to_str().unwrap()), "{refused}");
        }
        assert!(shadow.exists() && namesake.exists());
    }

    #[test]
    fn refill_reclaims_an_old_base_once_nothing_uses_it() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        ctx.set_config("[defaults]\nmax_sync_depth = 1\n");
        let compact = |version: &str| {
            commit_file(&ctx.host, "app.ts", version, "next");
            run_git(&ctx.host, &["push", "-q", "origin", "main"]);
            assert!(ctx.sync().compacted);
        };

        // One spare on the old base is in use when the others are replaced.
        let old = ctx.refill();
        ctx.set_busy(&old[0].mount_point);
        compact("two\n");
        ctx.refill();
        assert!(old[0].base_image.exists());
        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.refill();
        assert!(!old[0].base_image.exists());

        // The last workspace on the old base is burned while a refill is running.
        let ws = ctx.new_ws("last").workspace;
        compact("three\n");
        ctx.refill();
        let refill_running = ctx.engine.store().lock_repo("monorepo").unwrap();
        ctx.burn("last").unwrap();
        assert!(ws.base_image.exists());
        drop(refill_running);
        ctx.refill();
        assert!(!ws.base_image.exists());
    }

    #[test]
    fn a_spare_in_use_is_kept_until_it_is_free_and_never_piles_up() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        let spares = ctx.refill();
        let busy = &spares[0].mount_point;
        ctx.set_busy(busy);
        ctx.set_config("[defaults]\nspare_workspaces = 0\n");
        for _ in 0..3 {
            let left = ctx.refill();
            assert_eq!(left.len(), 1);
            assert!(!left[0].ready && ctx.engine.backend.is_mounted(busy));
        }
        assert_ne!(ctx.new_ws("a").workspace.shadow_path, spares[0].shadow_path);

        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.engine.gc(false, false).unwrap();
        assert!(ctx.spares("monorepo").is_empty() && !spares[0].shadow_path.exists());
    }

    #[test]
    fn spares_stay_within_the_limit_for_all_repositories() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        ctx.init(&ctx.host, Some("other")).unwrap();
        ctx.init(&ctx.host, Some("third")).unwrap();
        ctx.set_config("max_spare_workspaces = 3\n");
        // A project can ask for any number, but only the user's own config sets the limit.
        fs::write(ctx.host.join(".bayou.toml"), "spare_workspaces = 50\n").unwrap();

        let counts = || ["other", "monorepo", "third"].map(|repo| ctx.spares(repo).len());
        ctx.engine.refill_spares("other").unwrap();
        assert_eq!(counts(), [3, 0, 0]);
        // Whoever asks next gets one, even if the oldest is in use, and asking again takes no more
        // than a fair share.
        ctx.set_busy(&ctx.spares("other")[0].mount_point);
        for repo in ["monorepo", "other", "monorepo"] {
            ctx.engine.refill_spares(repo).unwrap();
            assert_eq!(counts(), [2, 1, 0]);
        }

        // A busy repository's spares are left alone.
        let busy = ["other", "monorepo"].map(|repo| ctx.engine.store().lock_repo(repo).unwrap());
        ctx.engine.refill_spares("third").unwrap();
        assert_eq!(counts(), [2, 1, 0]);
        drop(busy);
        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.engine.refill_spares("third").unwrap();
        assert_eq!(counts(), [1, 1, 1]);

        // Lowering the limit takes effect at the next `gc`, which a broken project can't stop.
        ctx.set_config("max_spare_workspaces = 2\n");
        ctx.engine.gc(false, false).unwrap();
        assert_eq!(counts().iter().sum::<usize>(), 2);
        fs::write(ctx.host.join(".bayou.toml"), "not toml").unwrap();
        ctx.engine.gc(false, false).unwrap();
        fs::remove_file(ctx.host.join(".bayou.toml")).unwrap();

        for repo in ["monorepo", "other", "third"] {
            ctx.engine.remove_repo(repo, false).unwrap();
        }
        assert!(ctx.engine.backend.mounts.lock().unwrap().is_empty());
    }

    #[test]
    fn burn_only_deletes_a_pin_its_workspace_created() {
        let ctx = TestCtx::new();
        let pin = "refs/bayou/monorepo/ws-w";
        let pinned = || git_output(&ctx.host, &["for-each-ref", "--format=%(refname)", pin]);
        let new = |git_ref: &str| {
            let opts = CreateWorkspaceOptions {
                repo: None,
                cwd: ctx.host.clone(),
                name: Some("w".into()),
                git_ref: Some(git_ref.into()),
                owner_pid: None,
            };
            ctx.engine.create_workspace(opts)
        };

        // The base keeps its own commit, so this ref belongs to someone else.
        new("HEAD").unwrap();
        assert_eq!(pinned(), "");
        run_git(&ctx.host, &["update-ref", pin, "HEAD"]);
        ctx.burn("w").unwrap();
        assert_eq!(pinned(), pin);
        *ctx.engine.backend.fail_attach.lock().unwrap() = true;
        new("HEAD").unwrap_err();
        assert_eq!(pinned(), pin);
        *ctx.engine.backend.fail_attach.lock().unwrap() = false;
        run_git(&ctx.host, &["update-ref", "-d", pin]);

        commit_file(&ctx.host, "app.ts", "export const v = 2;\n", "v2");
        new("HEAD").unwrap();
        assert_eq!(pinned(), pin);
        ctx.burn("w").unwrap();
        assert_eq!(pinned(), "");
    }

    #[test]
    fn reboot_preserves_unmounted_work_and_allows_resume_and_save() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("feat/login");
        assert_eq!(ws.workspace.id, "feat-login");
        assert_eq!(ws.workspace.branch.as_deref(), Some("feat/login"));
        assert!(ws.workspace.mount_point.ends_with("feat-login"));

        commit_file(
            &ws.workspace.mount_point,
            "app.ts",
            "export const v = 99;\n",
            "important work",
        );
        ctx.engine.backend.simulate_reboot();

        // 1. GC MUST preserve unmounted workspace with shadow intact!
        let gc_res = ctx.engine.gc(false, false).unwrap();
        assert!(gc_res.stale_workspaces_removed.is_empty());
        assert_eq!(
            gc_res.unmounted_workspaces_preserved,
            vec!["monorepo/feat-login"]
        );
        assert!(ws.workspace.shadow_path.exists());

        // 2. Ordinary burn without --force MUST refuse (re-attaches RO, detects unpushed commit!)
        assert!(matches!(
            ctx.burn("feat-login"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(ws.workspace.shadow_path.exists());

        // 3. `burn --save recovered` on an unmounted workspace MUST recover the commit!
        let saved = ctx.burn_save("feat-login", "recovered", false).unwrap();
        assert_eq!(saved.saved_branch.as_deref(), Some("recovered"));
        assert!(saved.saved_commit.is_some());
        assert!(git::resolve_ref(&ctx.host, "refs/heads/recovered").is_ok());
    }

    #[test]
    fn case_alias_init_cannot_delete_existing_repo_base() {
        let ctx = TestCtx::uninit();
        let init = ctx.init(&ctx.host, Some("Sample")).unwrap();
        assert_eq!(init.repo.name, "sample");
        let base_path = init.repo.active_generation().unwrap().base_image.clone();
        assert!(base_path.exists());

        assert!(matches!(
            ctx.init(&ctx.host, Some("SAMPLE")),
            Err(BayouError::RepoAlreadyExists(_))
        ));
        assert!(
            base_path.exists(),
            "existing base image must never be deleted"
        );
    }

    #[test]
    fn a_workspace_in_use_is_never_burned_even_by_force() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("active").workspace;
        let idle = ctx.new_ws("able").workspace;
        ctx.set_busy(&ws.mount_point);

        for error in [
            ctx.burn("active").unwrap_err(),
            ctx.burn_force("active").unwrap_err(),
            ctx.burn_save("active", "saved", true).unwrap_err(),
            ctx.engine.remove_repo("monorepo", true).unwrap_err(),
        ] {
            let BayouError::BusyWorkspace { name, detail } = error else {
                panic!("not reported as busy: {error}");
            };
            assert_eq!(name, "monorepo/active");
            assert_eq!(detail, "in use by node (pid 4242)");
        }
        // Removing the repository found out before burning the other workspace.
        assert_eq!(ctx.engine.list_workspaces(None, true).unwrap().len(), 2);
        for ws in [&ws, &idle] {
            assert!(ws.shadow_path.exists() && ws.mount_point.join("app.ts").exists());
        }

        let all = ctx.engine.burn_all(None, true).unwrap();
        assert_eq!(all.burned.len(), 1);
        assert_eq!(all.skipped[0].reason, "in use by node (pid 4242)");

        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.burn_force("active").unwrap();
    }

    #[test]
    fn a_workspace_that_moves_during_a_forced_burn_is_kept_while_it_is_in_use() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("moved").workspace;
        let elsewhere = ws.mount_point.with_file_name("elsewhere");
        ctx.set_busy(&elsewhere);
        *ctx.engine.backend.moved_before_unmount.lock().unwrap() =
            Some((ws.mount_point.clone(), elsewhere.clone()));

        let error = ctx.burn_force("moved").unwrap_err();
        assert_eq!(error.kind(), "busy_workspace", "{error}");
        let error = error.to_string();
        assert!(error.contains("in use by node (pid 4242)"), "{error}");
        assert!(error.contains("`bayou resume monorepo/moved`"), "{error}");
        assert!(ctx.engine.backend.is_mounted(&elsewhere) && ws.shadow_path.exists());

        ctx.engine.backend.open_processes.lock().unwrap().clear();
        ctx.engine
            .resume_workspace(Some("moved"), None, &ctx.host)
            .unwrap();
        assert!(ctx.engine.backend.is_mounted(&ws.mount_point));
        assert!(!ctx.engine.backend.is_mounted(&elsewhere));
    }

    #[test]
    fn a_burn_that_cannot_check_the_volume_puts_it_back_or_says_how_to() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("checked").workspace;
        let draft = ws.mount_point.join("draft");
        fs::write(&draft, "ignored").unwrap();
        run_git(&ws.mount_point, &["config", "core.excludesFile", "ignore"]);
        fs::write(ws.mount_point.join("ignore"), "ignore\ndraft\n").unwrap();
        *ctx.engine.backend.fail_freeze.lock().unwrap() = true;

        let error = ctx.burn("checked").unwrap_err().to_string();
        assert_eq!(error, "storage backend error: simulated mount failure");
        assert_eq!(fs::read_to_string(&draft).unwrap(), "ignored");

        *ctx.engine.backend.fail_attach.lock().unwrap() = true;
        let error = ctx.burn("checked").unwrap_err().to_string();
        assert!(error.contains("`bayou resume monorepo/checked`"), "{error}");
    }

    #[test]
    fn a_refused_repo_removal_puts_back_what_it_unmounted() {
        let ctx = TestCtx::new();
        ctx.set_modtime(1);
        let [idle, offline, moved] =
            ["a-idle", "b-offline", "c-moved"].map(|name| ctx.new_ws(name).workspace);
        fs::write(idle.mount_point.join("draft"), "unsaved").unwrap();
        let backend = &ctx.engine.backend;
        backend.eject(&offline.backing()).unwrap();
        let elsewhere = moved.mount_point.with_file_name("elsewhere");
        backend
            .rename_mount(&moved.mount_point, &elsewhere)
            .unwrap();
        ctx.set_busy(&elsewhere);
        let assert_put_back = || {
            let draft = fs::read_to_string(idle.mount_point.join("draft"));
            assert_eq!(draft.unwrap(), "unsaved");
            assert!(!backend.is_mounted(&offline.mount_point) && offline.shadow_path.exists());
            assert_eq!(ctx.engine.list_workspaces(None, true).unwrap().len(), 3);
        };

        let error = ctx.engine.remove_repo("monorepo", true).unwrap_err();
        assert_eq!(error.kind(), "busy_workspace", "{error}");
        assert_put_back();

        // The first spare is gone by the time the second one refuses, so neither can be claimed.
        backend.open_processes.lock().unwrap().clear();
        let spares = ctx.refill();
        ctx.set_busy(&spares[1].mount_point);
        ctx.engine.remove_repo("monorepo", true).unwrap_err();
        assert_put_back();
        assert!(ctx.spares("monorepo").iter().all(|spare| !spare.ready));

        // Failing to save the state is no different.
        backend.open_processes.lock().unwrap().clear();
        let home = ctx.tmp.path().join("bayou");
        fs::set_permissions(&home, Permissions::from_mode(0o500)).unwrap();
        let unsaved = ctx.engine.remove_repo("monorepo", true);
        fs::set_permissions(&home, Permissions::from_mode(0o700)).unwrap();
        unsaved.unwrap_err();
        assert_put_back();

        fs::set_permissions(&home, Permissions::from_mode(0o500)).unwrap();
        *backend.fail_attach.lock().unwrap() = true;
        let unsaved = ctx.engine.remove_repo("monorepo", true);
        *backend.fail_attach.lock().unwrap() = false;
        fs::set_permissions(&home, Permissions::from_mode(0o700)).unwrap();
        let error = unsaved.unwrap_err().to_string();
        assert!(error.contains("`bayou resume monorepo/a-idle`"), "{error}");

        assert!(ctx.refill().iter().all(|spare| spare.ready));
        ctx.engine.remove_repo("monorepo", true).unwrap();
        assert!(backend.mounts.lock().unwrap().is_empty());
    }

    #[test]
    fn a_burn_that_cannot_be_saved_leaves_the_workspace_as_it_was() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("kept").workspace;
        let draft = ws.mount_point.join("draft");
        fs::write(&draft, "unsaved").unwrap();
        let home = ctx.tmp.path().join("bayou");
        fs::set_permissions(&home, Permissions::from_mode(0o500)).unwrap();
        *ctx.engine.backend.on_attach.lock().unwrap() = Some(Box::new(move || {
            fs::set_permissions(home, Permissions::from_mode(0o700)).unwrap();
        }));
        ctx.burn_force("kept").unwrap_err();
        assert_eq!(fs::read_to_string(&draft).unwrap(), "unsaved");
        let state = ctx.engine.store().load_readonly().unwrap();
        assert_ne!(state.workspaces["monorepo/kept"].device, ws.device);
        ctx.burn("kept").unwrap_err();
        ctx.burn_force("kept").unwrap();
    }

    #[test]
    fn a_volume_is_only_ejected_later_once_its_burn_is_saved() {
        static EJECTS: AtomicUsize = AtomicUsize::new(0);
        let mut ctx = TestCtx::new();
        ctx.engine.background = Some(Background {
            refill: |_, _| {},
            eject: |_| {
                EJECTS.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        });
        ctx.new_ws("offline");
        ctx.engine.backend.simulate_reboot();
        // Something looks into the volume while it is mounted to be checked.
        let inspect = format!("inspect-offline-{}", std::process::id());
        ctx.set_busy(&ctx.engine.paths.seed_mount_point("monorepo", &inspect));

        let home = ctx.tmp.path().join("bayou");
        fs::set_permissions(&home, Permissions::from_mode(0o500)).unwrap();
        let unsaved = ctx.burn("offline");
        fs::set_permissions(&home, Permissions::from_mode(0o700)).unwrap();
        unsaved.unwrap_err();
        assert_eq!(EJECTS.load(Ordering::Relaxed), 0);

        ctx.engine.backend.simulate_reboot();
        ctx.burn("offline").unwrap();
        assert_eq!(EJECTS.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_repository_that_is_added_back_never_reuses_a_sync_shadow() {
        let ctx = TestCtx::uninit();
        let [first, second] = [1, 2].map(|version| {
            ctx.init(&ctx.host, None).unwrap();
            commit_file(&ctx.host, "app.ts", &version.to_string(), "change");
            run_git(&ctx.host, &["push", "-q", "origin", "main"]);
            ctx.sync();
            let state = ctx.engine.store().load_readonly().unwrap();
            let generation = state.repos["monorepo"].active_generation().unwrap();
            let shadows = generation.readonly_shadow_paths();
            ctx.engine.remove_repo("monorepo", true).unwrap();
            shadows
        });
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_ne!(first, second);
    }

    #[test]
    fn listing_keeps_order_filter_config_and_git_status() {
        let ctx = TestCtx::new();
        let z = ctx.new_ws("z-last");
        let a = ctx.new_ws("a-first");
        fs::write(a.workspace.mount_point.join("app.ts"), "modified\n").unwrap();
        fs::write(
            &ctx.engine.paths.global_config_path,
            "[repos.monorepo]\nport_base = 4200\nport_stride = 5\n",
        )
        .unwrap();
        let views = ctx.engine.list_workspaces(Some("MONOREPO"), false).unwrap();
        assert_eq!(
            views.iter().map(|v| v.key.as_str()).collect::<Vec<_>>(),
            ["monorepo/a-first", "monorepo/z-last"]
        );
        assert_eq!(views[0].git_status.as_ref().unwrap().dirty_files, 1);
        assert!(!views[1].git_status.as_ref().unwrap().has_unsaved_work());
        assert_eq!(views[0].port, 4205);
        assert_eq!(views[1].port, 4200);
        let fast = ctx.engine.list_workspaces(None, true).unwrap();
        assert!(fast.iter().all(|v| v.mounted && v.git_status.is_none()));
        assert!(
            ctx.engine
                .list_workspaces(Some("other"), false)
                .unwrap()
                .is_empty()
        );
        ctx.engine.backend.simulate_reboot();
        ctx.engine.backend.mount_foreign(
            &z.workspace.mount_point,
            ctx.tmp.path().join("other.asif"),
            ctx.tmp.path().join("other.shadow"),
        );
        let views = ctx.engine.list_workspaces(None, false).unwrap();
        assert!(!views[0].mounted && views[0].git_error.is_none());
        assert!(!views[1].mounted);
        assert_eq!(
            views[1].git_error.as_deref(),
            Some("foreign volume mounted at path")
        );
        *ctx.engine.backend.fail_mount_status.lock().unwrap() = true;
        assert!(
            ctx.engine
                .list_workspaces(None, false)
                .unwrap()
                .iter()
                .all(|v| v.git_error.is_some())
        );
    }

    #[test]
    fn sync_all_preserves_order_and_stops_at_first_failure() {
        let ctx = TestCtx::new();
        let (host, _) = setup_host_with_remote(&ctx.tmp.path().join("second"));
        ctx.init(&host, Some("another")).unwrap();
        for dir in [&ctx.host, &host] {
            commit_file(dir, "app.ts", "upstream\n", "update");
            run_git(dir, &["push", "-q", "origin", "main"]);
        }
        let results = ctx.engine.sync_all(true, false).unwrap();
        assert_eq!(
            results.iter().map(|r| r.repo.as_str()).collect::<Vec<_>>(),
            ["another", "monorepo"]
        );
        assert!(results.iter().all(|r| r.updated));
        let state = ctx.engine.store().load_readonly().unwrap();
        for r in &results {
            assert_eq!(
                state.repos[&r.repo]
                    .active_generation()
                    .unwrap()
                    .head_commit,
                r.new_commit
            );
        }
        fs::write(
            &ctx.engine.paths.global_config_path,
            "[repos.another]\nwarm_cmd = 'exit 7'\n",
        )
        .unwrap();
        commit_file(&ctx.host, "app.ts", "newer upstream\n", "update again");
        run_git(&ctx.host, &["push", "-q", "origin", "main"]);
        assert!(ctx.engine.sync_all(true, true).is_err());
        let state = ctx.engine.store().load_readonly().unwrap();
        assert_eq!(
            state.repos["monorepo"]
                .active_generation()
                .unwrap()
                .head_commit,
            results[1].new_commit
        );
        assert_eq!(
            state.repos["another"]
                .active_generation()
                .unwrap()
                .head_commit,
            results[0].new_commit
        );
    }

    #[test]
    fn pull_tracks_the_host_branch_and_rebase_counts_only_local_work() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("main").workspace;
        let mount = &ws.mount_point;
        commit_file(mount, "work.txt", "mine", "local change");
        for version in ["v2", "v3"] {
            commit_file(&ctx.host, "app.ts", version, version);
        }
        run_git(&ctx.host, &["tag", "v3"]);
        run_git(&ctx.host, &["push", "origin", "main", "--tags"]);
        run_git(mount, &["pull", "--rebase"]);
        assert_eq!(git_output(mount, &["tag", "--list"]), "");
        assert_eq!(fs::read_to_string(mount.join("app.ts")).unwrap(), "v3");

        // Pruning a workspace tracking ref must not count history still tracked by the host.
        run_git(mount, &["update-ref", "-d", "refs/remotes/origin/main"]);
        let views = ctx.engine.list_workspaces(None, false).unwrap();
        let status = views[0].git_status.as_ref().unwrap();
        assert_eq!(status.commits_ahead_of_base, 1);
        assert_eq!(status.commits_outside_head, 0);
        assert!(matches!(
            ctx.burn("main"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        let saved = ctx.burn_save("main", "recovered", false).unwrap();
        assert_eq!(saved.saved_commit.as_ref(), Some(&status.head_sha));
    }

    #[test]
    fn branch_operations_disambiguate_tags_with_the_same_name() {
        let ctx = TestCtx::uninit();
        run_git(&ctx.host, &["tag", "main"]);
        run_git(&ctx.host, &["push", "origin", "refs/tags/main"]);
        let init = ctx.init(&ctx.host, None).unwrap();
        assert_eq!(init.repo.base_branch, "main");
        let next = commit_file(&ctx.host, "new.txt", "v2", "advance main");
        run_git(&ctx.host, &["push", "origin", "refs/heads/main"]);
        assert_eq!(ctx.sync().new_commit, next);

        let ws = ctx.new_ws("topic").workspace;
        run_git(&ws.mount_point, &["tag", "topic"]);
        assert_eq!(ctx.push("topic").unwrap().branch, "topic");
        assert_eq!(
            git_output(&ctx.remote, &["rev-parse", "refs/heads/topic"]),
            next
        );
    }

    #[test]
    fn full_engine_lifecycle_sync_compaction_and_gc() {
        let ctx = TestCtx::uninit();
        // Dirty host before init -> base image must still be pristine HEAD!
        fs::write(ctx.host.join("app.ts"), "HOST UNCOMMITTED WIP\n").unwrap();

        let init = ctx.init(&ctx.host, None).unwrap();
        assert_eq!(init.repo.name, "monorepo");

        let ws0 = ctx.new_ws("fix-a");
        assert_eq!(ws0.workspace.slot, 0);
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

        commit_file(
            &ws0.workspace.mount_point,
            "app.ts",
            "export const v = 2;\n",
            "pr",
        );
        assert_eq!(ctx.push("fix-a").unwrap().branch, "fix-a");
        ctx.burn("fix-a").unwrap();

        // Sync stacking + compaction
        fs::write(
            ctx.tmp.path().join("config.toml"),
            "[repos.monorepo]\nmax_sync_depth = 2\n",
        )
        .unwrap();
        run_git(&ctx.host, &["checkout", "--", "app.ts"]);
        commit_file(
            &ctx.host,
            "app.ts",
            "export const v = 10;\n",
            "upstream v10",
        );
        run_git(&ctx.host, &["push", "-q", "origin", "main"]);
        let s1 = ctx.sync();
        assert!(s1.updated && !s1.compacted && s1.sync_depth == 1);

        let state_before = ctx.engine.store().load_readonly().unwrap();
        assert!(!ctx.sync().updated);
        assert_eq!(ctx.engine.store().load_readonly().unwrap(), state_before);

        commit_file(
            &ctx.host,
            "app.ts",
            "export const v = 11;\n",
            "upstream v11",
        );
        run_git(&ctx.host, &["push", "-q", "origin", "main"]);
        let s2 = ctx.sync();
        assert!(s2.updated && s2.compacted && s2.sync_depth == 0);

        let orphan = ctx
            .engine
            .paths
            .repo_shadows_dir("monorepo")
            .join("orphan.shadow");
        fs::write(&orphan, b"stale").unwrap();
        let gc = ctx.engine.gc(false, false).unwrap();
        assert_eq!(gc.orphan_files_removed, vec![orphan.clone()]);
        assert!(!orphan.exists());
    }

    #[test]
    fn burn_save_protects_stashes_side_branches_and_tags() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("feat/guard");
        let mnt = ws.workspace.mount_point.clone();

        let head_sha = commit_file(&mnt, "app.ts", "export const v = 2;\n", "head work");
        fs::write(mnt.join("app.ts"), "export const v = 3;\n").unwrap();
        run_git(&mnt, &["stash", "push", "-q", "-m", "wip stash"]);

        // Mounted & unmounted `burn --save` MUST refuse when a stash exists.
        assert!(matches!(
            ctx.burn_save("feat/guard", "saved-head", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        ctx.engine.backend.simulate_reboot();
        assert!(matches!(
            ctx.burn_save("feat/guard", "saved-head", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));

        // Resume, drop stash, add a side branch commit, switch back to feat/guard.
        ctx.engine
            .resume_workspace(Some("feat/guard"), None, &ctx.host)
            .unwrap();
        run_git(&mnt, &["stash", "drop", "-q"]);
        run_git(&mnt, &["checkout", "-q", "-b", "side-exp"]);
        commit_file(&mnt, "side.txt", "side\n", "side commit");
        run_git(&mnt, &["checkout", "-q", "feat/guard"]);
        assert!(matches!(
            ctx.burn_save("feat/guard", "saved-head", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));

        // Delete side branch, create a tag-only detached commit, switch back to feat/guard & push HEAD.
        run_git(&mnt, &["branch", "-D", "side-exp"]);
        run_git(&mnt, &["checkout", "-q", "--detach"]);
        commit_file(&mnt, "tagged.txt", "tagged\n", "tag-only work");
        run_git(&mnt, &["tag", "keep-tag"]);
        run_git(&mnt, &["checkout", "-q", "feat/guard"]);
        ctx.push("feat/guard").unwrap();

        // Ordinary burn AND `burn --save` MUST both protect the tag-only commit!
        assert!(matches!(
            ctx.burn("feat/guard"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            ctx.burn_save("feat/guard", "saved-head", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));

        // Explicit `--force` with `--save` saves HEAD and burns cleanly.
        let burned = ctx.burn_save("feat/guard", "saved-head", true).unwrap();
        assert_eq!(burned.saved_commit.as_deref(), Some(head_sha.as_str()));
        assert_eq!(
            git_output(&ctx.host, &["rev-parse", "refs/heads/saved-head"]),
            head_sha
        );
    }

    #[test]
    fn separate_relative_pushurl_publishes_to_push_repo() {
        let ctx = TestCtx::uninit();
        let push_remote = ctx.tmp.path().join("push.git");
        fs::create_dir_all(&push_remote).unwrap();
        run_git(&push_remote, &["init", "--bare", "-b", "main"]);
        run_git(
            &ctx.host,
            &["remote", "set-url", "--push", "origin", "../push.git"],
        );
        ctx.init(&ctx.host, None).unwrap();

        let ws = ctx.new_ws("feat/push-dest");
        let expected_sha = commit_file(
            &ws.workspace.mount_point,
            "app.ts",
            "export const v = 42;\n",
            "push to pushurl",
        );
        ctx.push("feat/push-dest").unwrap();

        assert_eq!(
            git_output(&push_remote, &["rev-parse", "refs/heads/feat/push-dest"]),
            expected_sha
        );
        assert!(git::resolve_ref(&ctx.remote, "refs/heads/feat/push-dest").is_err());
    }

    #[test]
    fn explicit_repo_filter_prevents_cross_repo_slash_collision() {
        let ctx = TestCtx::uninit();
        let app_dir = ctx.tmp.path().join("app");
        let feat_dir = ctx.tmp.path().join("feat");
        for (dir, name) in [(&app_dir, "app"), (&feat_dir, "feat")] {
            init_simple_repo(dir, &[]);
            commit_file(dir, "f.txt", "init\n", "init");
            ctx.init(dir, Some(name)).unwrap();
        }
        ctx.new_ws_in(Some("app"), &app_dir, "feat/login");
        ctx.new_ws_in(Some("feat"), &feat_dir, "login");

        let burned = ctx
            .engine
            .burn_workspace(BurnOptions {
                target: Some("feat/login".into()),
                repo: Some("app".into()),
                cwd: ctx.tmp.path().to_path_buf(),
                force: true,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(burned.workspace_key, "app/feat-login");
        let remaining = ctx.engine.list_workspaces(None, true).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].key, "feat/login");
    }

    #[test]
    fn repeating_a_burn_never_burns_another_workspace() {
        let ctx = TestCtx::uninit();
        let dirs = ["app", "other"].map(|name| {
            let dir = ctx.tmp.path().join(name);
            init_simple_repo(&dir, &[]);
            commit_file(&dir, "f.txt", "init\n", "init");
            ctx.init(&dir, Some(name)).unwrap();
            dir
        });
        let new = |repo: &str, name: &str| {
            let created = ctx.new_ws_in(Some(repo), ctx.tmp.path(), name);
            created.workspace.mount_point
        };
        let burn = |target: &str, repo: Option<&str>, cwd: &Path| {
            ctx.engine.burn_workspace(BurnOptions {
                target: Some(target.into()),
                repo: repo.map(str::to_owned),
                cwd: cwd.to_path_buf(),
                force: true,
                ..Default::default()
            })
        };

        new("app", "app/fix-z");
        new("other", "login");
        for (target, repo) in [
            ("app/fix-z", None),
            ("app/fix-z", Some("app")),
            ("login", None),
        ] {
            new("app", target.trim_start_matches("app/"));
            burn(target, repo, &dirs[0]).unwrap();
            let again = burn(target, repo, &dirs[0]).unwrap_err();
            assert_eq!(again.kind(), "workspace_not_found", "{target}: {again}");
        }
        burn("app/fix-z", None, ctx.tmp.path()).unwrap_err();

        // A fork has its parent's branch, but not its name.
        new("app", "parent");
        let fork = ctx.engine.fork_workspace(ForkOptions {
            source: Some("app/parent".into()),
            repo: None,
            cwd: dirs[0].clone(),
            new_name: None,
            expected_instance_id: None,
        });
        let fork = fork.unwrap().workspace.key();
        burn("parent", None, &dirs[0]).unwrap();
        burn("parent", None, &dirs[0]).unwrap_err();
        burn(&fork, None, &dirs[0]).unwrap();

        // An explicit path is never read as a name.
        burn("./login", None, ctx.tmp.path()).unwrap_err();

        // Both can still be named, and so can one in another repository.
        burn("app/app-fix-z", None, &dirs[0]).unwrap();
        burn("other/login", None, &dirs[0]).unwrap();
        let by_path = new("other", "by-path");
        burn(by_path.to_str().unwrap(), None, &dirs[0]).unwrap();
        new("other", "by-repo");
        burn("by-repo", Some("other"), &dirs[0]).unwrap();
        new("other", "Feat/outside");
        burn("Feat/outside", None, ctx.tmp.path()).unwrap();
        assert!(ctx.engine.list_workspaces(None, true).unwrap().is_empty());

        // Two repositories in one checkout: the shell goes from the workspace to that checkout.
        ctx.init(&dirs[0], Some("app-2")).unwrap();
        let in_app = new("app", "login");
        new("app-2", "login");
        burn("login", None, &in_app).unwrap();
        burn("login", None, &dirs[0]).unwrap_err();

        // Several similar names elsewhere don't change the answer.
        for repo in ["app", "other"] {
            new(repo, "login");
        }
        burn("login", None, &dirs[1]).unwrap();
        let again = burn("login", None, &dirs[1]).unwrap_err();
        assert_eq!(again.kind(), "workspace_not_found", "{again}");

        // An older Bayou could end an ID in a dot. Its full name never means the ID without one.
        let mut state = ctx.engine.store().load_readonly().unwrap();
        let mut old = state.workspaces["app/login"].clone();
        old.id = "login.".into();
        let resolve =
            |state: &BayouState| resolve_burn_key(state, Some("app/login."), None, &dirs[0]);
        assert!(resolve(&state).is_err());
        state.workspaces.insert(old.key(), old);
        assert_eq!(resolve(&state).unwrap(), "app/login.");
    }

    #[test]
    fn burn_force_discards_corrupted_git_head_and_refuses_foreign_mount() {
        let ctx = TestCtx::new();

        // 1. Corrupted `.git/HEAD` can still be force-burned.
        let ws1 = ctx.new_ws("broken-git");
        fs::write(ws1.workspace.mount_point.join(".git/HEAD"), "garbage\n").unwrap();
        assert!(ctx.burn("broken-git").is_err());
        ctx.burn_force("broken-git").unwrap();

        // 2. Foreign volume mounted at an ejected workspace path is refused by burn/fork/push/resume
        // AND preserved untouched by gc!
        let ws2 = ctx.new_ws("swap-test");
        ctx.engine.backend.simulate_reboot();
        ctx.engine.backend.mount_foreign(
            &ws2.workspace.mount_point,
            ctx.tmp.path().join("stranger.asif"),
            ctx.tmp.path().join("stranger.shadow"),
        );

        assert!(matches!(
            ctx.burn_force("swap-test"),
            Err(BayouError::Backend(_))
        ));
        assert!(matches!(
            ctx.engine
                .resume_workspace(Some("swap-test"), None, &ctx.host),
            Err(BayouError::Backend(_))
        ));
        assert!(matches!(ctx.push("swap-test"), Err(BayouError::Backend(_))));
        assert!(matches!(
            ctx.fork("swap-test", "child"),
            Err(BayouError::Backend(_))
        ));
        let gc = ctx.engine.gc(false, true).unwrap();
        assert!(
            gc.unmounted_workspaces_preserved
                .iter()
                .any(|key| key == "monorepo/swap-test")
        );
        assert!(ws2.workspace.shadow_path.exists());
    }

    #[test]
    fn gc_skips_in_progress_files_while_repo_lock_is_held() {
        let ctx = TestCtx::new();
        let pending_shadow = ctx
            .engine
            .paths
            .sync_shadow_path("monorepo", "sync-99", "a");
        let pending_index = ctx.engine.paths.index_path("monorepo", "sync-99");
        fs::write(&pending_shadow, b"in-flight").unwrap();
        fs::write(&pending_index, b"in-flight").unwrap();

        let lock = ctx.engine.store().lock_repo("monorepo").unwrap();
        assert!(
            ctx.engine
                .gc(false, false)
                .unwrap()
                .orphan_files_removed
                .is_empty()
        );
        assert!(pending_shadow.exists() && pending_index.exists());
        drop(lock);

        let gc_after = ctx.engine.gc(false, false).unwrap();
        assert_eq!(gc_after.orphan_files_removed.len(), 2);
        assert!(!pending_shadow.exists() && !pending_index.exists());
    }

    #[test]
    fn sha256_repository_full_lifecycle_works() {
        let ctx = TestCtx::uninit();
        let remote = ctx.tmp.path().join("origin256.git");
        let host = ctx.tmp.path().join("repo256");
        fs::create_dir_all(&remote).unwrap();
        run_git(
            &remote,
            &["init", "--bare", "--object-format=sha256", "-b", "main"],
        );
        init_simple_repo(&host, &["--object-format=sha256"]);
        commit_file(&host, "lib.rs", "pub fn v() -> u32 { 1 }\n", "init sha256");
        run_git(
            &host,
            &["remote", "add", "origin", remote.to_str().unwrap()],
        );
        run_git(&host, &["push", "-q", "-u", "origin", "main"]);

        let init = ctx.init(&host, None).unwrap();
        assert_eq!(init.repo.object_format, "sha256");

        let ws = ctx.new_ws_in(None, &host, "feat/sha256");
        let expected_sha = commit_file(
            &ws.workspace.mount_point,
            "lib.rs",
            "pub fn v() -> u32 { 2 }\n",
            "sha256 change",
        );
        assert_eq!(expected_sha.len(), 64);

        ctx.engine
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
        ctx.engine
            .burn_workspace(BurnOptions {
                target: Some("feat/sha256".into()),
                cwd: host,
                ..Default::default()
            })
            .unwrap();
    }

    #[test]
    fn strict_burn_catches_assume_unchanged_expired_stash_notes_and_late_write() {
        let ctx = TestCtx::new();
        let ws = ctx.new_ws("hardened");
        let mnt = ws.workspace.mount_point.clone();

        // 1. `assume-unchanged` modified tracked file MUST block ordinary burn!
        run_git(&mnt, &["update-index", "--assume-unchanged", "app.ts"]);
        fs::write(mnt.join("app.ts"), "export const v = 999;\n").unwrap();
        assert!(matches!(
            ctx.burn("hardened"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::write(mnt.join("app.ts"), "export const v = 1;\n").unwrap();
        run_git(&mnt, &["update-index", "--no-assume-unchanged", "app.ts"]);

        // 2. Stash with EXPIRED reflog (`refs/stash` still exists!) MUST block burn AND burn --save!
        fs::write(mnt.join("app.ts"), "export const v = 2;\n").unwrap();
        run_git(&mnt, &["stash", "push", "-q", "-m", "expiring"]);
        run_git(&mnt, &["reflog", "expire", "--expire=now", "--all"]);
        assert!(matches!(
            ctx.burn("hardened"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            ctx.burn_save("hardened", "saved-after-stash", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["update-ref", "-d", "refs/stash"]);

        // 3. Git notes (`refs/notes/commits`) MUST block burn --save!
        run_git(&mnt, &["notes", "add", "-m", "important review note"]);
        assert!(matches!(
            ctx.burn_save("hardened", "saved-after-note", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["update-ref", "-d", "refs/notes/commits"]);

        // 4. Late write arriving AFTER mounted check but BEFORE eject completes MUST be caught!
        *ctx.engine.backend.pre_detach_write.lock().unwrap() = Some((
            mnt.clone(),
            PathBuf::from("late-edit.txt"),
            b"do-not-lose-me\n".to_vec(),
        ));
        assert!(matches!(
            ctx.burn("hardened"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(
            ctx.engine
                .backend
                .pre_detach_write
                .lock()
                .unwrap()
                .is_none()
        );
        assert!(ctx.engine.backend.is_mounted(&mnt));
        assert_eq!(
            fs::read_to_string(mnt.join("late-edit.txt")).unwrap(),
            "do-not-lose-me\n"
        );
        assert!(ws.workspace.shadow_path.exists());
        fs::remove_file(mnt.join("late-edit.txt")).unwrap();

        // 5. Explicit `-r <other-repo>` with omitted target inside workspace MUST fail!
        assert!(
            ctx.engine
                .burn_workspace(BurnOptions {
                    repo: Some("nowhere".into()),
                    cwd: mnt.clone(),
                    force: true,
                    ..Default::default()
                })
                .is_err()
        );
        assert!(ctx.engine.backend.is_mounted(&mnt));

        // 6. When `mount_status` fails, `gc --prune-unmounted` MUST preserve workspace + shadow!
        *ctx.engine.backend.fail_mount_status.lock().unwrap() = true;
        let gc = ctx.engine.gc(false, true).unwrap();
        assert!(
            gc.unmounted_workspaces_preserved
                .iter()
                .any(|key| key == "monorepo/hardened")
        );
        assert!(ws.workspace.shadow_path.exists());
        *ctx.engine.backend.fail_mount_status.lock().unwrap() = false;

        ctx.burn("hardened").unwrap();
    }

    #[test]
    fn a_fork_that_fails_leaves_its_source_as_it_was() {
        let ctx = TestCtx::new();
        let source = ctx.new_ws("source").workspace;
        let draft = source.mount_point.join("draft");
        fs::write(&draft, "unsaved").unwrap();
        let home = ctx.tmp.path().join("bayou");
        // Neither copying its changes nor saving the state can work without a place to write to.
        for dir in [ctx.engine.paths.repo_checkpoints_dir("monorepo"), home] {
            fs::set_permissions(&dir, Permissions::from_mode(0o500)).unwrap();
            let failed = ctx.fork("source", "copy");
            fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
            failed.unwrap_err();
            assert_eq!(fs::read_to_string(&draft).unwrap(), "unsaved");
            assert!(ctx.engine.backend.is_mounted(&source.mount_point));
            let state = ctx.engine.store().load_readonly().unwrap();
            assert_eq!(state.workspaces.len(), 1);
            assert!(
                state.workspaces["monorepo/source"]
                    .pending_shadows
                    .is_empty()
            );
        }

        // One that wasn't mounted stays that way, however far the fork got.
        let home = ctx.tmp.path().join("bayou");
        ctx.engine.backend.eject(&source.backing()).unwrap();
        *ctx.engine.backend.fail_attach.lock().unwrap() = true;
        ctx.fork("source", "copy").unwrap_err();
        *ctx.engine.backend.fail_attach.lock().unwrap() = false;
        // The state can't be saved any more once the source is attached again. Another home that
        // shares the repository can have a pin of the same name.
        let pin = "refs/bayou/monorepo/ws-copy";
        run_git(&ctx.host, &["update-ref", pin, "HEAD"]);
        let lock_home = home.clone();
        *ctx.engine.backend.on_attach.lock().unwrap() = Some(Box::new(move || {
            fs::set_permissions(lock_home, Permissions::from_mode(0o500)).unwrap();
        }));
        let failed = ctx.fork("source", "copy");
        fs::set_permissions(&home, Permissions::from_mode(0o700)).unwrap();
        failed.unwrap_err();
        assert!(ctx.engine.backend.mounts.lock().unwrap().is_empty());
        run_git(&ctx.host, &["rev-parse", "--verify", pin]);
        // Git can't have this branch next to `source`.
        ctx.fork("source", "source/copy").unwrap_err();
        assert!(ctx.engine.backend.mounts.lock().unwrap().is_empty());
        let state = ctx.engine.store().load_readonly().unwrap();
        assert_eq!(state.workspaces.len(), 1);

        let copy = ctx.fork("source", "copy").unwrap().workspace;
        let copied = fs::read_to_string(copy.mount_point.join("draft"));
        assert_eq!(copied.unwrap(), "unsaved");
    }

    #[test]
    fn fork_rolls_back_on_branch_conflict_and_isolates_replacement_shadow_namespace() {
        let ctx = TestCtx::new();
        let parent = ctx.new_ws("topic/one");

        // Forking `topic/one` as `topic` hits a Git ref D/F conflict; fork MUST fail cleanly.
        assert!(ctx.fork("topic/one", "topic").is_err());
        let workspaces = ctx.engine.list_workspaces(None, true).unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0].key, "monorepo/topic-one");

        // Valid fork places parent's replacement writable shadow inside checkpoints/, not shadows/.
        let child = ctx.fork("topic/one", "topic/two").unwrap();
        assert_eq!(
            git_output(
                &child.workspace.mount_point,
                &["symbolic-ref", "--short", "HEAD"]
            ),
            "topic/two"
        );
        let state = ctx.engine.store().load_readonly().unwrap();
        let updated_parent = state.workspaces.get("monorepo/topic-one").unwrap();
        assert!(
            updated_parent
                .shadow_path
                .starts_with(ctx.engine.paths.repo_checkpoints_dir("monorepo"))
        );
        assert_ne!(updated_parent.shadow_path, parent.workspace.shadow_path);
    }

    #[test]
    fn multiple_pushurls_publish_to_all_configured_push_destinations() {
        let ctx = TestCtx::uninit();
        let push1 = ctx.tmp.path().join("push1.git");
        let push2 = ctx.tmp.path().join("push2.git");
        for (p, rel) in [(&push1, "../push1.git"), (&push2, "../push2.git")] {
            fs::create_dir_all(p).unwrap();
            run_git(p, &["init", "--bare", "-b", "main"]);
            run_git(
                &ctx.host,
                &["remote", "set-url", "--push", "--add", "origin", rel],
            );
        }
        ctx.init(&ctx.host, None).unwrap();

        let ws = ctx.new_ws("feat/multi-push");
        let expected_sha = commit_file(
            &ws.workspace.mount_point,
            "app.ts",
            "export const v = 55;\n",
            "multi push",
        );
        ctx.push("feat/multi-push").unwrap();
        for p in [&push1, &push2] {
            assert_eq!(
                git_output(p, &["rev-parse", "refs/heads/feat/multi-push"]),
                expected_sha
            );
        }
    }

    #[test]
    fn burn_protects_annotated_tags_submodules_colon_files_and_run_instance_identity() {
        let ctx = TestCtx::uninit();
        commit_file(&ctx.host, "./:colon.txt", "orig\n", "add colon file");
        run_git(&ctx.host, &["push", "-q", "origin", "main"]);
        ctx.init(&ctx.host, None).unwrap();

        let ws = ctx.new_ws("round4");
        let mnt = ws.workspace.mount_point.clone();

        // 1. Annotated tag on base_commit MUST block ordinary burn AND burn --save!
        run_git(&mnt, &["tag", "-a", "v1.0-local", "-m", "release notes"]);
        assert!(matches!(
            ctx.burn("round4"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            ctx.burn_save("round4", "saved-tag", false),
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
            ctx.burn("round4"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::write(mnt.join(":colon.txt"), "orig\n").unwrap();
        run_git(
            &mnt,
            &["update-index", "--no-assume-unchanged", "--", ":colon.txt"],
        );

        // 3. Initialized submodule, in-progress rebase autostash, linked worktrees, and embedded repo!
        fs::create_dir_all(mnt.join(".git/modules/sub")).unwrap();
        assert!(matches!(
            ctx.burn("round4"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::remove_dir_all(mnt.join(".git/modules")).unwrap();

        fs::create_dir_all(mnt.join(".git/rebase-merge")).unwrap();
        fs::write(mnt.join(".git/rebase-merge/autostash"), "deadbeef\n").unwrap();
        assert!(matches!(
            ctx.burn("round4"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        assert!(matches!(
            ctx.burn_save("round4", "saved-rebase", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        fs::remove_dir_all(mnt.join(".git/rebase-merge")).unwrap();

        let ext_wt = ctx.tmp.path().join("linked-wt");
        run_git(
            &mnt,
            &["worktree", "add", "--detach", ext_wt.to_str().unwrap()],
        );
        assert!(matches!(
            ctx.burn("round4"),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(
            &mnt,
            &["worktree", "remove", "--force", ext_wt.to_str().unwrap()],
        );

        let vendor = mnt.join("vendor");
        init_simple_repo(&vendor, &[]);
        commit_file(&vendor, "mod.rs", "pub fn inner() {}\n", "inner commit");
        run_git(&mnt, &["add", "vendor"]);
        run_git(&mnt, &["commit", "-q", "-m", "add embedded repo"]);
        assert!(matches!(
            ctx.burn_save("round4", "saved-nested", false),
            Err(BayouError::DirtyWorkspace { .. })
        ));
        run_git(&mnt, &["reset", "--hard", "HEAD~1"]);
        fs::remove_dir_all(&vendor).unwrap();

        // 4. Stale `expected_instance_id` MUST NOT burn a same-named replacement workspace!
        let old_instance_id = ws.workspace.instance_id.clone();
        ctx.engine
            .burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: ctx.host.clone(),
                expected_instance_id: Some(old_instance_id.clone()),
                ..Default::default()
            })
            .unwrap();
        let replacement = ctx.new_ws("round4");
        assert_ne!(replacement.workspace.instance_id, old_instance_id);
        assert!(matches!(
            ctx.engine
                .burn_all_checked(None, true, Some(&old_instance_id)),
            Err(BayouError::WorkspaceNotFound(_))
        ));
        assert!(matches!(
            ctx.engine.burn_workspace(BurnOptions {
                target: Some("round4".into()),
                cwd: ctx.host.clone(),
                force: true,
                expected_instance_id: Some(old_instance_id),
                ..Default::default()
            }),
            Err(BayouError::WorkspaceNotFound(_))
        ));
        assert!(
            ctx.engine
                .backend
                .is_mounted(&replacement.workspace.mount_point)
        );

        // Foreign volume under `mounts/monorepo/foreign` -> `repos remove` MUST refuse!
        ctx.burn_force("round4").unwrap();
        let foreign_mnt = ctx.engine.paths.repo_mounts_dir("monorepo").join("foreign");
        ctx.engine.backend.mount_foreign(
            &foreign_mnt,
            ctx.tmp.path().join("stranger.asif"),
            ctx.tmp.path().join("stranger.shadow"),
        );
        fs::write(foreign_mnt.join("precious.txt"), "keep-me\n").unwrap();
        assert!(matches!(
            ctx.engine.remove_repo("monorepo", false),
            Err(BayouError::Backend(_))
        ));
        assert_eq!(
            fs::read_to_string(foreign_mnt.join("precious.txt")).unwrap(),
            "keep-me\n"
        );
    }

    #[test]
    fn burn_save_preserves_local_lfs_objects_and_aliased_host_repos_require_explicit_repo() {
        use std::os::unix::fs::PermissionsExt;

        let ctx = TestCtx::uninit();
        for name in ["alpha", "beta"] {
            ctx.init(&ctx.host, Some(name)).unwrap();
        }
        let state = ctx.engine.store().load_readonly().unwrap();
        assert!(matches!(
            resolve_repo_name(&state, None, &ctx.host),
            Err(BayouError::InvalidInput(_))
        ));

        let ws_alpha = ctx.new_ws_in(Some("alpha"), &ctx.host, "worker");
        let mnt = ws_alpha.workspace.mount_point.clone();
        let state = ctx.engine.store().load_readonly().unwrap();
        assert_eq!(resolve_repo_name(&state, None, &mnt).unwrap(), "alpha");

        // Absolute `lfs.storage` inside workspace mount MUST rebase cleanly during frozen burn-save!
        let abs_ws_lfs = mnt.join(".git/custom-abs-lfs");
        run_git(
            &mnt,
            &["config", "lfs.storage", abs_ws_lfs.to_str().unwrap()],
        );
        let lfs_rel = Path::new("ab/cd/abcdef0123456789");
        let ws_lfs_obj = abs_ws_lfs.join("objects").join(lfs_rel);
        fs::create_dir_all(ws_lfs_obj.parent().unwrap()).unwrap();
        fs::write(&ws_lfs_obj, b"binary-lfs-payload").unwrap();
        commit_file(&mnt, "app.ts", "export const v = 88;\n", "lfs asset commit");

        // Unreadable non-ignored directory MUST block ordinary burn!
        let locked_dir = mnt.join("secret-drafts");
        fs::create_dir_all(&locked_dir).unwrap();
        fs::write(locked_dir.join("draft.txt"), "private\n").unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o000)).unwrap();
        let burn_unreadable = ctx.burn("alpha/worker");
        let _ = fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&locked_dir);
        assert!(burn_unreadable.is_err());

        ctx.burn_save("alpha/worker", "saved-lfs", false).unwrap();
        assert_eq!(
            fs::read(ctx.host.join(".git/lfs/objects").join(lfs_rel)).unwrap(),
            b"binary-lfs-payload"
        );

        // Foreign volume mounted ABOVE `checkpoints/alpha` MUST never be swept by GC!
        let ckpt_parent = ctx.engine.paths.checkpoints_root();
        let ckpt_dir = ctx.engine.paths.repo_checkpoints_dir("alpha");
        ctx.engine.backend.mount_foreign(
            &ckpt_parent,
            ctx.tmp.path().join("foreign-ckpt-root.asif"),
            ctx.tmp.path().join("foreign-ckpt-root.shadow"),
        );
        fs::create_dir_all(&ckpt_dir).unwrap();
        let foreign_file = ckpt_dir.join("unrelated.txt");
        fs::write(&foreign_file, "keep-foreign\n").unwrap();
        let gc = ctx.engine.gc(false, false).unwrap();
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
        let ctx = TestCtx {
            tmp,
            host,
            remote: PathBuf::new(),
            engine: BayouEngine::new(
                BayouPaths::with_root(alias_home, cfg.clone()),
                MockBackend::default(),
            ),
        };
        ctx.init(&ctx.host, None).unwrap();
        let ws1 = ctx.new_ws("task");
        let first_instance_id = ws1.workspace.instance_id.clone();

        // 1. Running GC through canonical `real_home` alias MUST find ZERO orphans!
        let engine_real = BayouEngine::new(
            BayouPaths::with_root(real_home, cfg),
            MockBackend::default(),
        );
        assert!(
            engine_real
                .gc(true, false)
                .unwrap()
                .orphan_files_removed
                .is_empty()
        );

        // 2. Removing search permission (`0o600`) from shadows/<repo> MUST preserve workspace + shadow!
        ctx.engine.backend.simulate_reboot();
        let shadows_dir = ctx.engine.paths.repo_shadows_dir("monorepo");
        fs::set_permissions(&shadows_dir, fs::Permissions::from_mode(0o600)).unwrap();
        let gc_no_search = ctx.engine.gc(false, false).unwrap();
        let burn_no_search = ctx.burn("task");
        let _ = fs::set_permissions(&shadows_dir, fs::Permissions::from_mode(0o700));
        assert!(
            gc_no_search
                .unmounted_workspaces_preserved
                .iter()
                .any(|key| key == "monorepo/task")
        );
        assert!(gc_no_search.stale_workspaces_removed.is_empty());
        assert!(gc_no_search.orphan_files_removed.is_empty());
        assert!(burn_no_search.is_err());
        assert!(ws1.workspace.shadow_path.exists());

        // 2b. Moving shadows/<repo> offline MUST also preserve workspace record on plain `gc`!
        let offline_dir = ctx.tmp.path().join("shadows-offline");
        fs::rename(&shadows_dir, &offline_dir).unwrap();
        let gc_offline = ctx.engine.gc(false, false).unwrap();
        fs::rename(&offline_dir, &shadows_dir).unwrap();
        assert!(
            gc_offline
                .unmounted_workspaces_preserved
                .iter()
                .any(|key| key == "monorepo/task")
        );
        assert!(gc_offline.stale_workspaces_removed.is_empty());
        assert!(
            ctx.engine
                .gc(false, false)
                .unwrap()
                .orphan_files_removed
                .is_empty()
        );
        assert!(ws1.workspace.shadow_path.exists());

        // 3. Removing and reinitializing same repo MUST produce a distinct `instance_id`!
        ctx.engine.remove_repo("monorepo", true).unwrap();
        ctx.init(&ctx.host, None).unwrap();
        let ws2 = ctx.new_ws("task");
        assert_ne!(ws2.workspace.instance_id, first_instance_id);
    }
}
