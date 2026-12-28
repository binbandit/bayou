use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{BayouError, Result};
use crate::fast_git;
use crate::model::{RepoRecord, WorkspaceGitStatus};
use crate::published::{self, Workspace};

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

fn resolve_common_dir(repo_root: &Path) -> Result<PathBuf> {
    Ok(fs::canonicalize(repo_root.join(git_path(
        repo_root,
        &["rev-parse", "--git-common-dir"],
    )?))?)
}

pub fn inspect_host_repo(path: &Path, preferred_remote: &str) -> Result<HostRepoInfo> {
    let root = find_repo_root(path)?;
    let common_dir = resolve_common_dir(&root)?;
    let objects_dir = common_dir.join("objects");
    let object_format = git_text(&root, &["rev-parse", "--show-object-format"])
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "sha1".into());
    let index_path = root.join(git_path(&root, &["rev-parse", "--git-path", "index"])?);
    let head_sha = resolve_ref(&root, "HEAD")?;
    let remote_head = format!("refs/remotes/{preferred_remote}/HEAD");
    let remote_prefix = format!("refs/remotes/{preferred_remote}/");
    let default_branch = git_text(&root, &["symbolic-ref", &remote_head])
        .ok()
        .and_then(|branch| branch.strip_prefix(&remote_prefix).map(str::to_owned))
        .or_else(|| current_symbolic_branch(&root))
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

/// The newest commit of the base branch the host already has, if it builds on `base`.
/// Offline: it reads what the last `git pull` or `git fetch` left behind.
pub fn newer_host_commit(repo: &RepoRecord, branch: &str, base: &str) -> Option<String> {
    let tracking = if branch.starts_with("refs/") || branch == "HEAD" {
        branch.to_owned()
    } else if repo.remote_url.is_some() {
        format!("refs/remotes/{}/{branch}", repo.remote_name)
    } else {
        format!("refs/heads/{branch}")
    };
    let tip = resolve_ref(&repo.host_path, &tracking).ok()?;
    let builds_on_base = tip != base
        && run(
            git(&repo.host_path).args(["merge-base", "--is-ancestor", base, &tip]),
            &[0],
        )
        .is_ok();
    builds_on_base.then_some(tip)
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
                "--no-tags",
                // Negotiate from branches and pinned bases. Walking every release tag
                // can dominate a one-commit fetch in a large repository.
                "--negotiation-tip=refs/heads/*",
                "--negotiation-tip=refs/remotes/*",
                "--negotiation-tip=refs/bayou/*",
                "--no-auto-maintenance",
                "--no-write-commit-graph",
                "--no-recurse-submodules",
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

pub fn current_symbolic_branch(repo_path: &Path) -> Option<String> {
    git_text(repo_path, &["symbolic-ref", "HEAD"])
        .ok()
        .and_then(|name| name.strip_prefix("refs/heads/").map(str::to_owned))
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
    if parsed.entries.iter().any(fast_git::has_special_index_flags) {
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

#[derive(Debug, Clone, Copy)]
pub struct RepoGitContext<'a> {
    pub objects_dir: &'a Path,
    pub object_format: &'a str,
    pub host_exclude: Option<&'a Path>,
}

#[derive(Debug, Default)]
struct RemoteUrls {
    urls: Vec<String>,
    push_urls: Vec<String>,
    /// Set for a partial clone, whose missing objects Git downloads from this remote on demand.
    promisor: Option<PartialClone>,
}

#[derive(Debug, Default)]
struct PartialClone {
    filter: Option<String>,
}

#[derive(Debug, Default)]
pub struct WorkspaceGitConfig {
    remotes: BTreeMap<String, RemoteUrls>,
    upstream: Option<(String, String)>,
    user_name: Option<String>,
    user_email: Option<String>,
    /// The host's tags right now, which become the workspace's baseline.
    pub host_tags: Vec<u8>,
}

/// Keep the registered remote for Bayou operations and expose the host's other named
/// remotes for explicit pulls. Only copy URLs, never arbitrary host fetch destinations.
pub fn workspace_config(repo: &RepoRecord, branch: Option<&str>) -> Result<WorkspaceGitConfig> {
    let host = &repo.host_path;
    let mut remotes = BTreeMap::from([(
        repo.remote_name.clone(),
        RemoteUrls {
            urls: repo.remote_url.iter().cloned().collect(),
            push_urls: repo.remote_push_urls.clone(),
            promisor: None,
        },
    )]);
    let (mut user_name, mut user_email) = (None, None);
    let (mut tracked_remote, mut tracked_ref) = (None, None);
    // One call for everything, as each one takes longer than all the parsing.
    let out = run(
        git(host).args([
            "config",
            "--show-scope",
            "--null",
            "--get-regexp",
            r"^(user\.(name|email)|remote\..*\.(url|pushurl|promisor|partialclonefilter)|branch\..*\.(remote|merge))$",
        ]),
        &[0, 1],
    )?;
    let out = String::from_utf8_lossy(&out.stdout);
    let mut fields = out.split_terminator('\0');
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        // Git lists the value that wins last.
        match key {
            "user.name" => user_name = Some(value.to_owned()),
            "user.email" => user_email = Some(value.to_owned()),
            _ => {}
        }
        let Some((section, kind)) = key.rsplit_once('.') else {
            continue;
        };
        if branch.is_some() && section.strip_prefix("branch.") == branch {
            match kind {
                "remote" => tracked_remote = Some(value.to_owned()),
                _ => tracked_ref = Some(value.to_owned()),
            }
        }
        let Some(name) = section.strip_prefix("remote.").filter(|_| scope == "local") else {
            continue;
        };
        if matches!(kind, "promisor" | "partialclonefilter") {
            let remote = remotes.entry(name.into()).or_default();
            if kind == "promisor" && value != "true" {
                continue;
            }
            let partial = remote.promisor.get_or_insert_default();
            if kind == "partialclonefilter" {
                partial.filter = Some(value.into());
            }
            continue;
        }
        if name == repo.remote_name {
            continue;
        }
        let remote = remotes.entry(name.into()).or_default();
        let url = absolutize_local_remote_url(host, value);
        if kind == "pushurl" {
            remote.push_urls.push(url);
        } else {
            remote.urls.push(url);
        }
    }
    // A fresh feature branch has no implicit pull target. Preserve existing same-name
    // tracking so a workspace for a host branch can also use plain `git pull`.
    let upstream = branch
        .filter(|branch| tracked_ref == Some(format!("refs/heads/{branch}")))
        .zip(tracked_remote)
        .filter(|(_, remote)| remotes.get(remote).is_some_and(|r| !r.urls.is_empty()))
        .map(|(branch, remote)| (branch.to_owned(), remote));
    Ok(WorkspaceGitConfig {
        remotes,
        upstream,
        user_name,
        user_email,
        host_tags: Vec::new(),
    })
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
pub fn materialize_base_index(
    ctx: RepoGitContext<'_>,
    host_index_source: &Path,
    mount_point: &Path,
    head_sha: &str,
    dest_index_path: &Path,
    host_tracked_clean: bool,
) -> Result<BaseIndexMetadata> {
    let git_dir = GitDir::create(mount_point)?;
    initialize_git_dir(&git_dir.0, ctx, head_sha, None)?;
    install_index(mount_point, &git_dir.0, host_index_source, head_sha)?;

    let tree_oid = resolve_tree_oid(mount_point, head_sha);
    let hash_len = if ctx.object_format == "sha256" {
        32
    } else {
        20
    };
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

    finalize_base_index(
        mount_point,
        &git_dir.0,
        head_sha,
        tree_oid,
        dest_index_path,
        true,
    )
}

/// Workspaces start with isolated refs, but a later fetch can bring in the host's tags. This
/// records what they were, without creating thousands of refs.
pub fn host_tags(host_objects_dir: &Path) -> Result<Vec<u8>> {
    let common_dir = host_objects_dir
        .parent()
        .ok_or_else(|| BayouError::Git("host objects directory has no parent".into()))?;
    published::read_tags(common_dir, git)
}

pub fn setup_workspace_git(
    mount_point: &Path,
    ctx: RepoGitContext<'_>,
    base_index_path: &Path,
    base_commit: &str,
    target_commit: &str,
    branch_name: Option<&str>,
    cfg: WorkspaceGitConfig,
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
    initialize_git_dir(&git_dir.0, ctx, base_commit, Some(cfg))?;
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

/// Have Git look at every file once, so the first `git status` in a workspace finds them cached.
/// Borrows the host's Git directory and writes nothing. Best effort, as it only saves time.
pub fn warm_file_cache(mount_point: &Path, host_objects_dir: &Path, base_index_path: &Path) {
    let Some(host_git_dir) = host_objects_dir.parent() else {
        return;
    };
    let _ = run(
        git(mount_point)
            .env("GIT_DIR", host_git_dir)
            .env("GIT_WORK_TREE", mount_point)
            .env("GIT_INDEX_FILE", base_index_path)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["-c", "core.checkStat=minimal"])
            .args(["status", "--porcelain", "--no-renames"]),
        &[0],
    );
}

/// Stop the file system monitor Git runs in a workspace with `core.fsmonitor` on, and return whether
/// there was one. It only makes `git status` faster, and Git starts it again when it needs to.
pub fn stop_file_monitor(mount_point: &Path) -> bool {
    // Through a link, or found from a parent folder, it would be another repository's.
    let git_dir = mount_point.join(".git");
    let is_own = fs::symlink_metadata(&git_dir).is_ok_and(|metadata| metadata.is_dir());
    let is_socket = |path: &Path| {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
    };
    is_own
        && is_socket(&git_dir.join("fsmonitor--daemon.ipc"))
        && run(
            git(mount_point)
                .env("GIT_DIR", &git_dir)
                .env("GIT_WORK_TREE", mount_point)
                .args(["fsmonitor--daemon", "stop"]),
            &[0],
        )
        .is_ok()
}

/// Inspect a workspace's Git state. Pass `strict = true` before destructive burn checks so
/// `core.checkStat=default` catches same-size timestamp-preserving edits and `status.showUntrackedFiles=normal`
/// overrides any user config hiding untracked files.
pub fn inspect_workspace_git(
    mount_point: &Path,
    base_commit: &str,
    strict: bool,
) -> Result<WorkspaceGitStatus> {
    inspect_workspace_git_with_tree(mount_point, base_commit, None, None, strict)
}

/// Inspect a workspace's Git state using an optional cached `base_tree_oid` to avoid spawning
/// `git rev-parse HEAD^{tree}` when `HEAD == base_commit`.
pub fn inspect_workspace_git_with_tree(
    mount_point: &Path,
    base_commit: &str,
    base_tree_oid: Option<&str>,
    host_repo: Option<&Path>,
    strict: bool,
) -> Result<WorkspaceGitStatus> {
    inspect_workspace_git_with_workers(
        mount_point,
        base_commit,
        base_tree_oid,
        host_repo,
        strict,
        fast_git::worker_count(16),
    )
}

pub(crate) fn inspect_workspace_git_with_workers(
    mount_point: &Path,
    base_commit: &str,
    base_tree_oid: Option<&str>,
    host_repo: Option<&Path>,
    strict: bool,
    workers: usize,
) -> Result<WorkspaceGitStatus> {
    if let Some(status) = fast_git::inspect_workspace_fast_with_workers(
        mount_point,
        base_commit,
        base_tree_oid,
        host_repo,
        strict,
        git,
        workers,
    )? {
        return Ok(status);
    }
    inspect_workspace_git_fallback(mount_point, base_commit, host_repo, strict)
}

fn inspect_workspace_git_fallback(
    mount_point: &Path,
    base_commit: &str,
    host_repo: Option<&Path>,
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

    let git_dir = mount_point.join(".git");
    let workspace = Workspace {
        mount: mount_point,
        base_commit,
        host: host_repo,
        git,
    };
    let unpublished = workspace.unpublished(&head_sha, None)?;
    let examples = workspace.describe(&unpublished, strict);
    if !strict {
        published::remember(mount_point, &unpublished.seen);
    }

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

    let stage_out = run(
        git(mount_point)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "--stage", "-z"]),
        &[0],
    )?;
    let gitlinks: Vec<Vec<u8>> = stage_out
        .stdout
        .split(|&b| b == 0)
        .filter(|e| e.starts_with(b"160000 "))
        .filter_map(|e| {
            e.iter()
                .position(|&b| b == b'\t')
                .map(|t| e[t + 1..].to_vec())
        })
        .collect();
    let initialized_submodules =
        fast_git::count_initialized_submodules(mount_point, &git_dir, &gitlinks, git)?;
    let in_progress_git_op = fast_git::has_in_progress_git_operation(&git_dir);
    let linked_worktrees = fast_git::count_linked_worktrees(&git_dir)?;

    Ok(WorkspaceGitStatus {
        head_sha,
        current_branch,
        dirty_files,
        untracked_files,
        commits_ahead_of_base: unpublished.commits.len(),
        commits_outside_head: unpublished.outside_head,
        stash_count,
        local_tags: unpublished.tags.len(),
        examples,
        initialized_submodules,
        in_progress_git_op,
        linked_worktrees,
    })
}

/// Save `commit`, the workspace's checked `HEAD`, as a new branch in the host repository.
pub fn save_workspace_head_to_host(
    mount_point: &Path,
    commit: &str,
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
    run(
        git(host_repo)
            .args(["fetch", "--no-tags", "--quiet", "--"])
            .arg(&workspace_root)
            .arg(format!("{commit}:{reference}")),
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

/// Whether the workspace holds Git LFS files that the host does not. Fetching a commit into the
/// host copies only its LFS pointers, so the host cannot stand in for the workspace.
pub(crate) fn has_lfs_files_missing_from_host(workspace: &Path, host_repo: &Path) -> Result<bool> {
    let src = resolve_lfs_objects_dir(workspace, None)?;
    if !src.exists() {
        // A custom `lfs.storage` can be an absolute path into a workspace that is not mounted.
        return Ok(git_config(workspace, "lfs.storage")?.is_some());
    }
    let dst = resolve_lfs_objects_dir(host_repo, None)?;
    let mut missing = false;
    let complete = fast_git::walk_files(&src, &mut |path, _| {
        missing |= !path
            .strip_prefix(&src)
            .is_ok_and(|name| dst.join(name).is_file());
    });
    Ok(missing || !complete)
}

fn resolve_lfs_objects_dir(
    repo_root: &Path,
    original_mount_point: Option<&Path>,
) -> Result<PathBuf> {
    let common = resolve_common_dir(repo_root)?;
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
    let orig_canon = fs::canonicalize(orig).ok();
    let orig_no_priv = orig
        .to_str()
        .and_then(|s| s.strip_prefix("/private"))
        .map(Path::new);
    let abs_no_priv = abs_path
        .to_str()
        .and_then(|s| s.strip_prefix("/private"))
        .map(Path::new);
    for candidate_path in [Some(abs_path), abs_no_priv].into_iter().flatten() {
        for prefix in [Some(orig), orig_canon.as_deref(), orig_no_priv]
            .into_iter()
            .flatten()
        {
            if let Ok(rel) = candidate_path.strip_prefix(prefix) {
                return active_mount_point.join(rel);
            }
        }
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
    published::remember_push(mount_point, remote_name, pinned_sha, git);

    if current_symbolic_branch(mount_point).as_deref() == Some(branch_name) {
        let _ = set_upstream(&mount_point.join(".git"), branch_name, remote_name);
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

pub fn sync_mount_to_commit(
    mount_point: &Path,
    ctx: RepoGitContext<'_>,
    prev_index_path: &Path,
    prev_commit: &str,
    new_commit: &str,
    new_index_dest: &Path,
) -> Result<BaseIndexMetadata> {
    sync_base_to_commit(
        mount_point,
        ctx,
        BaseSyncSource {
            index_path: prev_index_path,
            commit: prev_commit,
            is_clean: false,
            config: None,
        },
        new_commit,
        new_index_dest,
        true,
    )
}

pub(crate) struct BaseSyncSource<'a> {
    pub index_path: &'a Path,
    pub commit: &'a str,
    /// The immutable base was verified clean and no warm hook ran afterwards.
    pub is_clean: bool,
    /// Lets the checkout of a partial clone download the files it needs.
    pub config: Option<WorkspaceGitConfig>,
}

pub(crate) fn sync_base_to_commit(
    mount_point: &Path,
    ctx: RepoGitContext<'_>,
    source: BaseSyncSource<'_>,
    new_commit: &str,
    new_index_dest: &Path,
    verify_clean: bool,
) -> Result<BaseIndexMetadata> {
    let git_dir = GitDir::create(mount_point)?;
    initialize_git_dir(&git_dir.0, ctx, source.commit, source.config)?;
    let in_image_index = mount_point.join(BASE_INDEX_IN_IMAGE);
    if in_image_index.is_file() {
        fast_git::clone_or_copy_file(&in_image_index, &git_dir.0.join("index"))?;
    } else {
        install_index(mount_point, &git_dir.0, source.index_path, source.commit)?;
    }
    // The temporary Git directory has no local hooks. Use a real checkout
    // whenever Git config could supply hooks such as post-checkout.
    if source.is_clean
        && git(mount_point)
            .args(["config", "--get-regexp", r"^(core\.hookspath|hook\.)"])
            .output()
            .is_ok_and(|out| out.status.code() == Some(1))
        && run(
            git(mount_point).args(["read-tree", "-m", "-u", new_commit]),
            &[0],
        )
        .is_ok()
    {
        // A one-tree merge reuses unchanged index entries on a verified immutable base.
        fs::write(git_dir.0.join("HEAD"), format!("{new_commit}\n"))?;
    } else {
        // Copied/remounted indexes can have stale stat data even when their contents
        // are clean. The original forced checkout remains the safe fallback.
        checkout(mount_point, new_commit)?;
        refresh_index(mount_point)?;
    }
    let tree_oid = resolve_tree_oid(mount_point, new_commit);
    finalize_base_index(
        mount_point,
        &git_dir.0,
        new_commit,
        tree_oid,
        new_index_dest,
        verify_clean,
    )
}

fn finalize_base_index(
    mount_point: &Path,
    git_dir: &Path,
    commit: &str,
    tree_oid: Option<String>,
    dest_index_path: &Path,
    verify_clean: bool,
) -> Result<BaseIndexMetadata> {
    let index_in_git = git_dir.join("index");
    let in_image_index = mount_point.join(BASE_INDEX_IN_IMAGE);
    let _ = fs::remove_file(&in_image_index);
    fast_git::clone_or_copy_file(&index_in_git, &in_image_index)?;
    save_index(&index_in_git, dest_index_path)?;
    let is_clean = verify_clean
        && inspect_workspace_git_with_tree(mount_point, commit, tree_oid.as_deref(), None, false)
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
    // Git's file system monitor keeps running and holds the volume open, so never start it. Nor
    // should a check that decides whether work can be deleted rely on what it saw.
    command.args(["-c", "core.fsmonitor=false"]);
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

/// Detect working-tree edits on files hidden from `git status` by `assume-unchanged` or
/// `skip-worktree` index flags. Returns immediately with 0 when no entries carry those flags.
fn count_dirty_hidden_index_entries(mount_point: &Path) -> Result<usize> {
    let list = run(
        git(mount_point)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .args(["ls-files", "-v", "-z"]),
        &[0],
    )?;
    let flagged: HashSet<Vec<u8>> = list
        .stdout
        .split(|&b| b == 0)
        .filter(|e| e.len() > 2 && (e[0].is_ascii_lowercase() || e[0] == b'S') && e[1] == b' ')
        .map(|e| e[2..].to_vec())
        .collect();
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
    for entry in stage.stdout.split(|&b| b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let path_bytes = &entry[tab + 1..];
        if !flagged.contains(path_bytes) {
            continue;
        }
        matched += 1;
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let mut parts = meta.split_whitespace();
        let mode = parts
            .next()
            .and_then(|s| u32::from_str_radix(s, 8).ok())
            .unwrap_or(0);
        let matches = parts.next().is_some_and(|oid| {
            fast_git::entry_matches_worktree(mount_point, path_bytes, mode, oid, git)
        });
        if !matches {
            dirty += 1;
        }
    }
    // Conservatively count any flagged entry we somehow could not match in `--stage`.
    Ok(dirty + flagged.len().saturating_sub(matched))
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
    ctx: RepoGitContext<'_>,
    commit: &str,
    cfg: Option<WorkspaceGitConfig>,
) -> Result<()> {
    let host_objects_dir = std::path::absolute(ctx.objects_dir)?;
    let mut alternates = host_objects_dir.as_os_str().as_bytes().to_vec();
    alternates.push(b'\n');
    fs::create_dir_all(path.join("objects/info"))?;
    fs::create_dir_all(path.join("info"))?;
    fs::create_dir_all(path.join("refs/heads"))?;
    fs::write(path.join("objects/info/alternates"), alternates)?;
    // Without the host's shallow boundary, Git walks into history the host never downloaded.
    if let Some(shallow) = host_objects_dir.parent().map(|dir| dir.join("shallow"))
        && shallow.is_file()
    {
        fs::copy(shallow, path.join("shallow"))?;
    }

    let mut excludes = String::from(MACOS_ROOT_EXCLUDES);
    if let Some(host_ex) = ctx.host_exclude
        && let Ok(existing) = fs::read_to_string(host_ex)
    {
        excludes.push('\n');
        excludes.push_str(&existing);
    }
    fs::write(path.join("info/exclude"), excludes)?;
    fs::write(path.join("HEAD"), format!("{commit}\n"))?;
    // `logAllRefUpdates = always` makes Git note whether a tag was fetched or created here, which
    // is how `published` tells them apart.
    let mut config_body = if ctx.object_format == "sha1" || ctx.object_format.is_empty() {
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tuntrackedCache = true\n\tlogAllRefUpdates = always\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n".to_string()
    } else {
        format!(
            "[core]\n\trepositoryformatversion = 1\n\tfilemode = true\n\tbare = false\n\tcheckStat = minimal\n\tuntrackedCache = true\n\tlogAllRefUpdates = always\n[extensions]\n\tobjectformat = {}\n[gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n",
            ctx.object_format
        )
    };
    let mut deferred_sets: Vec<(String, String, bool)> = Vec::new();
    let mut push_cfg = |buf: &mut String,
                        field: &str,
                        full_key: String,
                        val: &str,
                        allow_inline: bool,
                        is_add: bool| {
        if allow_inline && let Some(escaped) = fast_git::escape_git_config_value(val) {
            buf.push_str(&format!("\t{field} = {escaped}\n"));
        } else {
            deferred_sets.push((full_key, val.to_string(), is_add));
        }
    };
    let WorkspaceGitConfig {
        remotes,
        upstream,
        user_name,
        user_email,
        host_tags,
    } = cfg.unwrap_or_default();
    fs::write(path.join(published::BASE_TAGS), host_tags)?;
    for (
        remote_name,
        RemoteUrls {
            urls,
            push_urls,
            promisor,
        },
    ) in &remotes
    {
        let remote_safe = !remote_name.contains(['\r', '\n']);
        let mut remote_lines = String::new();
        for url in urls {
            push_cfg(
                &mut remote_lines,
                "url",
                format!("remote.{remote_name}.url"),
                url,
                remote_safe,
                true,
            );
        }
        if !urls.is_empty() {
            let fetch = format!("+refs/heads/*:refs/remotes/{remote_name}/*");
            push_cfg(
                &mut remote_lines,
                "fetch",
                format!("remote.{remote_name}.fetch"),
                &fetch,
                remote_safe,
                false,
            );
            // Auto-followed tags have no remote-tracking counterpart. Keep branch pulls
            // lightweight even in repositories with years of release tags.
            remote_lines.push_str("\ttagOpt = --no-tags\n");
            // After a merge the remote branch is often deleted. Its tracking ref is then the only
            // proof that the work was pushed, so a global `fetch.prune` must not remove it.
            remote_lines.push_str("\tprune = false\n");
        }
        if let Some(PartialClone { filter }) = promisor {
            remote_lines.push_str("\tpromisor = true\n");
            if let Some(filter) = filter {
                push_cfg(
                    &mut remote_lines,
                    "partialclonefilter",
                    format!("remote.{remote_name}.partialclonefilter"),
                    filter,
                    remote_safe,
                    false,
                );
            }
        }
        for push_url in push_urls {
            push_cfg(
                &mut remote_lines,
                "pushurl",
                format!("remote.{remote_name}.pushurl"),
                push_url,
                remote_safe,
                true,
            );
        }
        if !remote_lines.is_empty() {
            let escaped_remote = escape_git_config_subsection(remote_name);
            config_body.push_str(&format!("[remote \"{escaped_remote}\"]\n{remote_lines}"));
        }
    }
    if user_name.is_some() || user_email.is_some() {
        let mut user_lines = String::new();
        if let Some(name) = user_name {
            push_cfg(
                &mut user_lines,
                "name",
                "user.name".into(),
                &name,
                true,
                false,
            );
        }
        if let Some(email) = user_email {
            push_cfg(
                &mut user_lines,
                "email",
                "user.email".into(),
                &email,
                true,
                false,
            );
        }
        if !user_lines.is_empty() {
            config_body.push_str(&format!("[user]\n{user_lines}"));
        }
    }
    fs::write(path.join("config"), config_body)?;
    for (key, value, is_add) in deferred_sets {
        set_config(path, &key, &value, is_add)?;
    }
    if let Some((branch, remote)) = upstream {
        set_upstream(path, &branch, &remote)?;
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

fn set_upstream(git_dir: &Path, branch: &str, remote: &str) -> Result<()> {
    set_config(git_dir, &format!("branch.{branch}.remote"), remote, false)?;
    set_config(
        git_dir,
        &format!("branch.{branch}.merge"),
        &format!("refs/heads/{branch}"),
        false,
    )
}

fn set_config(git_dir: &Path, key: &str, value: &str, add: bool) -> Result<()> {
    let mount = git_dir.parent().expect(".git has a parent");
    let mut cmd = git(mount);
    cmd.args(["config", "--file", ".git/config"]);
    if add {
        cmd.arg("--add");
    }
    cmd.args(["--", key, value]);
    run(&mut cmd, &[0])?;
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
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn g(dir: &Path, args: &[&str]) {
        run(git(dir).args(args), &[0]).unwrap();
    }

    fn init_test_repo(dir: &Path) -> String {
        fs::create_dir_all(dir).unwrap();
        g(dir, &["init", "-b", "main"]);
        g(dir, &["config", "user.name", "Test User"]);
        g(dir, &["config", "user.email", "test@bayou.local"]);
        fs::write(dir.join("hello.txt"), "v1\n").unwrap();
        fs::write(dir.join(".gitignore"), "node_modules/\n").unwrap();
        g(dir, &["add", "."]);
        g(dir, &["commit", "-q", "-m", "initial"]);
        resolve_ref(dir, "HEAD").unwrap()
    }

    fn init_repo_with_remote(root: &Path) -> (PathBuf, String) {
        let remote = root.join("origin.git");
        fs::create_dir_all(&remote).unwrap();
        g(&remote, &["init", "--bare", "-b", "main"]);
        let host = root.join("host");
        let sha = init_test_repo(&host);
        run(
            git(&host).args(["remote", "add", "origin"]).arg(&remote),
            &[0],
        )
        .unwrap();
        g(&host, &["push", "-q", "-u", "origin", "main"]);
        (host, sha)
    }

    fn ctx_of(info: &HostRepoInfo) -> RepoGitContext<'_> {
        RepoGitContext {
            objects_dir: &info.objects_dir,
            object_format: &info.object_format,
            host_exclude: None,
        }
    }

    fn ws_cfg(
        info: &HostRepoInfo,
        user_name: Option<&str>,
        user_email: Option<&str>,
    ) -> WorkspaceGitConfig {
        WorkspaceGitConfig {
            remotes: BTreeMap::from([(
                "origin".into(),
                RemoteUrls {
                    urls: info.remote_url.iter().cloned().collect(),
                    push_urls: info.remote_push_urls.clone(),
                    promisor: None,
                },
            )]),
            upstream: None,
            user_name: user_name.map(str::to_owned),
            user_email: user_email.map(str::to_owned),
            host_tags: host_tags(&info.objects_dir).unwrap(),
        }
    }

    #[test]
    fn workspace_git_branch_stashes_push_and_save_work_end_to_end() {
        let tmp = TempDir::new().unwrap();
        let (host, sha1) = init_repo_with_remote(tmp.path());

        // Dirty host before seeding -> materialize_base_index must still produce clean v1.
        fs::write(host.join("hello.txt"), "HOST DIRTY WIP\n").unwrap();
        let info = inspect_host_repo(&host, "origin").unwrap();

        let mount = tmp.path().join("ws-mount");
        fs::create_dir_all(mount.join("node_modules/pkg")).unwrap();
        fs::write(mount.join("hello.txt"), "HOST DIRTY WIP\n").unwrap();
        fs::write(mount.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(mount.join("node_modules/pkg/index.js"), "warm").unwrap();

        let base_idx = tmp.path().join("base.index");
        materialize_base_index(
            ctx_of(&info),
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
            ctx_of(&info),
            &base_idx,
            &sha1,
            &sha1,
            Some("feat/login"),
            ws_cfg(&info, Some("Test User"), Some("test@bayou.local")),
        )
        .unwrap();

        let st0 = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st0.current_branch.as_deref(), Some("feat/login"));
        assert!(!st0.has_unsaved_work());

        // Verify stash detection even when working tree is clean & HEAD == base
        fs::write(mount.join("hello.txt"), "stashed wip\n").unwrap();
        g(&mount, &["stash", "push", "-q"]);
        let st_stash = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_stash.stash_count, 1);
        assert!(st_stash.has_unsaved_work());
        g(&mount, &["stash", "pop", "-q"]);

        // Commit on feat/login, save to host, push to remote
        g(&mount, &["add", "hello.txt"]);
        g(&mount, &["commit", "-q", "-m", "agent change"]);
        let st_ahead = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_ahead.commits_ahead_of_base, 1);

        assert_eq!(
            save_workspace_head_to_host(&mount, &st_ahead.head_sha, None, &host, "feat/saved")
                .unwrap(),
            st_ahead.head_sha
        );
        // It saves the commit that was checked, whatever `HEAD` is by then, or nothing at all.
        let save =
            |commit: &str, branch| save_workspace_head_to_host(&mount, commit, None, &host, branch);
        assert_eq!(save(&sha1, "feat/checked").unwrap(), sha1);
        save(&"1".repeat(40), "feat/unknown").unwrap_err();
        assert!(resolve_ref(&host, "refs/heads/feat/unknown").is_err());
        assert_eq!(
            push_workspace_head(&mount, "origin", "feat/login", false).unwrap(),
            st_ahead.head_sha
        );
        let st_pushed = inspect_workspace_git(&mount, &sha1, true).unwrap();
        assert_eq!(st_pushed.commits_ahead_of_base, 0);
        assert!(!st_pushed.has_unsaved_work());
    }

    #[test]
    fn sync_incrementally_updates_clean_bases_and_resets_warm_edits() {
        use std::os::unix::fs::{MetadataExt, symlink};
        for format in ["sha1", "sha256"] {
            for clean in [true, false] {
                let tmp = TempDir::new().unwrap();
                let host = tmp.path().join("host");
                fs::create_dir_all(&host).unwrap();
                g(
                    &host,
                    &["init", "-b", "main", &format!("--object-format={format}")],
                );
                init_test_repo(&host);
                for file in ["unchanged", "deleted", "renamed", "file-dir", "run.sh"] {
                    fs::write(host.join(file), "original\n").unwrap();
                }
                fs::create_dir_all(host.join("dir-file")).unwrap();
                fs::write(host.join("dir-file/child"), "child\n").unwrap();
                symlink("hello.txt", host.join("link")).unwrap();
                g(&host, &["add", "."]);
                g(&host, &["commit", "-qm", "base"]);
                let prev = resolve_ref(&host, "HEAD").unwrap();
                let mount = tmp.path().join("mount");
                run(
                    git(tmp.path())
                        .args(["clone", "--quiet"])
                        .arg(&host)
                        .arg(&mount),
                    &[0],
                )
                .unwrap();
                fs::remove_dir_all(mount.join(".git")).unwrap();
                let info = inspect_host_repo(&host, "origin").unwrap();
                let idx1 = tmp.path().join("index1");
                let meta = materialize_base_index(
                    ctx_of(&info),
                    &info.index_path,
                    &mount,
                    &prev,
                    &idx1,
                    false,
                )
                .unwrap();
                assert!(meta.is_clean);
                let unchanged = fs::metadata(mount.join("unchanged")).unwrap();
                if !clean {
                    fs::write(mount.join("unchanged"), "warm hook changed tracked file\n").unwrap();
                }
                fs::write(host.join("hello.txt"), "upstream\n").unwrap();
                fs::remove_file(host.join("deleted")).unwrap();
                fs::rename(host.join("renamed"), host.join("new-name")).unwrap();
                fs::remove_file(host.join("file-dir")).unwrap();
                fs::create_dir(host.join("file-dir")).unwrap();
                fs::write(host.join("file-dir/child"), "new child\n").unwrap();
                fs::remove_dir_all(host.join("dir-file")).unwrap();
                fs::write(host.join("dir-file"), "now a file\n").unwrap();
                fs::set_permissions(host.join("run.sh"), fs::Permissions::from_mode(0o755))
                    .unwrap();
                fs::remove_file(host.join("link")).unwrap();
                symlink("new-name", host.join("link")).unwrap();
                g(&host, &["add", "."]);
                g(&host, &["commit", "-qm", "upstream changes"]);
                let next = resolve_ref(&host, "HEAD").unwrap();
                let idx2 = tmp.path().join("index2");
                let meta = sync_base_to_commit(
                    &mount,
                    ctx_of(&info),
                    BaseSyncSource {
                        index_path: &idx1,
                        commit: &prev,
                        is_clean: clean,
                        config: None,
                    },
                    &next,
                    &idx2,
                    true,
                )
                .unwrap();
                assert!(meta.is_clean);
                assert_eq!(
                    fs::read_to_string(mount.join("hello.txt")).unwrap(),
                    "upstream\n"
                );
                assert_eq!(
                    fs::read_to_string(mount.join("unchanged")).unwrap(),
                    "original\n"
                );
                assert!(!mount.join("deleted").exists());
                assert!(!mount.join("renamed").exists());
                assert!(mount.join("new-name").is_file());
                assert!(mount.join("file-dir/child").is_file());
                assert!(mount.join("dir-file").is_file());
                assert_eq!(
                    fs::read_link(mount.join("link")).unwrap(),
                    Path::new("new-name")
                );
                assert_ne!(
                    fs::metadata(mount.join("run.sh")).unwrap().mode() & 0o111,
                    0
                );
                if clean {
                    let after = fs::metadata(mount.join("unchanged")).unwrap();
                    assert_eq!(
                        (after.ino(), after.mtime(), after.mtime_nsec()),
                        (unchanged.ino(), unchanged.mtime(), unchanged.mtime_nsec())
                    );
                }
                setup_workspace_git(
                    &mount,
                    ctx_of(&info),
                    &idx2,
                    &next,
                    &next,
                    None,
                    ws_cfg(&info, None, None),
                )
                .unwrap();
                assert!(
                    !inspect_workspace_git(&mount, &next, true)
                        .unwrap()
                        .has_unsaved_work()
                );
            }
        }
    }

    #[test]
    fn sync_mount_preserves_ignored_dependencies() {
        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        let sha1 = init_test_repo(&host);

        let mount = tmp.path().join("sync-mount");
        fs::create_dir_all(mount.join("node_modules/dep")).unwrap();
        fs::write(mount.join("hello.txt"), "v1\n").unwrap();
        fs::write(mount.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(mount.join("node_modules/dep/a.js"), "cached").unwrap();

        let info = inspect_host_repo(&host, "origin").unwrap();
        let idx1 = tmp.path().join("idx1");
        materialize_base_index(ctx_of(&info), &info.index_path, &mount, &sha1, &idx1, false)
            .unwrap();

        fs::write(host.join("hello.txt"), "v2 upstream\n").unwrap();
        fs::write(host.join("new_file.txt"), "added\n").unwrap();
        g(&host, &["add", "."]);
        g(&host, &["commit", "-q", "-m", "upstream v2"]);
        let sha2 = resolve_ref(&host, "HEAD").unwrap();

        let idx2 = tmp.path().join("idx2");
        let meta = sync_base_to_commit(
            &mount,
            ctx_of(&info),
            BaseSyncSource {
                index_path: &idx1,
                commit: &sha1,
                is_clean: true,
                config: None,
            },
            &sha2,
            &idx2,
            true,
        )
        .unwrap();
        assert!(meta.is_clean);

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
        // Warm edits must be restored even for paths identical in both commits.
        fs::write(mount.join(".gitignore"), "warm edit\n").unwrap();
        let meta = sync_base_to_commit(
            &mount,
            ctx_of(&info),
            BaseSyncSource {
                index_path: &idx2,
                commit: &sha2,
                is_clean: false,
                config: None,
            },
            &sha1,
            &idx1,
            false,
        )
        .unwrap();
        assert!(!meta.is_clean);
        assert!(!mount.join("new_file.txt").exists());
        assert_eq!(
            fs::read_to_string(mount.join(".gitignore")).unwrap(),
            "node_modules/\n"
        );
        assert_eq!(fs::read_to_string(mount.join("hello.txt")).unwrap(), "v1\n");
    }

    #[test]
    fn pin_and_unpin_host_refs_succeed() {
        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        let sha1 = init_test_repo(&host);
        pin_host_commit(&host, "mono/gen-1", &sha1).unwrap();
        assert_eq!(resolve_ref(&host, "refs/bayou/mono/gen-1").unwrap(), sha1);
        unpin_all_repo_refs(&host, "mono");
        assert!(resolve_ref(&host, "refs/bayou/mono/gen-1").is_err());
    }

    #[test]
    fn fetched_host_tags_are_not_workspace_work() {
        let tmp = TempDir::new().unwrap();
        let (host, base) = init_repo_with_remote(tmp.path());
        // A deleted build branch leaves commits reachable only through tags.
        g(&host, &["checkout", "-q", "--detach"]);
        g(&host, &["commit", "--allow-empty", "-qm", "build"]);
        let build = resolve_ref(&host, "HEAD").unwrap();
        let ci = host.join(".git/refs/tags/ci");
        fs::create_dir_all(&ci).unwrap();
        for n in 0..512 {
            fs::write(ci.join(n.to_string()), format!("{build}\n")).unwrap();
        }
        g(&host, &["commit", "--allow-empty", "-qm", "release"]);
        g(&host, &["tag", "-am", "release", "v1"]);
        g(&host, &["checkout", "-q", "main"]);
        g(&host, &["push", "-q", "origin", "--tags"]);

        let info = inspect_host_repo(&host, "origin").unwrap();
        let mount = tmp.path().join("workspace");
        fs::create_dir(&mount).unwrap();
        let index = tmp.path().join("base.index");
        materialize_base_index(
            ctx_of(&info),
            &info.index_path,
            &mount,
            &base,
            &index,
            false,
        )
        .unwrap();
        setup_workspace_git(
            &mount,
            ctx_of(&info),
            &index,
            &base,
            &base,
            Some("topic"),
            ws_cfg(&info, Some("Test User"), Some("test@bayou.local")),
        )
        .unwrap();
        g(&mount, &["fetch", "-q", "origin", "--tags"]);
        assert_eq!(git_text(&mount, &["tag"]).unwrap().lines().count(), 513);

        let check = |ahead, outside, tags| {
            let fast = fast_git::inspect_workspace_fast(&mount, &base, None, true, git)
                .unwrap()
                .expect("must exercise the fast path");
            let slow = inspect_workspace_git_fallback(&mount, &base, None, true).unwrap();
            assert_eq!(fast, slow);
            assert_eq!(fast.commits_ahead_of_base, ahead);
            assert_eq!(fast.commits_outside_head, outside);
            assert_eq!(fast.local_tags, tags);
            assert_eq!(fast.has_unsaved_work(), ahead + tags > 0);
            assert_eq!(fast.has_work_outside_head(), outside + tags > 0);
        };
        check(0, 0, 0);
        g(&mount, &["pack-refs", "--all"]);
        g(&host, &["tag", "-d", "ci/0"]);
        check(0, 0, 0); // Host changes cannot rewrite the workspace's baseline.
        g(&mount, &["commit", "--allow-empty", "-qm", "local"]);
        check(1, 0, 0);
        g(&mount, &["tag", "mine", &build]);
        check(1, 0, 1); // New name on a covered commit.
        g(&mount, &["tag", "-f", "ci/1"]);
        g(&mount, &["reset", "--hard", "-q", &base]);
        check(1, 1, 2); // The local commit now survives only through a moved tag.

        // Git's own log proves `ci/0` was fetched even with no snapshot to compare against.
        fs::remove_file(mount.join(".git").join(published::BASE_TAGS)).unwrap();
        check(1, 1, 2);
        // Older workspaces have neither, so they can only compare with current host tags.
        fs::remove_dir_all(mount.join(".git/logs/refs/tags")).unwrap();
        check(1, 1, 3);
        g(&host, &["tag", "ci/0", &build]);
        g(&mount, &["tag", "-d", "mine", "ci/1"]);
        check(0, 0, 0);
    }

    #[test]
    fn only_a_workspaces_own_file_monitor_is_asked_to_stop() {
        use std::io::{Read, Write};
        use std::os::unix::net::{UnixListener, UnixStream};

        let tmp = TempDir::new().unwrap();
        let [ours, theirs] = ["ours", "theirs"].map(|name| {
            g(tmp.path(), &["init", "-q", name]);
            tmp.path().join(name).join(".git/fsmonitor--daemon.ipc")
        });
        let listener = UnixListener::bind(&theirs).unwrap();
        let first_message = std::thread::spawn(move || {
            let mut message = [0; 4];
            listener.accept().unwrap().0.read_exact(&mut message).ok();
            message
        });
        std::os::unix::fs::symlink(&theirs, &ours).unwrap();

        assert!(!stop_file_monitor(&tmp.path().join("ours")));
        UnixStream::connect(&theirs)
            .and_then(|mut stream| stream.write_all(b"test"))
            .ok();
        assert_eq!(&first_message.join().unwrap(), b"test");
    }

    #[test]
    fn both_inspectors_require_an_exact_tag_backup_and_count_shared_history_once() {
        let tmp = TempDir::new().unwrap();
        let (host, base) = init_repo_with_remote(tmp.path());
        g(&host, &["tag", "shared"]);
        g(&host, &["clone", "--shared", ".", "../workspace"]);
        let ws = tmp.path().join("workspace");
        g(&ws, &["config", "user.name", "Test"]);
        g(&ws, &["config", "user.email", "test@bayou.local"]);
        g(&ws, &["tag", "private-name"]);
        g(&ws, &["commit", "--allow-empty", "-m", "common"]);
        g(&ws, &["checkout", "-b", "side"]);
        g(&ws, &["commit", "--allow-empty", "-m", "side"]);
        g(&ws, &["tag", "-a", "private", "-m", "keep this"]);
        g(&ws, &["checkout", "main"]);
        g(&ws, &["commit", "--allow-empty", "-m", "head"]);

        let inspect = || {
            [
                inspect_workspace_git_with_tree(&ws, &base, None, Some(&host), true).unwrap(),
                inspect_workspace_git_fallback(&ws, &base, Some(&host), true).unwrap(),
            ]
        };
        for status in inspect() {
            assert_eq!(status.local_tags, 2);
            assert_eq!(status.commits_ahead_of_base, 3);
            assert_eq!(status.commits_outside_head, 1);
        }

        // Once the host has the tag, its history also covers the side branch.
        g(&host, &["fetch", "../workspace", "--tags"]);
        g(&host, &["pack-refs", "--all"]);
        for status in inspect() {
            assert_eq!(status.local_tags, 0);
            assert_eq!(status.commits_ahead_of_base, 1);
            assert_eq!(status.commits_outside_head, 0);
            assert!(!status.has_work_outside_head());
        }
    }

    #[test]
    fn kite_internal_refs_do_not_block_burn_while_user_refs_still_do() {
        let tmp = TempDir::new().unwrap();
        let (host, base_sha) = init_repo_with_remote(tmp.path());

        // Simulate a Kite quicksave commit + landed commit + published branch + refs/kite/* undo refs.
        g(&host, &["checkout", "-q", "-b", "feat/kite"]);
        fs::write(host.join("hello.txt"), "v2 from kite\n").unwrap();
        g(&host, &["add", "hello.txt"]);
        g(&host, &["commit", "-q", "-m", "[kite] save"]);
        let pre_land = resolve_ref(&host, "HEAD").unwrap();
        for r in [
            "refs/kite/pre_land",
            "refs/kite/land_state",
            "refs/kite/keepalive/1796640000",
        ] {
            g(&host, &["update-ref", r, &pre_land]);
        }
        g(
            &host,
            &["commit", "--amend", "-q", "-m", "feat: polished commit"],
        );
        g(&host, &["push", "-q", "-u", "origin", "feat/kite"]);

        for st in [
            inspect_workspace_git(&host, &base_sha, true).unwrap(),
            inspect_workspace_git_fallback(&host, &base_sha, None, true).unwrap(),
        ] {
            assert_eq!(st.commits_ahead_of_base, 0);
            assert_eq!(st.commits_outside_head, 0);
            assert!(!st.has_unsaved_work());
        }

        // Real user notes / side refs MUST still block burn!
        g(&host, &["notes", "add", "-m", "important note"]);
        for st in [
            inspect_workspace_git(&host, &base_sha, true).unwrap(),
            inspect_workspace_git_fallback(&host, &base_sha, None, true).unwrap(),
        ] {
            assert!(st.commits_ahead_of_base >= 1);
            assert!(st.has_unsaved_work());
        }
    }

    #[test]
    fn fast_git_detects_deleted_tracked_dir_symlinks_exec_and_stamp_index() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let host = tmp.path().join("host");
        fs::create_dir_all(host.join("pkg/sub")).unwrap();
        g(&host, &["init", "-b", "main"]);
        g(&host, &["config", "user.name", "Test User"]);
        g(&host, &["config", "user.email", "test@bayou.local"]);
        fs::write(host.join("pkg/sub/a.txt"), "hello\n").unwrap();
        fs::write(host.join("run.sh"), "#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(host.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        symlink("pkg/sub/a.txt", host.join("a_link")).unwrap();
        g(&host, &["add", "."]);
        g(&host, &["commit", "-q", "-m", "init"]);
        let sha = resolve_ref(&host, "HEAD").unwrap();

        let info = inspect_host_repo(&host, "origin").unwrap();
        assert!(host_tracked_tree_is_clean(&info));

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
            ctx_of(&info),
            &info.index_path,
            &mount,
            &sha,
            &base_idx,
            true,
        )
        .unwrap();
        assert!(
            meta.is_clean && meta.tree_oid.is_some() && mount.join(BASE_INDEX_IN_IMAGE).is_file()
        );

        setup_workspace_git(
            &mount,
            ctx_of(&info),
            &base_idx,
            &sha,
            &sha,
            Some("feat/test"),
            ws_cfg(&info, Some("Test User"), Some("test@bayou.local")),
        )
        .unwrap();
        let inspect = || {
            inspect_workspace_git_with_tree(&mount, &sha, meta.tree_oid.as_deref(), None, true)
                .unwrap()
        };

        assert!(!inspect().has_unsaved_work());

        fs::set_permissions(mount.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(inspect().dirty_files, 1);
        fs::set_permissions(mount.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();

        fs::remove_file(mount.join("a_link")).unwrap();
        symlink("run.sh", mount.join("a_link")).unwrap();
        assert_eq!(inspect().dirty_files, 1);
        fs::remove_file(mount.join("a_link")).unwrap();
        symlink("pkg/sub/a.txt", mount.join("a_link")).unwrap();

        fs::remove_dir_all(mount.join("pkg")).unwrap();
        assert_eq!(inspect().dirty_files, 1);

        fs::write(mount.join("pkg"), "file where dir was\n").unwrap();
        let st_d2f = inspect();
        assert!(st_d2f.dirty_files >= 1 && st_d2f.untracked_files >= 1);
    }

    #[test]
    fn review_regressions_gitlink_typechange_ignore_pipe_stamp_toctou_and_cr_config() {
        let tmp = TempDir::new().unwrap();

        // 1. Uninitialized gitlink replaced by regular file or populated with untracked file MUST be caught.
        let repo = tmp.path().join("gitlink-repo");
        fs::create_dir_all(repo.join("sub")).unwrap();
        g(&repo, &["init", "-b", "main"]);
        g(&repo, &["config", "user.name", "Test User"]);
        g(&repo, &["config", "user.email", "test@bayou.local"]);
        fs::write(repo.join("a.txt"), "hello\n").unwrap();
        let dummy_commit = init_test_repo(&tmp.path().join("dummy-sub"));
        g(&repo, &["add", "a.txt"]);
        g(
            &repo,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{dummy_commit},sub"),
            ],
        );
        g(&repo, &["commit", "-q", "-m", "add gitlink"]);
        let base_sha = resolve_ref(&repo, "HEAD").unwrap();

        assert!(
            !inspect_workspace_git(&repo, &base_sha, true)
                .unwrap()
                .has_unsaved_work()
        );

        fs::write(repo.join("sub/notes.txt"), "secret\n").unwrap();
        assert!(
            inspect_workspace_git(&repo, &base_sha, true)
                .unwrap()
                .has_unsaved_work()
        );
        fs::remove_file(repo.join("sub/notes.txt")).unwrap();

        fs::remove_dir(repo.join("sub")).unwrap();
        fs::write(repo.join("sub"), "replaced gitlink with file\n").unwrap();
        let st_type = inspect_workspace_git(&repo, &base_sha, true).unwrap();
        assert!(st_type.dirty_files >= 1 && st_type.has_unsaved_work());

        // 2. Large ignored-file batch (9,000 ignored files in root) MUST NOT deadlock `batch_check_ignore`.
        let pipe_repo = tmp.path().join("pipe-repo");
        init_test_repo(&pipe_repo);
        fs::write(pipe_repo.join(".gitignore"), "node_modules/\n*.tmp\n").unwrap();
        g(&pipe_repo, &["add", ".gitignore"]);
        g(&pipe_repo, &["commit", "-q", "-m", "ignore tmp"]);
        let pipe_sha2 = resolve_ref(&pipe_repo, "HEAD").unwrap();
        for i in 0..9_000 {
            fs::write(
                pipe_repo.join(format!("ignored-artifact-file-name-{i:05}.tmp")),
                "",
            )
            .unwrap();
        }
        assert!(
            !inspect_workspace_git(&pipe_repo, &pipe_sha2, true)
                .unwrap()
                .has_unsaved_work()
        );

        // 3. `stamp_index_stats` MUST refuse when copied index tree OID differs from `head_sha^{tree}`.
        let host = tmp.path().join("toctou-host");
        let sha1 = init_test_repo(&host);
        let info = inspect_host_repo(&host, "origin").unwrap();
        let mount = tmp.path().join("toctou-mount");
        fs::create_dir_all(&mount).unwrap();
        fs::write(host.join("hello.txt"), "mid-seed staged edit\n").unwrap();
        g(&host, &["add", "hello.txt"]);
        fs::copy(host.join("hello.txt"), mount.join("hello.txt")).unwrap();
        fs::copy(host.join(".gitignore"), mount.join(".gitignore")).unwrap();
        let idx = tmp.path().join("toctou.index");
        materialize_base_index(ctx_of(&info), &info.index_path, &mount, &sha1, &idx, true).unwrap();
        assert_eq!(fs::read_to_string(mount.join("hello.txt")).unwrap(), "v1\n");

        // 4. `setup_workspace_git` round-trips a `user.name` containing trailing `\r` via git config fallback.
        setup_workspace_git(
            &mount,
            ctx_of(&info),
            &idx,
            &sha1,
            &sha1,
            Some("feat/cr"),
            ws_cfg(&info, Some("Jane Doe\r"), Some("jane@bayou.local")),
        )
        .unwrap();
        assert_eq!(
            git_config(&mount, "user.name").unwrap().as_deref(),
            Some("Jane Doe\r")
        );
    }
}
