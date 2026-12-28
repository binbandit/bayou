use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{BayouError, Result};
use crate::model::{BayouState, WorkspaceRecord};
use crate::paths::BayouPaths;

pub struct StateStore {
    paths: BayouPaths,
}

/// Owned flock-locked file handle. Calls `LOCK_UN` explicitly on drop so a transient pre-`exec`
/// `fork()` child in another thread can never hold the lock past `Drop`.
struct LockFile(File);

impl Drop for LockFile {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid open file descriptor owned by this guard.
        unsafe {
            libc::flock(self.0.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub struct StateGuard {
    pub state: BayouState,
    _lock_file: LockFile,
    state_path: PathBuf,
}

impl StateGuard {
    /// Atomically persist `self.state` to disk while continuing to hold the exclusive flock.
    /// Useful when callers must perform post-commit cleanup (unlinking shadows / unpinning refs)
    /// before another process can reuse the same workspace name.
    pub fn save(&self) -> Result<()> {
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let data = serde_json::to_vec_pretty(&self.state)
            .map_err(|error| BayouError::State(format!("cannot serialize state: {error}")))?;
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let temp_path = self
            .state_path
            .with_file_name(format!("state.json.tmp.{}-{seq}", std::process::id()));
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        let result = (|| {
            temp.write_all(&data)?;
            temp.sync_all()?;
            fs::rename(&temp_path, &self.state_path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp_path);
        }
        Ok(result?)
    }

    pub fn commit(self) -> Result<()> {
        self.save()
    }
}

pub struct RepoLock {
    _lock_file: LockFile,
}

impl StateStore {
    pub fn new(paths: BayouPaths) -> Self {
        Self { paths }
    }

    pub fn paths(&self) -> &BayouPaths {
        &self.paths
    }

    /// Acquire an exclusive per-repo lock for slow operations (`init`, `sync`) so unrelated repos
    /// and fast read/new/burn commands never block on a long `warm_cmd`.
    pub fn lock_repo(&self, repo: &str) -> Result<RepoLock> {
        fs::create_dir_all(self.paths.locks_root())?;
        let lock_file = open_lock(&self.paths.repo_lock_file(repo), libc::LOCK_EX)?;
        Ok(RepoLock {
            _lock_file: lock_file,
        })
    }

    /// Non-blocking attempt to acquire a per-repo lock. Returns `Ok(None)` if `init` or `sync`
    /// currently holds it so `gc`/reaping never deletes in-progress artifacts.
    pub fn try_lock_repo(&self, repo: &str) -> Result<Option<RepoLock>> {
        fs::create_dir_all(self.paths.locks_root())?;
        match open_lock(
            &self.paths.repo_lock_file(repo),
            libc::LOCK_EX | libc::LOCK_NB,
        ) {
            Ok(lock_file) => Ok(Some(RepoLock {
                _lock_file: lock_file,
            })),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    /// Take the one place in the queue behind a running spare refill, if it is free.
    pub fn try_queue_refill(&self, repo: &str) -> Result<Option<RepoLock>> {
        // No repository name starts with a dot, so this can't be another one's lock.
        self.try_lock_repo(&format!(".refill-{repo}"))
    }

    pub fn load_readonly(&self) -> Result<BayouState> {
        if !self.paths.state_file().exists() {
            return Ok(BayouState::default());
        }
        let lock = match open_lock(&self.paths.state_lock_file(), libc::LOCK_SH) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(BayouState::default());
            }
            Err(error) => return Err(error.into()),
        };
        let state = read_state(&self.paths);
        drop(lock);
        state
    }

    pub fn lock(&self) -> Result<StateGuard> {
        fs::create_dir_all(&self.paths.root)?;
        let lock_file = open_lock(&self.paths.state_lock_file(), libc::LOCK_EX)?;
        Ok(StateGuard {
            state: read_state(&self.paths)?,
            _lock_file: lock_file,
            state_path: self.paths.state_file(),
        })
    }

    /// Allocate the lowest free logical slot globally across all active workspaces so ports do
    /// not collide across repositories.
    pub fn allocate_slot(state: &BayouState, _repo: &str) -> u32 {
        let occupied: HashSet<_> = state.workspaces.values().map(|ws| ws.slot).collect();
        (0..=u32::MAX)
            .find(|slot| !occupied.contains(slot))
            .expect("all workspace slots are occupied")
    }

    pub fn referenced_files(state: &BayouState, repo: &str) -> HashSet<PathBuf> {
        let mut files = HashSet::new();
        let repo_record = state.repos.get(repo);
        if let Some(active) = repo_record.and_then(|record| record.active_generation()) {
            files.insert(active.base_image.clone());
            files.extend(active.sync_layers.iter().map(|layer| layer.path.clone()));
            files.insert(active.index_path.clone());
        }
        for spare in repo_record.iter().flat_map(|record| &record.spares) {
            files.insert(spare.base_image.clone());
            files.extend(spare.readonly_shadows.iter().cloned());
            files.insert(spare.shadow_path.clone());
        }
        for ws in state.workspaces.values().filter(|ws| ws.repo == repo) {
            files.insert(ws.base_image.clone());
            files.extend(ws.readonly_shadows.iter().cloned());
            files.insert(ws.shadow_path.clone());
            files.extend(ws.pending_shadows.iter().cloned());
            if let Some(generation) = repo_record.and_then(|record| {
                record
                    .generations
                    .iter()
                    .find(|generation| generation.id == ws.generation_id)
            }) {
                files.insert(generation.index_path.clone());
            }
        }
        files
    }
}

fn open_lock(path: &Path, mode: libc::c_int) -> io::Result<LockFile> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    loop {
        // The descriptor remains open for the duration of flock and the returned guard.
        if unsafe { libc::flock(file.as_raw_fd(), mode) } == 0 {
            return Ok(LockFile(file));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn read_state(paths: &BayouPaths) -> Result<BayouState> {
    let path = paths.state_file();
    let data = match fs::read(&path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(BayouState::default()),
        Err(error) => return Err(error.into()),
    };
    let mut state: BayouState = serde_json::from_slice(&data)
        .map_err(|error| BayouError::State(format!("{}: {error}", path.display())))?;
    state
        .workspaces
        .values_mut()
        .for_each(|ws| finish_interrupted_fork(paths, ws));
    Ok(state)
}

/// Only a `fork` that died leaves pending shadows behind: its checkpoint of the workspace, and the
/// shadow it was moving the workspace to. Someone may have worked there since, so finish the move.
fn finish_interrupted_fork(paths: &BayouPaths, ws: &mut WorkspaceRecord) {
    let [checkpoint, shadow] = ws.pending_shadows.as_slice() else {
        return;
    };
    let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified());
    let Ok(checkpointed) = modified(checkpoint) else {
        return;
    };
    // An older Bayou went back to the old shadow. It no longer matches the checkpoint if it was
    // used after that.
    let old = modified(&ws.shadow_path);
    let old_is_gone = old.is_err() && is_gone(paths, &ws.repo, &ws.shadow_path);
    if !old_is_gone && !old.is_ok_and(|old| old == checkpointed) {
        return;
    }
    if shadow.exists() {
        ws.readonly_shadows.push(checkpoint.clone());
        ws.shadow_path = shadow.clone();
    } else if old_is_gone && is_gone(paths, &ws.repo, shadow) {
        // The checkpoint is a full copy of the old shadow, and now the only one.
        ws.shadow_path = checkpoint.clone();
    } else {
        return;
    }
    ws.clean_vol_modtime = None;
    ws.pending_shadows.clear();
}

/// Whether a shadow was deleted. A recorded path also stops resolving when its disk is offline, or
/// when a symlink it went through is gone and the file is still in this home.
fn is_gone(paths: &BayouPaths, repo: &str, shadow: &Path) -> bool {
    let missing = |path: &Path| matches!(path.try_exists(), Ok(false));
    let name = shadow.file_name().unwrap_or_default();
    missing(shadow)
        && shadow.parent().is_some_and(Path::is_dir)
        && missing(&paths.repo_shadows_dir(repo).join(name))
        && missing(&paths.repo_checkpoints_dir(repo).join(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{BaseGeneration, LayerRef, RepoRecord, workspace_key};
    use std::time::{Duration, SystemTime};
    use tempfile::TempDir;

    fn sample_ws(repo: &str, id: &str, slot: u32) -> WorkspaceRecord {
        WorkspaceRecord {
            id: id.into(),
            repo: repo.into(),
            instance_id: "inst-1".into(),
            branch: None,
            slot,
            mount_point: PathBuf::from(format!("/tmp/mnt/{repo}/slot-{slot}")),
            device: "/dev/disk9".into(),
            base_image: PathBuf::from("/tmp/base.asif"),
            readonly_shadows: vec![],
            shadow_path: PathBuf::from(format!("/tmp/shadows/{id}.shadow")),
            pending_shadows: vec![],
            generation_id: "gen-1".into(),
            base_commit: "abc".into(),
            pinned: false,
            clean_vol_modtime: None,
            owner_pid: None,
            created_at_epoch: 1,
        }
    }

    #[test]
    fn state_store_roundtrips_and_reuses_lowest_slot() {
        let tmp = TempDir::new().unwrap();
        let paths = BayouPaths::with_root(tmp.path().join("home"), tmp.path().join("config.toml"));
        let store = StateStore::new(paths);

        assert!(store.load_readonly().unwrap().repos.is_empty());
        assert!(!store.paths().state_lock_file().exists());

        let mut guard = store.lock().unwrap();
        assert_eq!(StateStore::allocate_slot(&guard.state, "mono"), 0);
        guard
            .state
            .workspaces
            .insert(workspace_key("mono", "a"), sample_ws("mono", "a", 0));
        guard
            .state
            .workspaces
            .insert(workspace_key("mono", "c"), sample_ws("mono", "c", 2));
        assert_eq!(StateStore::allocate_slot(&guard.state, "mono"), 1);
        assert_eq!(StateStore::allocate_slot(&guard.state, "other"), 1);
        guard.commit().unwrap();

        let reloaded = store.load_readonly().unwrap();
        assert_eq!(reloaded.workspaces.len(), 2);
        assert_eq!(StateStore::allocate_slot(&reloaded, "mono"), 1);
    }

    #[test]
    fn referenced_files_tracks_active_generation_and_live_workspaces() {
        let mut state = BayouState::default();
        let gen1 = BaseGeneration {
            id: "gen-1".into(),
            base_image: PathBuf::from("/b/gen-1.asif"),
            sync_layers: vec![LayerRef {
                id: "sync-1".into(),
                path: PathBuf::from("/b/sync-1.shadow"),
                commit_sha: "111".into(),
                created_at_epoch: 1,
            }],
            head_commit: "111".into(),
            base_tree_oid: None,
            base_is_clean: false,
            index_path: PathBuf::from("/b/index-sync-1"),
            logical_size: "100g".into(),
            created_at_epoch: 1,
        };
        let gen2 = BaseGeneration {
            id: "gen-2".into(),
            base_image: PathBuf::from("/b/gen-2.asif"),
            sync_layers: vec![],
            head_commit: "222".into(),
            base_tree_oid: None,
            base_is_clean: false,
            index_path: PathBuf::from("/b/index-gen-2"),
            logical_size: "100g".into(),
            created_at_epoch: 2,
        };
        state.repos.insert(
            "mono".into(),
            RepoRecord {
                name: "mono".into(),
                host_path: PathBuf::from("/repo"),
                git_objects_dir: PathBuf::from("/repo/.git/objects"),
                object_format: "sha1".into(),
                base_branch: "main".into(),
                remote_name: "origin".into(),
                remote_url: None,
                remote_push_urls: Vec::new(),
                warm_cmd: None,
                active_generation_id: "gen-2".into(),
                generations: vec![gen1, gen2],
                next_seq: 2,
                spares: Vec::new(),
            },
        );
        let mut ws = sample_ws("mono", "old", 0);
        ws.base_image = PathBuf::from("/b/gen-1.asif");
        ws.readonly_shadows = vec![PathBuf::from("/b/sync-1.shadow")];
        state.workspaces.insert(ws.key(), ws);

        let refs = StateStore::referenced_files(&state, "mono");
        assert!(refs.contains(&PathBuf::from("/b/gen-2.asif")));
        assert!(refs.contains(&PathBuf::from("/b/index-gen-2")));
        assert!(refs.contains(&PathBuf::from("/b/gen-1.asif")));
        assert!(refs.contains(&PathBuf::from("/b/sync-1.shadow")));
        assert!(refs.contains(&PathBuf::from("/b/index-sync-1")));
        assert!(refs.contains(&PathBuf::from("/tmp/shadows/old.shadow")));
    }

    #[test]
    fn an_interrupted_fork_is_finished_unless_the_old_shadow_was_used_since() {
        let tmp = TempDir::new().unwrap();
        let store = StateStore::new(BayouPaths::with_root(
            tmp.path(),
            tmp.path().join("config.toml"),
        ));
        let [old, checkpoint, new] = ["old", "ckpt", "new"].map(|name| tmp.path().join(name));
        let checkpointed = SystemTime::now() - Duration::from_secs(60);
        for path in [&old, &checkpoint] {
            File::create(path)
                .unwrap()
                .set_modified(checkpointed)
                .unwrap();
        }
        let mut ws = sample_ws("monorepo", "work", 0);
        ws.shadow_path = old.clone();
        ws.pending_shadows = vec![checkpoint.clone(), new.clone()];
        let mut guard = store.lock().unwrap();
        guard.state.workspaces.insert(ws.key(), ws.clone());
        guard.commit().unwrap();
        let load = || store.load_readonly().unwrap().workspaces.remove(&ws.key());

        // It died before the workspace was attached to the new shadow.
        assert_eq!(load().unwrap(), ws);

        File::create(&new).unwrap();
        let moved = load().unwrap();
        assert_eq!(moved.shadow_path, new);
        assert_eq!(moved.readonly_shadows, [checkpoint]);
        assert!(moved.pending_shadows.is_empty());

        File::create(&old).unwrap();
        assert_eq!(load().unwrap(), ws);
        fs::remove_file(&old).unwrap();
        assert_eq!(load().unwrap().shadow_path, new);

        // This home still has the old shadow, so only its recorded path is broken.
        let shadows = store.paths().repo_shadows_dir(&ws.repo);
        fs::create_dir_all(&shadows).unwrap();
        File::create(shadows.join("old")).unwrap();
        assert_eq!(load().unwrap(), ws);
        fs::remove_file(shadows.join("old")).unwrap();

        // The checkpoint is all that is left.
        fs::remove_file(&new).unwrap();
        let recovered = load().unwrap();
        assert_eq!(recovered.shadow_path, tmp.path().join("ckpt"));
        assert!(recovered.readonly_shadows.is_empty() && recovered.pending_shadows.is_empty());
    }

    #[test]
    fn an_interrupted_fork_is_left_alone_while_the_old_shadow_is_offline() {
        let tmp = TempDir::new().unwrap();
        let store = StateStore::new(BayouPaths::with_root(
            tmp.path(),
            tmp.path().join("config.toml"),
        ));
        let mut ws = sample_ws("monorepo", "work", 0);
        ws.shadow_path = tmp.path().join("offline/old");
        ws.pending_shadows = ["ckpt", "new"].map(|name| tmp.path().join(name)).to_vec();
        for path in &ws.pending_shadows {
            File::create(path).unwrap();
        }
        let mut guard = store.lock().unwrap();
        guard.state.workspaces.insert(ws.key(), ws.clone());
        guard.commit().unwrap();

        let loaded = store.load_readonly().unwrap();
        assert_eq!(loaded.workspaces[&ws.key()], ws);
    }
}
