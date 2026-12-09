use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{BayouError, Result};
use crate::fast_git;
use crate::model::WorkspaceGitStatus;

pub const BASE_INDEX_IN_IMAGE: &str = ".bayou-base-index";

const STRIPPED_GIT_ENVS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
];

const MACOS_ROOT_EXCLUDES: &str = "/.metadata_never_index\n/.bayou-base-index\n/.fseventsd\n/.Spotlight-V100\n/.Trashes\n/.TemporaryItems\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRepoInfo {
    pub root: PathBuf,
    pub common_dir: PathBuf,
    pub objects_dir: PathBuf,
    pub object_format: String,
    pub index_path: PathBuf,
    pub head_sha: String,
    pub default_branch: String,
    pub remote_name: String,
    pub remote_url: Option<String>,
    pub remote_push_urls: Vec<String>,
}

/// Resolve the Git repository toplevel from `path` without inspecting remotes yet.
pub fn find_repo_root(path: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(git_path(
        path,
        &["rev-parse", "--show-toplevel"],
    )?)?)
}

pub fn inspect_host_repo(path: &Path, preferred_remote: &str) -> Result<HostRepoInfo> {
    let root = find_repo_root(path)?;
    let raw_common = git_path(&root, &["rev-parse", "--git-common-dir"])?;
    let common_dir = fs::canonicalize(root.join(raw_common))?;
    let objects_dir = common_dir.join("objects");
    let object_format = git_text(&root, &["rev-parse", "--show-object-format"])
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sha1".into());
    let index_path = root.join(git_path(&root, &["rev-parse", "--git-path", "index"])?);
    let head_sha = resolve_ref(&root, "HEAD")?;
    let remote_head = format!("refs/remotes/{preferred_remote}/HEAD");
    let remote_prefix = format!("{preferred_remote}/");
    let default_branch = git_text(&root, &["symbolic-ref", "--short", &remote_head])
        .ok()
        .and_then(|branch| branch.strip_prefix(&remote_prefix).map(str::to_owned))
        .or_else(|| git_text(&root, &["symbolic-ref", "--short", "HEAD"]).ok())
        .unwrap_or_else(|| "main".into());
    let remote_url = git_config(&root, &format!("remote.{preferred_remote}.url"))?
        .map(|u| absolutize_local_remote_url(&root, &u));
    let remote_push_urls = git_config_all(&root, &format!("remote.{preferred_remote}.pushurl"))?
        .into_iter()
        .map(|u| absolutize_local_remote_url(&root, &u))
        .collect();
    Ok(HostRepoInfo {
        root,
        common_dir,
        objects_dir,
        object_format,
        index_path,
        head_sha,
        default_branch,
        remote_name: preferred_remote.into(),
        remote_url,
        remote_push_urls,
    })
}

/// Resolve relative filesystem remote URLs (e.g. `../origin.git`) against the host repo root so
/// they remain valid when copied into an isolated workspace mounted elsewhere on disk.
fn absolutize_local_remote_url(host_root: &Path, url: &str) -> String {
    if url.contains("://") || url.contains(':') || url.starts_with('/') {
        return url.to_string();
    }
    let candidate = host_root.join(url);
    fs::canonicalize(&candidate)
        .or_else(|_| std::path::absolute(&candidate))
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| url.to_string())
}

/// Reject repositories with initialized submodules whose inner `.git` files would otherwise point
/// back into the host repository or missing `.git/modules` paths inside isolated shadow images.
pub fn check_no_initialized_submodules(host_root: &Path) -> Result<()> {
    if !host_root.join(".gitmodules").exists() {
        return Ok(());
    }
    let output = run(git(host_root).args(["submodule", "status"]), &[0])?;
    let text = String::from_utf8_lossy(&output.stdout);
    let initialized: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('-'))
        .collect();
    if !initialized.is_empty() {
        return Err(BayouError::InvalidInput(format!(
            "repository has {} initialized submodule(s), which are not yet supported in isolated shadow images",
            initialized.len()
        )));
    }
    Ok(())
}

pub fn resolve_ref(repo_path: &Path, git_ref: &str) -> Result<String> {
    git_text(
        repo_path,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{git_ref}^{{commit}}"),
        ],
    )
}

pub fn fetch_remote(host_repo: &Path, remote: &str, branch: &str) -> Result<String> {
    static FETCH_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp_ref = format!("refs/bayou/tmp-fetch-{}-{seq}", std::process::id());
    let refspec = format!("+{branch}:{temp_ref}");
    let res = (|| -> Result<String> {
        run(
            git(host_repo).args([
                "fetch",
                "--no-write-fetch-head",
                "--quiet",
                "--",
                remote,
                &refspec,
            ]),
            &[0],
        )?;
        resolve_ref(host_repo, &temp_ref)
    })();
    let _ = run(
        git(host_repo).args(["update-ref", "-d", "--", &temp_ref]),
        &[0, 1],
    );
    res
}

/// Pin `commit_sha` under `refs/bayou/<ref_suffix>` in the host repo so `git gc` cannot prune
/// objects still referenced by base images or active workspaces through `objects/info/alternates`.
pub fn pin_host_commit(host_repo: &Path, ref_suffix: &str, commit_sha: &str) -> Result<()> {
    let full_ref = format!("refs/bayou/{ref_suffix}");
    run(
        git(host_repo).args(["update-ref", "--", &full_ref, commit_sha]),
        &[0],
    )?;
    Ok(())
}

/// Remove a pin ref under `refs/bayou/<ref_suffix>` (best-effort if already absent).
pub fn unpin_host_ref(host_repo: &Path, ref_suffix: &str) {
    let full_ref = format!("refs/bayou/{ref_suffix}");
    let _ = run(
        git(host_repo).args(["update-ref", "-d", "--", &full_ref]),
        &[0, 1],
    );
}

/// Remove all `refs/bayou/<repo>/*` pins when unregistering a repository.
pub fn unpin_all_repo_refs(host_repo: &Path, repo_name: &str) {
    let prefix = format!("refs/bayou/{repo_name}/");
    let Ok(out) = run(
        git(host_repo).args(["for-each-ref", "--format=%(refname)", &prefix]),
        &[0],
    ) else {
        return;
    };
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let r = line.trim();
        if !r.is_empty() {
            let _ = run(git(host_repo).args(["update-ref", "-d", "--", r]), &[0, 1]);
        }
    }
}

pub fn read_host_user_identity(host_repo: &Path) -> (Option<String>, Option<String>) {
    (
        git_config(host_repo, "user.name").ok().flatten(),
        git_config(host_repo, "user.email").ok().flatten(),
    )
}

pub fn current_symbolic_branch(repo_path: &Path) -> Option<String> {
    git_text(repo_path, &["symbolic-ref", "--short", "HEAD"])
        .ok()
        .filter(|s| !s.is_empty())
}

pub fn is_valid_branch_name(_repo_path: &Path, branch_name: &str) -> bool {
    fast_git::is_valid_branch_name_fast(branch_name)
}

/// Fast check for whether the host repository's tracked files and index match `HEAD` cleanly
/// (ignoring untracked files), enabling zero-rehash index stat stamping during `bayou init`.
pub fn host_tracked_tree_is_clean(host_info: &HostRepoInfo) -> bool {
    let hash_len = if host_info.object_format == "sha256" {
        32
    } else {
        20
    };
    let Ok(bytes) = fs::read(&host_info.index_path) else {
        return false;
    };
    let Some(parsed) = fast_git::parse_git_index(&bytes, hash_len) else {
        return false;
    };
    if parsed.entries.iter().any(|e| {
        e.stage != 0
            || e.mode == 0o160000
            || e.assume_unchanged
            || e.skip_worktree
            || e.intent_to_add
    }) {
        return false;
    }
    let staged_clean = run(
        git(&host_info.root).env("GIT_OPTIONAL_LOCKS", "0").args([
            "diff-index",
            "--cached",
            "--quiet",
            "HEAD",
        ]),
        &[0, 1],
    )
    .is_ok_and(|out| out.status.success());
    if !staged_clean {
        return false;
    }
    run(
        git(&host_info.root).env("GIT_OPTIONAL_LOCKS", "0").args([
            "-c",
            "core.checkStat=default",
            "diff-files",
            "--quiet",
        ]),
        &[0, 1],
    )
    .is_ok_and(|out| out.status.success())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseIndexMetadata {
    pub tree_oid: Option<String>,
    pub is_clean: bool,
}

/// Reset tracked files in the freshly seeded base volume to a pristine `head_sha` (preserving
/// untracked/ignored caches like `node_modules`/`target`/`.env`) and save the canonical index
/// both inside the base image (`.bayou-base-index` for zero-copy `clonefile` on `bayou new`) and
/// at `dest_index_path`. Returns the resolved root tree OID of `head_sha` and whether the base
/// working tree itself is clean of untracked non-ignored files.
#[allow(clippy::too_many_arguments)]
pub fn materialize_base_index(
    host_objects_dir: &Path,
    object_format: &str,
    host_exclude_path: Option<&Path>,
    host_index_source: &Path,
    mount_point: &Path,
    head_sha: &str,
    dest_index_path: &Path,
    host_tracked_clean: bool,
) -> Result<BaseIndexMetadata> {
    let git_dir = GitDir::create(mount_point)?;
    initialize_git_dir(
        &git_dir.0,
        host_objects_dir,
        object_format,
        host_exclude_path,
        head_sha,
    )?;
    install_index(mount_point, &git_dir.0, host_index_source, head_sha)?;

    let tree_oid = resolve_tree_oid(mount_point, head_sha);
    let hash_len = if object_format == "sha256" { 32 } else { 20 };
    let stamped_in_place = if host_tracked_clean && host_index_source.is_file() {
        fast_git::stamp_index_stats(
            mount_point,
            &git_dir.0.join("index"),
            hash_len,
            tree_oid.as_deref(),
        )?
    } else {
        false
    };
    if !stamped_in_place {
        // Force tracked files to pristine HEAD so uncommitted edits or staged changes in the host
        // working tree never leak into the base image, while keeping ignored deps/build caches warm.
        checkout(mount_point, head_sha)?;
        refresh_index(mount_point)?;
    }

    let index_in_git = git_dir.0.join("index");
    let in_image_index = mount_point.join(BASE_INDEX_IN_IMAGE);
    let _ = fs::remove_file(&in_image_index);
    fast_git::clone_or_copy_file(&index_in_git, &in_image_index)?;
    save_index(&index_in_git, dest_index_path)?;

    let is_clean =
        inspect_workspace_git_with_tree(mount_point, head_sha, tree_oid.as_deref(), false)
            .is_ok_and(|st| !st.has_unsaved_work());
    Ok(BaseIndexMetadata { tree_oid, is_clean })
}

#[allow(clippy::too_many_arguments)]
pub fn setup_workspace_git(
    mount_point: &Path,
    host_objects_dir: &Path,
    object_format: &str,
    host_exclude_path: Option<&Path>,
    base_index_path: &Path,
    base_commit: &str,
    target_commit: &str,
    branch_name: Option<&str>,
    remote_name: &str,
    remote_url: Option<&str>,
    remote_push_urls: &[String],
    user_name: Option<&str>,
    user_email: Option<&str>,
) -> Result<()> {
    if let Some(branch) = branch_name
        && !fast_git::is_valid_branch_name_fast(branch)
    {
        return Err(BayouError::InvalidInput(format!(
            "invalid git branch name '{branch}'"
        )));
    }
    let path = mount_point.join(".git");
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => fs::remove_dir_all(&path)?,
        Ok(_) => fs::remove_file(&path)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let git_dir = GitDir::create(mount_point)?;
    initialize_git_dir_with_config(
        &git_dir.0,
        host_objects_dir,
        object_format,
        host_exclude_path,
        base_commit,
        remote_name,
        remote_url,
        remote_push_urls,
        user_name,
        user_email,
    )?;

    // Prefer zero-copy APFS `clonefile` from `.bayou-base-index` inside the base image so
    // workspaces incur 0 shadow bytes and <1ms for even a 100 MiB (1M-file) Git index.
    let in_image_index = mount_point.join(BASE_INDEX_IN_IMAGE);
    let dst_index = git_dir.0.join("index");
    if in_image_index.is_file() {
        fast_git::clone_or_copy_file(&in_image_index, &dst_index)?;
    } else {
        install_index(mount_point, &git_dir.0, base_index_path, base_commit)?;
    }

    if target_commit != base_commit {
        checkout(mount_point, target_commit)?;
    }
    if let Some(branch) = branch_name {
        let ref_path = git_dir.0.join("refs/heads").join(branch);
        if let Some(parent) = ref_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&ref_path, format!("{target_commit}\n"))?;
        fs::write(
            git_dir.0.join("HEAD"),
            format!("ref: refs/heads/{branch}\n"),
        )?;
    }
    git_dir.keep();
    Ok(())
}

/// Inspect a workspace's Git state. Pass `strict = true` before destructive burn checks so
/// `core.checkStat=default` catches same-size timestamp-preserving edits and `status.showUntrackedFiles=normal`
/// overrides any user config hiding untracked files.
pub fn inspect_workspace_git(
    mount_point: &Path,
    base_commit: &str,
    strict: bool,
) -> Result<WorkspaceGitStatus> {
    inspect_workspace_git_with_tree(mount_point, base_commit, None, strict)
}

/// Inspect a workspace's Git state using an optional cached `base_tree_oid` to avoid spawning
/// `git rev-parse HEAD^{tree}` when `HEAD == base_commit`.
pub fn inspect_workspace_git_with_tree(
    mount_point: &Path,
    base_commit: &str,
    base_tree_oid: Option<&str>,
    strict: bool,
) -> Result<WorkspaceGitStatus> {
    if let Some(status) =
        fast_git::inspect_workspace_fast(mount_point, base_commit, base_tree_oid, strict, git)?
    {
        return Ok(status);
    }
    inspect_workspace_git_fallback(mount_point, base_commit, strict)
}

fn inspect_workspace_git_fallback(
    mount_point: &Path,
    base_commit: &str,
    strict: bool,
) -> Result<WorkspaceGitStatus> {
    let head_sha = resolve_ref(mount_point, "HEAD")?;
    let current_branch = current_symbolic_branch(mount_point);

    let mut status_cmd = git(mount_point);
    status_cmd.env("GIT_OPTIONAL_LOCKS", "0");
    if strict {
        status_cmd.args(["-c", "core.checkStat=default"]);
    }
    status_cmd.args([
        "-c",
        "status.showUntrackedFiles=normal",
        "status",
        "--porcelain=v1",
    ]);
    let status = run(&mut status_cmd, &[0])?;
    if strict && !status.stderr.is_empty() {
        return Err(BayouError::Git(format!(
            "git status reported warnings (possibly unreadable files): {}",
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }

    let mut dirty_files = 0;
    let mut untracked_files = 0;
    for line in status
        .stdout
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if line.starts_with(b"?? ") {
            untracked_files += 1;
        } else {
            dirty_files += 1;
        }
    }

    if strict {
        dirty_files += count_dirty_hidden_index_entries(mount_point)?;
    }

    // Count all commits reachable from HEAD or ANY non-remote, non-bookkeeping ref (branches,
    // tags, git notes, custom refs) that are not in base_commit and not recorded on any remote ref.
    let commits_ahead_of_base =
        fast_git::rev_list_count_unpushed(mount_point, base_commit, false, git)?;
    let commits_outside_head =
        fast_git::rev_list_count_unpushed(mount_point, base_commit, true, git)?;

    let stash_exists = run(
        git(mount_point).args(["show-ref", "--verify", "--quiet", "refs/stash"]),
        &[0, 1],
    )?
    .status
    .success();
    let stash_count = if stash_exists {
        let count = git_text(
            mount_point,
            &["rev-list", "--walk-reflogs", "--count", "refs/stash"],
        )?
        .parse::<usize>()
        .map_err(|error| BayouError::Git(format!("invalid stash count: {error}")))?;
        // A live `refs/stash` ref still holds a readable stash commit even if its reflog expired.
        count.max(1)
    } else {
        0
    };

    let local_tags = run(
        git(mount_point).args(["for-each-ref", "--format=%(refname)", "refs/tags"]),
        &[0],
    )?
    .stdout
    .split(|b| *b == b'\n')
    .filter(|line| !line.is_empty())
    .count();

    let initialized_submodules = count_initialized_submodules(mount_point)?;
    let in_progress_git_op = has_in_progress_git_operation(mount_point);
    let linked_worktrees = count_linked_worktrees(mount_point)?;

    Ok(WorkspaceGitStatus {
        head_sha,
        current_branch,
        dirty_files,
        untracked_files,
        commits_ahead_of_base,
        commits_outside_head,
        stash_count,
        local_tags,
        initialized_submodules,
        in_progress_git_op,
        linked_worktrees,
    })
}

pub fn save_workspace_head_to_host(
    mount_point: &Path,
    original_mount_point: Option<&Path>,
    host_repo: &Path,
    branch_name: &str,
) -> Result<String> {
    if !is_valid_branch_name(host_repo, branch_name) {
        return Err(BayouError::InvalidInput(format!(
            "invalid branch name '{branch_name}'"
        )));
    }
    let reference = format!("refs/heads/{branch_name}");
    let existing = run(
        git(host_repo).args(["show-ref", "--verify", "--quiet", &reference]),
        &[0, 1],
    )?;
    if existing.status.success() {
        return Err(BayouError::Git(format!(
            "branch '{branch_name}' already exists"
        )));
    }
    let workspace_root = fs::canonicalize(mount_point)?;
    let pinned_sha = resolve_ref(&workspace_root, "HEAD")?;
    run(
        git(host_repo)
            .args(["fetch", "--quiet", "--"])
            .arg(&workspace_root)
            .arg(format!("{pinned_sha}:{reference}")),
        &[0],
    )?;
    copy_workspace_lfs_objects_to_host(&workspace_root, original_mount_point, host_repo)?;
    resolve_ref(host_repo, &reference)
}

/// Copy any locally stored Git LFS binary payloads from the workspace's effective LFS storage
/// directory (`lfs.storage` or `<git-common-dir>/lfs`) into the host repository's LFS storage so
/// `burn --save` preserves LFS-tracked assets.
///
/// When inspecting a workspace mounted at a temporary frozen mountpoint (`workspace_root`), any
/// absolute `lfs.storage` path pointing inside `original_mount_point` is rebased onto
/// `workspace_root` so we read from the frozen mount rather than the unmounted original path.
fn copy_workspace_lfs_objects_to_host(
    workspace_root: &Path,
    original_mount_point: Option<&Path>,
    host_repo: &Path,
) -> Result<()> {
    let src_root = resolve_lfs_objects_dir(workspace_root, original_mount_point)?;
    if !src_root.is_dir() {
        return Ok(());
    }
    let dst_root = resolve_lfs_objects_dir(host_repo, None)?;
    copy_lfs_tree(&src_root, &dst_root)
}

fn resolve_lfs_objects_dir(
    repo_root: &Path,
    original_mount_point: Option<&Path>,
) -> Result<PathBuf> {
    let raw_common = git_path(repo_root, &["rev-parse", "--git-common-dir"])?;
    let common = fs::canonicalize(repo_root.join(raw_common))?;
    if let Some(custom) = git_config(repo_root, "lfs.storage")? {
        let p = PathBuf::from(custom);
        let base = if p.is_absolute() {
            rebase_moved_mount_path(&p, original_mount_point, repo_root)
        } else {
            common.join(p)
        };
        return Ok(base.join("objects"));
    }
    Ok(common.join("lfs/objects"))
}

fn rebase_moved_mount_path(
    abs_path: &Path,
    original_mount_point: Option<&Path>,
    active_mount_point: &Path,
) -> PathBuf {
    let Some(orig) = original_mount_point else {
        return abs_path.to_path_buf();
    };
    if let Ok(rel) = abs_path.strip_prefix(orig) {
        return active_mount_point.join(rel);
    }
    if let Ok(orig_canon) = fs::canonicalize(orig)
        && let Ok(rel) = abs_path.strip_prefix(&orig_canon)
    {
        return active_mount_point.join(rel);
    }
    // Also handle macOS `/tmp` <-> `/private/tmp` symlink prefix when `orig` is currently unmounted.
    if let Some(stripped_abs) = abs_path.to_str().and_then(|s| s.strip_prefix("/private"))
        && let Ok(rel) = Path::new(stripped_abs).strip_prefix(orig)
    {
        return active_mount_point.join(rel);
    }
    if let Some(stripped_orig) = orig.to_str().and_then(|s| s.strip_prefix("/private"))
        && let Ok(rel) = abs_path.strip_prefix(Path::new(stripped_orig))
    {
        return active_mount_point.join(rel);
    }
    abs_path.to_path_buf()
}

fn copy_lfs_tree(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_lfs_tree(&src_path, &dst_path)?;
        } else if ft.is_file() && !dst_path.exists() {
            save_index(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

fn dir_contains_regular_file(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() || (ft.is_dir() && dir_contains_regular_file(&entry.path())) {
            return true;
        }
    }
    false
}

/// Push a pre-resolved `pinned_sha` from `mount_point` to `remote/branch`, update the local
/// remote-tracking ref to that exact same SHA, and configure branch upstream if checked out.
pub fn push_workspace_commit(
    mount_point: &Path,
    remote_name: &str,
    branch_name: &str,
    pinned_sha: &str,
    force_with_lease: bool,
) -> Result<String> {
    if !is_valid_branch_name(mount_point, branch_name) {
        return Err(BayouError::InvalidInput(format!(
            "invalid branch name '{branch_name}'"
        )));
    }
    let lfs_objects_dir = resolve_lfs_objects_dir(mount_point, None)?;
    if dir_contains_regular_file(&lfs_objects_dir) {
        run(
            git(mount_point).args(["lfs", "push", "--", remote_name, pinned_sha]),
            &[0],
        )?;
    }
    let mut cmd = git(mount_point);
    cmd.arg("push");
    if force_with_lease {
        cmd.arg("--force-with-lease");
    }
    cmd.args([
        "--",
        remote_name,
        &format!("{pinned_sha}:refs/heads/{branch_name}"),
    ]);
    run(&mut cmd, &[0])?;

    let tracking = format!("refs/remotes/{remote_name}/{branch_name}");
    run(
        git(mount_point).args(["update-ref", "--", &tracking, pinned_sha]),
        &[0],
    )?;

    if current_symbolic_branch(mount_point).as_deref() == Some(branch_name) {
        let git_dir = mount_point.join(".git");
        let _ = write_config(
            &git_dir,
            &format!("branch.{branch_name}.remote"),
            remote_name,
        );
        let _ = write_config(
            &git_dir,
            &format!("branch.{branch_name}.merge"),
            &format!("refs/heads/{branch_name}"),
        );
    }

    Ok(pinned_sha.to_string())
}

/// Push the workspace's exact current HEAD SHA to `remote/branch`.
pub fn push_workspace_head(
    mount_point: &Path,
    remote_name: &str,
    branch_name: &str,
    force_with_lease: bool,
) -> Result<String> {
    let pinned_sha = resolve_ref(mount_point, "HEAD")?;
    push_workspace_commit(
        mount_point,
        remote_name,
        branch_name,
        &pinned_sha,
        force_with_lease,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn sync_mount_to_commit(
    mount_point: &Path,
    host_objects_dir: &Path,
    object_format: &str,
    host_exclude_path: Option<&Path>,
    prev_index_path: &Path,
    prev_commit: &str,
    new_commit: &str,
    new_index_dest: &Path,
) -> Result<BaseIndexMetadata> {
    let git_dir = GitDir::create(mount_point)?;
    initialize_git_dir(
        &git_dir.0,
        host_objects_dir,
        object_format,
        host_exclude_path,
        prev_commit,
    )?;
    let in_image_index = mount_point.join(BASE_INDEX_IN_IMAGE);
    if in_image_index.is_file() {
        fast_git::clone_or_copy_file(&in_image_index, &git_dir.0.join("index"))?;
    } else {
        install_index(mount_point, &git_dir.0, prev_index_path, prev_commit)?;
    }
    checkout(mount_point, new_commit)?;
    refresh_index(mount_point)?;
    let index_in_git = git_dir.0.join("index");
    let _ = fs::remove_file(&in_image_index);
    fast_git::clone_or_copy_file(&index_in_git, &in_image_index)?;
    save_index(&index_in_git, new_index_dest)?;

    let tree_oid = resolve_tree_oid(mount_point, new_commit);
    let is_clean =
        inspect_workspace_git_with_tree(mount_point, new_commit, tree_oid.as_deref(), false)
            .is_ok_and(|st| !st.has_unsaved_work());
    Ok(BaseIndexMetadata { tree_oid, is_clean })
}

pub fn github_pr_command_hint(
    remote_url: Option<&str>,
    base_branch: &str,
    head_branch: &str,
) -> Option<String> {
    let url = remote_url?;
    if url.contains("github.com") {
        let q = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        Some(format!(
            "gh pr create --base {} --head {}",
            q(base_branch),
            q(head_branch)
        ))
    } else {
        None
    }
}

fn git(path: &Path) -> Command {
    let mut command = Command::new("git");
    for key in STRIPPED_GIT_ENVS {
        command.env_remove(key);
    }
    command.arg("-C").arg(path);
    #[cfg(test)]
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

fn run(command: &mut Command, allowed_codes: &[i32]) -> Result<Output> {
    let output = command.output()?;
    if output
        .status
        .code()
        .is_some_and(|code| allowed_codes.contains(&code))
    {
        return Ok(output);
    }
    Err(BayouError::CommandFailed {
        cmd: format!("{command:?}"),
        code: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).trim_end().into(),
    })
}

fn line(bytes: &[u8]) -> &[u8] {
    bytes.strip_suffix(b"\n").unwrap_or(bytes)
}

fn git_text(path: &Path, args: &[&str]) -> Result<String> {
    let output = run(git(path).args(args), &[0])?;
    Ok(String::from_utf8_lossy(line(&output.stdout)).into_owned())
}

fn git_path(path: &Path, args: &[&str]) -> Result<PathBuf> {
    let output = run(git(path).args(args), &[0])?;
    Ok(std::ffi::OsString::from_vec(line(&output.stdout).to_vec()).into())
}

fn git_config(path: &Path, key: &str) -> Result<Option<String>> {
    let output = run(git(path).args(["config", "--get", key]), &[0, 1])?;
    Ok(output
        .status
        .success()
        .then(|| String::from_utf8_lossy(line(&output.stdout)).into_owned()))
}

fn git_config_all(path: &Path, key: &str) -> Result<Vec<String>> {
    let output = run(git(path).args(["config", "--get-all", key]), &[0, 1])?;
    if !output.status.success() {
        return Ok(Vec::new());
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_owned)
        .filter(|s| !s.is_empty())
        .collect())
}

/// Detect any in-progress Git sequencer/rebase/merge/cherry-pick/revert/bisect operation
/// (including `rebase-merge/autostash` or `rebase-apply/autostash` drafts).
fn has_in_progress_git_operation(mount_point: &Path) -> bool {
    let git_dir = mount_point.join(".git");
    [
        "rebase-merge",
        "rebase-apply",
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "sequencer",
    ]
    .iter()
    .any(|marker| git_dir.join(marker).exists())
}

/// Count linked Git worktrees registered under `.git/worktrees/*`, whose indexes and staged
/// objects live inside this workspace's `.git` directory.
fn count_linked_worktrees(mount_point: &Path) -> Result<usize> {
    let wt_dir = mount_point.join(".git/worktrees");
    match fs::read_dir(&wt_dir) {
        Ok(entries) => Ok(entries.filter_map(std::result::Result::ok).count()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err.into()),
    }
}

/// Count initialized submodules and populated embedded Git repositories (`160000` gitlinks with
/// their own inner `.git` directory/file) inside a workspace, which could hold unpublished local
/// commits outside the superproject's refs.
fn count_initialized_submodules(mount_point: &Path) -> Result<usize> {
    let mut count = 0usize;
    let modules_dir = mount_point.join(".git/modules");
    if modules_dir.exists() {
        count = fs::read_dir(&modules_dir)?
            .filter_map(std::result::Result::ok)
            .count();
    }
    if mount_point.join(".gitmodules").exists() {
        let out = run(
            git(mount_point).args(["submodule", "status", "--recursive"]),
            &[0],
        )?;
        let active = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.starts_with('-'))
            .count();
        count = count.max(active);
    }
    let stage = run(
        git(mount_point)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "--stage", "-z"]),
        &[0],
    )?;
    let mut populated_gitlinks = 0usize;
    for entry in stage.stdout.split(|b| *b == 0) {
        if !entry.starts_with(b"160000 ") {
            continue;
        }
        if let Some(tab) = entry.iter().position(|b| *b == b'\t') {
            let rel = PathBuf::from(std::ffi::OsString::from_vec(entry[tab + 1..].to_vec()));
            if mount_point.join(rel).join(".git").exists() {
                populated_gitlinks += 1;
            }
        }
    }
    Ok(count.max(populated_gitlinks))
}

/// Detect working-tree edits on files hidden from `git status` by `assume-unchanged` or
/// `skip-worktree` index flags. Returns immediately with 0 when no entries carry those flags.
fn count_dirty_hidden_index_entries(mount_point: &Path) -> Result<usize> {
    let list = run(
        git(mount_point)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "-v", "-z"]),
        &[0],
    )?;
    let mut flagged: HashSet<Vec<u8>> = HashSet::new();
    for entry in list.stdout.split(|b| *b == 0).filter(|e| e.len() > 2) {
        let tag = entry[0];
        if (tag.is_ascii_lowercase() || tag == b'S') && entry[1] == b' ' {
            flagged.insert(entry[2..].to_vec());
        }
    }
    if flagged.is_empty() {
        return Ok(0);
    }

    // Read the full staged index without passing filenames as CLI pathspecs (so filenames
    // starting with `:` or containing globs like `*`/`[` are never misinterpreted as pathspecs).
    let stage = run(
        git(mount_point)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "--stage", "-z"]),
        &[0],
    )?;

    let mut dirty = 0usize;
    let mut matched = 0usize;
    for entry in stage.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let path_bytes = &entry[tab + 1..];
        if !flagged.contains(path_bytes) {
            continue;
        }
        matched += 1;
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut parts = meta.split_whitespace();
        let (Some(mode), Some(oid)) = (parts.next(), parts.next()) else {
            dirty += 1;
            continue;
        };
        let rel = PathBuf::from(std::ffi::OsString::from_vec(path_bytes.to_vec()));
        let full = mount_point.join(&rel);
        let Ok(file_meta) = fs::symlink_metadata(&full) else {
            dirty += 1;
            continue;
        };
        let matches = match mode {
            "120000" => {
                if !file_meta.file_type().is_symlink() {
                    false
                } else if let Ok(target) = fs::read_link(&full)
                    && let Ok(blob) = run(git(mount_point).args(["cat-file", "blob", oid]), &[0])
                {
                    target.as_os_str().as_bytes() == blob.stdout.as_slice()
                } else {
                    false
                }
            }
            "100644" | "100755" => {
                let want_exec = mode == "100755";
                let is_exec = file_meta.permissions().mode() & 0o111 != 0;
                if !file_meta.file_type().is_file() || want_exec != is_exec {
                    false
                } else {
                    run(
                        git(mount_point)
                            .args(["hash-object", "--path"])
                            .arg(&rel)
                            .arg("--")
                            .arg(&full),
                        &[0],
                    )
                    .map(|out| String::from_utf8_lossy(line(&out.stdout)) == oid)
                    .unwrap_or(false)
                }
            }
            _ => false,
        };
        if !matches {
            dirty += 1;
        }
    }
    // Conservatively count any flagged entry we somehow could not match in `--stage`.
    dirty += flagged.len().saturating_sub(matched);
    Ok(dirty)
}

/// Switch or create `branch` in `mount_point`, verifying HEAD actually lands on `branch`.
pub fn checkout_branch_checked(mount_point: &Path, branch: &str) -> Result<()> {
    if !is_valid_branch_name(mount_point, branch) {
        return Err(BayouError::InvalidInput(format!(
            "invalid git branch name '{branch}'"
        )));
    }
    run(git(mount_point).args(["checkout", "-B", branch]), &[0])?;
    if current_symbolic_branch(mount_point).as_deref() != Some(branch) {
        return Err(BayouError::Git(format!(
            "failed to switch workspace HEAD to branch '{branch}'"
        )));
    }
    Ok(())
}

struct GitDir(PathBuf);

impl GitDir {
    fn create(mount_point: &Path) -> Result<Self> {
        let path = mount_point.join(".git");
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn keep(mut self) {
        self.0.clear();
    }
}

impl Drop for GitDir {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn initialize_git_dir(
    path: &Path,
    host_objects_dir: &Path,
    object_format: &str,
    host_exclude_path: Option<&Path>,
    commit: &str,
) -> Result<()> {
    initialize_git_dir_with_config(
        path,
        host_objects_dir,
        object_format,
        host_exclude_path,
        commit,
        "origin",
        None,
        &[],
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn initialize_git_dir_with_config(
    path: &Path,
    host_objects_dir: &Path,
    object_format: &str,
    host_exclude_path: Option<&Path>,
    commit: &str,
    remote_name: &str,
    remote_url: Option<&str>,
    remote_push_urls: &[String],
    user_name: Option<&str>,
    user_email: Option<&str>,
) -> Result<()> {
    let host_objects_dir = std::path::absolute(host_objects_dir)?;
    let mut alternates = host_objects_dir.as_os_str().as_bytes().to_vec();
    alternates.push(b'\n');
    fs::create_dir_all(path.join("objects/info"))?;
    fs::create_dir_all(path.join("info"))?;
    fs::create_dir_all(path.join("refs/heads"))?;
    fs::write(path.join("objects/info/alternates"), alternates)?;

    let mut excludes = String::from(MACOS_ROOT_EXCLUDES);
    if let Some(host_ex) = host_exclude_path
        && let Ok(existing) = fs::read_to_string(host_ex)
    {
        excludes.push('\n');
        excludes.push_str(&existing);
    }
    fs::write(path.join("info/exclude"), excludes)?;
    fs::write(path.join("HEAD"), format!("{commit}\n"))?;
    let mut config_body = if object_format == "sha1" || object_format.is_empty() {
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tuntrackedCache = true\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n".to_string()
    } else {
        format!(
            "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tuntrackedCache = true\n[extensions]\n\tobjectformat = {object_format}\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n"
        )
    };
    let mut deferred_sets: Vec<(String, String, bool)> = Vec::new();
    let remote_subsection_safe = !remote_name.contains(['\r', '\n']);
    if remote_url.is_some() || !remote_push_urls.is_empty() {
        let mut remote_lines = String::new();
        if let Some(url) = remote_url {
            let fetch = format!("+refs/heads/*:refs/remotes/{remote_name}/*");
            if remote_subsection_safe
                && let (Some(e_url), Some(e_fetch)) = (
                    fast_git::escape_git_config_value(url),
                    fast_git::escape_git_config_value(&fetch),
                )
            {
                remote_lines.push_str(&format!("\turl = {e_url}\n\tfetch = {e_fetch}\n"));
            } else {
                deferred_sets.push((format!("remote.{remote_name}.url"), url.to_string(), false));
                deferred_sets.push((format!("remote.{remote_name}.fetch"), fetch, false));
            }
        }
        for push_url in remote_push_urls {
            if remote_subsection_safe
                && let Some(e_push) = fast_git::escape_git_config_value(push_url)
            {
                remote_lines.push_str(&format!("\tpushurl = {e_push}\n"));
            } else {
                deferred_sets.push((
                    format!("remote.{remote_name}.pushurl"),
                    push_url.clone(),
                    true,
                ));
            }
        }
        if !remote_lines.is_empty() {
            let escaped_remote = escape_git_config_subsection(remote_name);
            config_body.push_str(&format!("[remote \"{escaped_remote}\"]\n{remote_lines}"));
        }
    }
    if user_name.is_some() || user_email.is_some() {
        let mut user_lines = String::new();
        if let Some(name) = user_name {
            if let Some(e_name) = fast_git::escape_git_config_value(name) {
                user_lines.push_str(&format!("\tname = {e_name}\n"));
            } else {
                deferred_sets.push(("user.name".to_string(), name.to_string(), false));
            }
        }
        if let Some(email) = user_email {
            if let Some(e_email) = fast_git::escape_git_config_value(email) {
                user_lines.push_str(&format!("\temail = {e_email}\n"));
            } else {
                deferred_sets.push(("user.email".to_string(), email.to_string(), false));
            }
        }
        if !user_lines.is_empty() {
            config_body.push_str(&format!("[user]\n{user_lines}"));
        }
    }
    fs::write(path.join("config"), config_body)?;
    for (key, value, is_add) in deferred_sets {
        if is_add {
            add_config(path, &key, &value)?;
        } else {
            write_config(path, &key, &value)?;
        }
    }
    Ok(())
}

fn escape_git_config_subsection(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => {}
            _ => out.push(ch),
        }
    }
    out
}

fn resolve_tree_oid(repo_path: &Path, commit_sha: &str) -> Option<String> {
    git_text(
        repo_path,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{commit_sha}^{{tree}}"),
        ],
    )
    .ok()
    .filter(|s| !s.is_empty())
}

fn write_config(git_dir: &Path, key: &str, value: &str) -> Result<()> {
    let mount = git_dir.parent().expect(".git has a parent");
    run(
        git(mount).args(["config", "--file", ".git/config", "--", key, value]),
        &[0],
    )?;
    Ok(())
}

fn add_config(git_dir: &Path, key: &str, value: &str) -> Result<()> {
    let mount = git_dir.parent().expect(".git has a parent");
    run(
        git(mount).args(["config", "--file", ".git/config", "--add", "--", key, value]),
        &[0],
    )?;
    Ok(())
}

fn install_index(mount: &Path, git_dir: &Path, source: &Path, commit: &str) -> Result<()> {
    match fs::copy(source, git_dir.join("index")) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            run(git(mount).args(["read-tree", commit]), &[0])?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn refresh_index(mount: &Path) -> Result<()> {
    run(git(mount).args(["update-index", "--refresh"]), &[0, 1])?;
    Ok(())
}

fn checkout(mount: &Path, commit: &str) -> Result<()> {
    run(
        git(mount).args(["checkout", "--detach", "--force", commit]),
        &[0],
    )?;
    Ok(())
}

fn save_index(source: &Path, dest: &Path) -> Result<()> {
    static NEXT_IDX: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = NEXT_IDX.fetch_add(1, Ordering::Relaxed);
    let temp = dest.with_added_extension(format!("tmp.{}-{seq}", std::process::id()));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let result = (|| {
        let mut input = fs::File::open(source)?;
        io::copy(&mut input, &mut output)?;
        output.flush()?;
        output.sync_all()?;
        fs::rename(&temp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn init_test_repo(dir: &Path) -> String {
        run(git(dir).args(["init", "-b", "main"]), &[0]).unwrap();
        run(git(dir).args(["config", "user.name", "Test User"]), &[0]).unwrap();
        run(
            git(dir).args(["config", "user.email", "test@bayou.local"]),
            &[0],
        )
        .unwrap();
        fs::write(dir.join("hello.txt"), "v1\n").unwrap();
        fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        run(git(dir).args(["add", "."]), &[0]).unwrap();
        run(git(dir).args(["commit", "-q", "-m", "initial"]), &[0]).unwrap();
        resolve_ref(dir, "HEAD").unwrap()
    }

    #[test]
    fn workspace_git_branch_stashes_push_and_save_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let remote = tmp.path().join("origin.git");
        fs::create_dir_all(&remote).unwrap();
        run(git(&remote).args(["init", "--bare", "-b", "main"]), &[0]).unwrap();

        let host = tmp.path().join("host");
        fs::create_dir_all(&host).unwrap();
        let sha1 = init_test_repo(&host);
        run(
            git(&host).args(["remote", "add", "origin"]).arg(&remote),
            &[0],
        )
        .unwrap();
        run(
            git(&host).args(["push", "-q", "-u", "origin", "main"]),
            &[0],
        )
        .unwrap();

        // Dirty the host working tree before seeding -> materialize_base_index must still produce clean v1!
        fs::write(host.join("hello.txt"), "HOST DIRTY WIP\n").unwrap();
        let info = inspect_host_repo(&host, "origin").unwrap();

        let mount = tmp.path().join("ws-mount");
        fs::create_dir_all(mount.join("node_modules/pkg")).unwrap();
        fs::write(mount.join("hello.txt"), "HOST DIRTY WIP\n").unwrap();
        fs::write(mount.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(mount.join("node_modules/pkg/index.js"), "warm").unwrap();

        let base_idx = tmp.path().join("base.index");
        materialize_base_index(
            &info.objects_dir,
            &info.object_format,
            None,
            &info.index_path,
            &mount,
            &sha1,
            &base_idx,
            false,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(mount.join("hello.txt")).unwrap(), "v1\n");
        assert_eq!(
            fs::read_to_string(mount.join("node_modules/pkg/index.js")).unwrap(),
            "warm"
        );
        assert!(!mount.join(".git").exists());

        setup_workspace_git(
            &mount,
            &info.objects_dir,
            &info.object_format,
            None,
            &base_idx,
            &sha1,
            &sha1,
            Some("feat/login"),
            "origin",
            info.remote_url.as_deref(),
            &info.remote_push_urls,
            Some("Test User"),
            Some("test@bayou.local"),
        )
        .unwrap();

        let st0 = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st0.current_branch.as_deref(), Some("feat/login"));
        assert!(!st0.has_unsaved_work());

        // Verify stash detection even when working tree is clean & HEAD == base
        fs::write(mount.join("hello.txt"), "stashed wip\n").unwrap();
        run(git(&mount).args(["stash", "push", "-q"]), &[0]).unwrap();
        let st_stash = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_stash.stash_count, 1);
        assert!(st_stash.has_unsaved_work());
        run(git(&mount).args(["stash", "pop", "-q"]), &[0]).unwrap();

        // Commit on feat/login, save to host, push to remote
        run(git(&mount).args(["add", "hello.txt"]), &[0]).unwrap();
        run(
            git(&mount).args(["commit", "-q", "-m", "agent change"]),
            &[0],
        )
        .unwrap();
        let st_ahead = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_ahead.commits_ahead_of_base, 1);

        let saved_sha = save_workspace_head_to_host(&mount, None, &host, "feat/saved").unwrap();
        assert_eq!(saved_sha, st_ahead.head_sha);

        let pushed_sha = push_workspace_head(&mount, "origin", "feat/login", false).unwrap();
        assert_eq!(pushed_sha, st_ahead.head_sha);
        let st_pushed = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_pushed.commits_ahead_of_base, 0);
        assert!(!st_pushed.has_unsaved_work());
    }

    #[test]
    fn sync_mount_preserves_ignored_dependencies() {
        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        fs::create_dir_all(&host).unwrap();
        let sha1 = init_test_repo(&host);

        let mount = tmp.path().join("sync-mount");
        fs::create_dir_all(mount.join("node_modules/dep")).unwrap();
        fs::write(mount.join("hello.txt"), "v1\n").unwrap();
        fs::write(mount.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(mount.join("node_modules/dep/a.js"), "cached").unwrap();

        let info = inspect_host_repo(&host, "origin").unwrap();
        let idx1 = tmp.path().join("idx1");
        materialize_base_index(
            &info.objects_dir,
            &info.object_format,
            None,
            &info.index_path,
            &mount,
            &sha1,
            &idx1,
            false,
        )
        .unwrap();

        fs::write(host.join("hello.txt"), "v2 upstream\n").unwrap();
        fs::write(host.join("new_file.txt"), "added\n").unwrap();
        run(git(&host).args(["add", "."]), &[0]).unwrap();
        run(git(&host).args(["commit", "-q", "-m", "upstream v2"]), &[0]).unwrap();
        let sha2 = resolve_ref(&host, "HEAD").unwrap();

        let idx2 = tmp.path().join("idx2");
        sync_mount_to_commit(
            &mount,
            &info.objects_dir,
            &info.object_format,
            None,
            &idx1,
            &sha1,
            &sha2,
            &idx2,
        )
        .unwrap();

        assert_eq!(
            fs::read_to_string(mount.join("hello.txt")).unwrap(),
            "v2 upstream\n"
        );
        assert_eq!(
            fs::read_to_string(mount.join("new_file.txt")).unwrap(),
            "added\n"
        );
        assert_eq!(
            fs::read_to_string(mount.join("node_modules/dep/a.js")).unwrap(),
            "cached"
        );
        assert!(!mount.join(".git").exists());
        assert!(idx2.exists());
    }

    #[test]
    fn pin_and_unpin_host_refs_succeed() {
        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        fs::create_dir_all(&host).unwrap();
        let sha1 = init_test_repo(&host);
        pin_host_commit(&host, "mono/gen-1", &sha1).unwrap();
        assert_eq!(resolve_ref(&host, "refs/bayou/mono/gen-1").unwrap(), sha1);
        unpin_all_repo_refs(&host, "mono");
        assert!(resolve_ref(&host, "refs/bayou/mono/gen-1").is_err());
    }

    #[test]
    fn kite_internal_refs_do_not_block_burn_while_user_refs_still_do() {
        let tmp = TempDir::new().unwrap();
        let remote = tmp.path().join("origin.git");
        fs::create_dir_all(&remote).unwrap();
        run(git(&remote).args(["init", "--bare", "-b", "main"]), &[0]).unwrap();

        let host = tmp.path().join("host");
        fs::create_dir_all(&host).unwrap();
        let base_sha = init_test_repo(&host);
        run(
            git(&host).args(["remote", "add", "origin"]).arg(&remote),
            &[0],
        )
        .unwrap();
        run(
            git(&host).args(["push", "-q", "-u", "origin", "main"]),
            &[0],
        )
        .unwrap();

        // Simulate a Kite quicksave commit + landed commit + published branch + refs/kite/* undo refs.
        run(git(&host).args(["checkout", "-q", "-b", "feat/kite"]), &[0]).unwrap();
        fs::write(host.join("hello.txt"), "v2 from kite\n").unwrap();
        run(git(&host).args(["add", "hello.txt"]), &[0]).unwrap();
        run(git(&host).args(["commit", "-q", "-m", "[kite] save"]), &[0]).unwrap();
        let pre_land_sha = resolve_ref(&host, "HEAD").unwrap();

        // Record Kite's internal bookkeeping refs pointing to the pre-land save commit.
        run(
            git(&host).args(["update-ref", "refs/kite/pre_land", &pre_land_sha]),
            &[0],
        )
        .unwrap();
        run(
            git(&host).args(["update-ref", "refs/kite/land_state", &pre_land_sha]),
            &[0],
        )
        .unwrap();
        run(
            git(&host).args([
                "update-ref",
                "refs/kite/keepalive/1796640000",
                &pre_land_sha,
            ]),
            &[0],
        )
        .unwrap();

        // Rewrite commit (as `kt land` does) and push the landed branch to origin.
        run(
            git(&host).args(["commit", "--amend", "-q", "-m", "feat: polished commit"]),
            &[0],
        )
        .unwrap();
        run(
            git(&host).args(["push", "-q", "-u", "origin", "feat/kite"]),
            &[0],
        )
        .unwrap();

        let fast_status = inspect_workspace_git(&host, &base_sha, true).unwrap();
        assert_eq!(fast_status.commits_ahead_of_base, 0);
        assert_eq!(fast_status.commits_outside_head, 0);
        assert!(!fast_status.has_unsaved_work());

        let fallback_status = inspect_workspace_git_fallback(&host, &base_sha, true).unwrap();
        assert_eq!(fallback_status.commits_ahead_of_base, 0);
        assert_eq!(fallback_status.commits_outside_head, 0);
        assert!(!fallback_status.has_unsaved_work());

        // Real user notes / side refs MUST still block burn!
        run(
            git(&host).args(["notes", "add", "-m", "important note"]),
            &[0],
        )
        .unwrap();
        let fast_with_note = inspect_workspace_git(&host, &base_sha, true).unwrap();
        assert!(fast_with_note.commits_ahead_of_base >= 1);
        assert!(fast_with_note.has_unsaved_work());
        let fallback_with_note = inspect_workspace_git_fallback(&host, &base_sha, true).unwrap();
        assert!(fallback_with_note.commits_ahead_of_base >= 1);
        assert!(fallback_with_note.has_unsaved_work());
    }

    #[test]
    fn fast_git_detects_deleted_tracked_dir_symlinks_exec_and_stamp_index() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        fs::create_dir_all(host.join("pkg/sub")).unwrap();
        run(git(&host).args(["init", "-b", "main"]), &[0]).unwrap();
        run(git(&host).args(["config", "user.name", "Test User"]), &[0]).unwrap();
        run(
            git(&host).args(["config", "user.email", "test@bayou.local"]),
            &[0],
        )
        .unwrap();
        fs::write(host.join("pkg/sub/a.txt"), "hello\n").unwrap();
        fs::write(host.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(host.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("pkg/sub/a.txt", host.join("a_link")).unwrap();
        run(git(&host).args(["add", "."]), &[0]).unwrap();
        run(git(&host).args(["commit", "-q", "-m", "init"]), &[0]).unwrap();
        let sha = resolve_ref(&host, "HEAD").unwrap();

        let info = inspect_host_repo(&host, "origin").unwrap();
        assert!(host_tracked_tree_is_clean(&info));

        // Seed into a fresh mount via AsifShadowBackend::seed_directory? Use manual copy with mtimes
        // or test directly on host + copy. Let's copy via materialize_base_index on a fresh dir
        // seeded with our real copier on macOS.
        let mount = tmp.path().join("mount");
        fs::create_dir_all(&mount).unwrap();
        #[cfg(target_os = "macos")]
        {
            use crate::backend::{StorageBackend, macos_asif::AsifShadowBackend};
            AsifShadowBackend::new()
                .seed_directory(&host, &mount, &[])
                .unwrap();
        }
        #[cfg(not(target_os = "macos"))]
        {
            fs::create_dir_all(mount.join("pkg/sub")).unwrap();
            fs::copy(host.join("pkg/sub/a.txt"), mount.join("pkg/sub/a.txt")).unwrap();
            fs::copy(host.join("run.sh"), mount.join("run.sh")).unwrap();
            symlink("pkg/sub/a.txt", mount.join("a_link")).unwrap();
        }

        let base_idx = tmp.path().join("base.index");
        let meta = materialize_base_index(
            &info.objects_dir,
            &info.object_format,
            None,
            &info.index_path,
            &mount,
            &sha,
            &base_idx,
            true,
        )
        .unwrap();
        assert!(meta.is_clean);
        assert!(meta.tree_oid.is_some());
        assert!(mount.join(BASE_INDEX_IN_IMAGE).is_file());

        setup_workspace_git(
            &mount,
            &info.objects_dir,
            &info.object_format,
            None,
            &base_idx,
            &sha,
            &sha,
            Some("feat/test"),
            "origin",
            None,
            &[],
            Some("Test User"),
            Some("test@bayou.local"),
        )
        .unwrap();

        // 1. Clean immediately after setup.
        let st =
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), true).unwrap();
        assert!(!st.has_unsaved_work(), "expected clean, got {st:?}");

        // 2. Exec bit flip caught.
        fs::set_permissions(mount.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        let st_mode =
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), true).unwrap();
        assert_eq!(st_mode.dirty_files, 1);
        fs::set_permissions(mount.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();

        // 3. Symlink target change caught.
        fs::remove_file(mount.join("a_link")).unwrap();
        symlink("run.sh", mount.join("a_link")).unwrap();
        let st_link =
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), true).unwrap();
        assert_eq!(st_link.dirty_files, 1);
        fs::remove_file(mount.join("a_link")).unwrap();
        symlink("pkg/sub/a.txt", mount.join("a_link")).unwrap();

        // 4. Deleting an entire tracked directory caught.
        fs::remove_dir_all(mount.join("pkg")).unwrap();
        let st_rmdir =
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), true).unwrap();
        assert_eq!(st_rmdir.dirty_files, 1);

        // 5. Replacing deleted tracked directory with a regular file caught.
        fs::write(mount.join("pkg"), "file where dir was\n").unwrap();
        let st_d2f =
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), true).unwrap();
        assert!(st_d2f.dirty_files >= 1);
        assert!(st_d2f.untracked_files >= 1);
    }

    #[test]
    fn review_regressions_gitlink_typechange_ignore_pipe_stamp_toctou_and_cr_config() {
        let tmp = TempDir::new().unwrap();

        // 1. Uninitialized gitlink replaced by regular file or populated with untracked file MUST be caught!
        let repo = tmp.path().join("gitlink-repo");
        fs::create_dir_all(repo.join("sub")).unwrap();
        run(git(&repo).args(["init", "-b", "main"]), &[0]).unwrap();
        run(git(&repo).args(["config", "user.name", "Test User"]), &[0]).unwrap();
        run(
            git(&repo).args(["config", "user.email", "test@bayou.local"]),
            &[0],
        )
        .unwrap();
        fs::write(repo.join("a.txt"), "hello\n").unwrap();
        let dummy_commit = {
            let sub = tmp.path().join("dummy-sub");
            fs::create_dir_all(&sub).unwrap();
            init_test_repo(&sub)
        };
        run(git(&repo).args(["add", "a.txt"]), &[0]).unwrap();
        run(
            git(&repo).args([
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{dummy_commit},sub"),
            ]),
            &[0],
        )
        .unwrap();
        run(git(&repo).args(["commit", "-q", "-m", "add gitlink"]), &[0]).unwrap();
        let base_sha = resolve_ref(&repo, "HEAD").unwrap();

        // Clean uninitialized gitlink (empty `sub/` dir) is clean.
        let st_clean = inspect_workspace_git(&repo, &base_sha, true).unwrap();
        assert!(
            !st_clean.has_unsaved_work(),
            "empty gitlink dir should be clean: {st_clean:?}"
        );

        // Untracked file placed inside uninitialized gitlink dir MUST be caught.
        fs::write(repo.join("sub/notes.txt"), "secret\n").unwrap();
        let st_inner = inspect_workspace_git(&repo, &base_sha, true).unwrap();
        assert!(
            st_inner.has_unsaved_work(),
            "file inside gitlink dir must block burn: {st_inner:?}"
        );
        fs::remove_file(repo.join("sub/notes.txt")).unwrap();

        // Replacing uninitialized gitlink dir with a regular file (` T sub`) MUST be caught.
        fs::remove_dir(repo.join("sub")).unwrap();
        fs::write(repo.join("sub"), "replaced gitlink with file\n").unwrap();
        let st_type = inspect_workspace_git(&repo, &base_sha, true).unwrap();
        assert!(
            st_type.dirty_files >= 1,
            "gitlink replaced by file must be dirty: {st_type:?}"
        );
        assert!(st_type.has_unsaved_work());

        // 2. Large ignored-file batch (9,000 ignored files in root) MUST NOT deadlock `batch_check_ignore`.
        let pipe_repo = tmp.path().join("pipe-repo");
        fs::create_dir_all(&pipe_repo).unwrap();
        let pipe_sha = init_test_repo(&pipe_repo);
        fs::write(pipe_repo.join(".gitignore"), "node_modules/\n*.tmp\n").unwrap();
        run(git(&pipe_repo).args(["add", ".gitignore"]), &[0]).unwrap();
        run(
            git(&pipe_repo).args(["commit", "-q", "-m", "ignore tmp"]),
            &[0],
        )
        .unwrap();
        let pipe_sha2 = resolve_ref(&pipe_repo, "HEAD").unwrap();
        let _ = pipe_sha;
        for i in 0..9_000 {
            fs::write(
                pipe_repo.join(format!("ignored-artifact-file-name-{i:05}.tmp")),
                "",
            )
            .unwrap();
        }
        let st_pipe = inspect_workspace_git(&pipe_repo, &pipe_sha2, true).unwrap();
        assert!(
            !st_pipe.has_unsaved_work(),
            "9,000 ignored files must complete cleanly: {st_pipe:?}"
        );

        // 3. `stamp_index_stats` MUST refuse when copied index tree OID differs from `head_sha^{tree}`
        // (e.g. concurrent `git add` on host mid-seeding).
        let host = tmp.path().join("toctou-host");
        fs::create_dir_all(&host).unwrap();
        let sha1 = init_test_repo(&host);
        let info = inspect_host_repo(&host, "origin").unwrap();
        let mount = tmp.path().join("toctou-mount");
        fs::create_dir_all(&mount).unwrap();
        fs::write(host.join("hello.txt"), "mid-seed staged edit\n").unwrap();
        run(git(&host).args(["add", "hello.txt"]), &[0]).unwrap();
        // Copy mutated host file into mount, then run materialize_base_index with host_tracked_clean=true
        // simulating the TOCTOU window: base MUST be reset back to pristine v1!
        fs::copy(host.join("hello.txt"), mount.join("hello.txt")).unwrap();
        fs::copy(host.join(".gitignore"), mount.join(".gitignore")).unwrap();
        let idx = tmp.path().join("toctou.index");
        materialize_base_index(
            &info.objects_dir,
            &info.object_format,
            None,
            &info.index_path,
            &mount,
            &sha1,
            &idx,
            true,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(mount.join("hello.txt")).unwrap(),
            "v1\n",
            "mid-seed host git add must NEVER leak into base image"
        );

        // 4. `setup_workspace_git` round-trips a `user.name` containing trailing `\r` via git config fallback!
        setup_workspace_git(
            &mount,
            &info.objects_dir,
            &info.object_format,
            None,
            &idx,
            &sha1,
            &sha1,
            Some("feat/cr"),
            "origin",
            None,
            &[],
            Some("Jane Doe\r"),
            Some("jane@bayou.local"),
        )
        .unwrap();
        assert_eq!(
            git_config(&mount, "user.name").unwrap().as_deref(),
            Some("Jane Doe\r")
        );
    }
}
