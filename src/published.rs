//! Works out what burning a workspace would lose: commits and tags that exist nowhere else.
//!
//! A ref does not say who made it. Git stores a fetched tag exactly like one created here, and a
//! busy monorepo delivers thousands of both. Each check below looks for proof that something came
//! from outside the workspace. Whatever has no proof counts as local work.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Result;
use crate::fast_git::{
    self, IGNORED_EXACT_REFS, IGNORED_REF_PREFIXES, is_hex_oid, is_ignored_bookkeeping_ref,
    run_git_stdout, run_git_with_input,
};
use crate::git::has_lfs_files_missing_from_host;
use crate::model::WorkExamples;

/// The host's tags when the workspace was created, stored inside its Git directory.
pub(crate) const BASE_TAGS: &str = "info/bayou-base-tags";

/// Commits here that Bayou has seen on a remote, one per line. Git's own proof does not last: the
/// next fetch replaces FETCH_HEAD, and deleting a remote branch deletes its log.
const SEEN: &str = "info/bayou-published";

type Git = fn(&Path) -> Command;

/// Ref names are bytes because Git does not require UTF-8.
pub(crate) type Refs = Vec<(Vec<u8>, String)>;

#[derive(Debug, Default)]
pub(crate) struct Unpublished {
    /// Commit IDs, newest first.
    pub commits: Vec<String>,
    /// How many of `commits` saving HEAD alone would lose.
    pub outside_head: usize,
    /// Tag names without `refs/tags/`.
    pub tags: Vec<String>,
    /// Branch tips and commits that a remote is known to have had. See `remember`.
    pub seen: Vec<String>,
}

pub(crate) struct Workspace<'a> {
    pub mount: &'a Path,
    pub base_commit: &'a str,
    pub host: Option<&'a Path>,
    pub git: Git,
}

impl Workspace<'_> {
    /// `refs` may be `None` when they cannot be read natively, for example with reftable.
    pub fn unpublished(&self, head: &str, refs: Option<Refs>) -> Result<Unpublished> {
        // A ref file we could not parse might hide work, so never take the shortcut below.
        let trusted = refs.is_some();
        let refs = match refs {
            Some(refs) => refs,
            None => list_refs(self.mount, "refs/", self.git)?,
        };
        let remotes = OnceCell::new();
        let remotes = || remotes.get_or_init(|| Remotes::read(self.mount, self.git));
        let tags = self.classify_tags(&refs, &remotes)?;

        let tracked: HashSet<&str> = refs
            .iter()
            .filter_map(|(name, oid)| Some((name.strip_prefix(b"refs/remotes/")?, oid)))
            .filter(|(name, _)| remotes().is_external_ref(name))
            .map(|(_, oid)| oid.as_str())
            .collect();
        let mut tips: HashSet<&str> = refs
            .iter()
            .filter(|(name, _)| name.starts_with(b"refs/heads/"))
            .map(|(_, oid)| oid.as_str())
            .collect();
        tips.insert(head);
        tips.remove(self.base_commit);
        let is_covered = |oid: &str| {
            oid == self.base_commit || tracked.contains(oid) || tags.published.contains(oid)
        };
        let obviously_clean = trusted
            && is_covered(head)
            && refs.iter().all(|(name, oid)| {
                is_covered(oid) || std::str::from_utf8(name).is_ok_and(is_ignored_bookkeeping_ref)
            });
        if obviously_clean {
            return Ok(Unpublished {
                tags: tags.local,
                seen: self.lasting(tips.intersection(&tracked).copied(), remotes()),
                ..Default::default()
            });
        }

        let candidates = self.local_commits(&tags.published, remotes())?;
        let mut commits = candidates.clone();
        let mut fetched = HashSet::new();
        if !commits.is_empty() {
            fetched = self.fetched_commits(remotes());
            if !fetched.is_empty() {
                commits = self.not_reachable_from(&commits, &negated(&fetched))?;
            }
        }
        let published = tips
            .into_iter()
            .chain(candidates.iter().map(String::as_str))
            .filter(|oid| tracked.contains(oid) || fetched.contains(*oid));
        let seen = self.lasting(published, remotes());
        // Last, because `seen` must not include a commit that only the host is holding on to.
        if let Some(host) = self.host {
            self.drop_commits_in_host(host, &mut commits)?;
        }
        let outside_head = if commits.is_empty() {
            0
        } else {
            self.not_reachable_from(&commits, "^HEAD\n")?.len()
        };
        Ok(Unpublished {
            commits,
            outside_head,
            tags: tags.local,
            seen,
        })
    }

    /// Name a few of the commits and tags, so a refused burn says exactly what it found.
    pub fn describe(&self, found: &Unpublished, wanted: bool) -> WorkExamples {
        const LIMIT: usize = 3;
        if !wanted {
            return WorkExamples::default();
        }
        let commits = if found.commits.is_empty() {
            Vec::new()
        } else {
            let mut args = vec!["log", "--no-walk=unsorted", "--format=%h %s"];
            args.extend(found.commits.iter().take(LIMIT).map(String::as_str));
            run_git_stdout(self.mount, &args, self.git)
                .and_then(lines)
                .unwrap_or_default()
        };
        WorkExamples {
            commits,
            tags: found.tags.iter().take(LIMIT).cloned().collect(),
        }
    }

    /// Commits on any user ref that neither the base nor a remote-tracking branch reaches.
    fn local_commits(&self, published: &HashSet<String>, remotes: &Remotes) -> Result<Vec<String>> {
        let excludes = IGNORED_EXACT_REFS
            .iter()
            .map(|name| format!("--exclude={name}"))
            .chain(
                IGNORED_REF_PREFIXES
                    .iter()
                    .map(|prefix| format!("--exclude={prefix}*")),
            )
            .collect::<Vec<_>>();
        let mut args = vec!["rev-list", "--ignore-missing", "--stdin", "HEAD"];
        args.extend(excludes.iter().map(String::as_str));
        args.extend(["--all", "--not", self.base_commit]);
        let workspaces = remotes
            .workspaces
            .iter()
            .map(|name| format!("--exclude={name}/*"))
            .collect::<Vec<_>>();
        args.extend(workspaces.iter().map(String::as_str));
        args.push("--remotes");
        let input = negated(published);
        lines(run_git_with_input(
            self.mount,
            &args,
            self.git,
            input.as_bytes(),
        )?)
    }

    /// The subset of `commits` that `exclusions` does not reach. Starting from the candidates
    /// avoids reading every ref again, which is slow with thousands of remote branches.
    fn not_reachable_from(&self, commits: &[String], exclusions: &str) -> Result<Vec<String>> {
        let input = joined(commits.iter()) + exclusions;
        let left: HashSet<String> = lines(run_git_with_input(
            self.mount,
            &[
                "rev-list",
                "--ignore-missing",
                "--stdin",
                "--not",
                self.base_commit,
            ],
            self.git,
            input.as_bytes(),
        )?)?
        .into_iter()
        .collect();
        Ok(commits
            .iter()
            .filter(|oid| left.contains(*oid))
            .cloned()
            .collect())
    }

    /// Burning loses nothing that a branch, tag or remote-tracking ref in the host still reaches.
    fn drop_commits_in_host(&self, host: &Path, commits: &mut Vec<String>) -> Result<()> {
        if commits.is_empty() {
            return Ok(());
        }
        let found = run_git_with_input(
            host,
            &["cat-file", "--batch-check=%(objectname)"],
            self.git,
            joined(commits.iter()).as_bytes(),
        )?;
        let present: Vec<String> = lines(found)?
            .into_iter()
            .filter(|line| is_hex_oid(line))
            .collect();
        if present.is_empty() || has_lfs_files_missing_from_host(self.mount, host)? {
            return Ok(());
        }
        // An object with no ref is waiting for `git gc`. Our own pins vanish with the workspace.
        let Ok(unreachable) = run_git_with_input(
            host,
            &[
                "rev-list",
                "--stdin",
                "--not",
                "--exclude=refs/bayou/*",
                "--all",
            ],
            self.git,
            joined(present.iter()).as_bytes(),
        ) else {
            // The host may hold a commit without its history. Keep counting it as local.
            return Ok(());
        };
        let unreachable: HashSet<String> = lines(unreachable)?.into_iter().collect();
        let safe: HashSet<String> = present
            .into_iter()
            .filter(|oid| !unreachable.contains(oid))
            .collect();
        commits.retain(|oid| !safe.contains(oid));
        Ok(())
    }

    /// Use Git's own record of what it fetched or pushed. This covers a branch that was rebased
    /// on the remote, a pull request head, and a pull from a URL, none of which leave a ref.
    fn fetched_commits(&self, remotes: &Remotes) -> HashSet<String> {
        let git_dir = self.mount.join(".git");
        let mut published: HashSet<String> = read_seen(self.mount).into_iter().collect();
        // Every value a remote-tracking ref ever had was on that remote at the time. One entry
        // is just the ref's current value, which `--remotes` covers. Skipping those by size
        // avoids reading thousands of logs: each entry needs two object IDs, a name and a date.
        const TWO_ENTRIES: u64 = 2 * 106;
        let logs = git_dir.join("logs/refs/remotes");
        fast_git::walk_files(&logs, &mut |path, size| {
            let external = path
                .strip_prefix(&logs)
                .is_ok_and(|name| remotes.is_external_ref(name.as_os_str().as_bytes()));
            if size >= TWO_ENTRIES && external {
                read_log(path, &mut |entry| {
                    published.insert(entry.oid.to_owned());
                });
            }
        });
        let mut keep_fetched = |entry: LogEntry<'_>| {
            if remotes.supplied(entry.message) {
                published.insert(entry.oid.to_owned());
            }
        };
        read_log(&git_dir.join("logs/HEAD"), &mut keep_fetched);
        fast_git::walk_files(&git_dir.join("logs/refs/heads"), &mut |path, _| {
            read_log(path, &mut keep_fetched);
        });
        published.extend(self.last_fetch(remotes, true));
        published
    }

    /// Commits the last fetch took from a real remote, or from anywhere else.
    fn last_fetch(&self, remotes: &Remotes, external: bool) -> HashSet<String> {
        let raw = fs::read(self.mount.join(".git/FETCH_HEAD")).unwrap_or_default();
        String::from_utf8_lossy(&raw)
            .lines()
            .filter_map(parse_fetch_head)
            .filter(|(_, source)| remotes.contains(source) == external)
            .map(|(oid, _)| oid.to_owned())
            .collect()
    }

    /// The published commits that are safe to `remember`. A remote's address can change after a
    /// fetch, so its branch may still hold commits that came from a workspace.
    fn lasting<'o>(
        &self,
        published: impl Iterator<Item = &'o str>,
        remotes: &Remotes,
    ) -> Vec<String> {
        let mut published = published.peekable();
        if published.peek().is_none() {
            return Vec::new();
        }
        let doubtful = self.last_fetch(remotes, false);
        published
            .filter(|oid| !doubtful.contains(*oid))
            .map(str::to_owned)
            .collect()
    }

    fn classify_tags<'r>(&self, refs: &Refs, remotes: &impl Fn() -> &'r Remotes) -> Result<Tags> {
        let mut result = Tags::default();
        let mut tags = refs
            .iter()
            .filter(|(name, _)| name.starts_with(b"refs/tags/"))
            .peekable();
        if tags.peek().is_none() {
            return Ok(result);
        }
        let git_dir = self.mount.join(".git");
        let base: HashMap<_, _> = base_tags(&git_dir, self.git)?.into_iter().collect();
        let mut unproven = Vec::new();
        for (name, oid) in tags {
            if let Some(original) = base.get(name) {
                // Even if the tag moved since, its original history is still in the host.
                result.published.insert(original.clone());
                if oid == original {
                    continue;
                }
            }
            if fetched_tag(&git_dir, name, oid, remotes) {
                result.published.insert(oid.clone());
            } else {
                unproven.push((name, oid));
            }
        }
        if unproven.is_empty() {
            return Ok(result);
        }
        let host: HashMap<_, _> = match self.host {
            Some(host) => list_refs(host, "refs/tags/", self.git)?
                .into_iter()
                .collect(),
            None => HashMap::new(),
        };
        let in_host = |name: &Vec<u8>, oid: &String| host.get(name) == Some(oid);
        // Without its LFS files the host has the tag, but not everything its commits need.
        let host_is_complete = match self.host {
            Some(host) if unproven.iter().any(|(name, oid)| in_host(name, oid)) => {
                !has_lfs_files_missing_from_host(self.mount, host)?
            }
            _ => true,
        };
        for (name, oid) in unproven {
            if in_host(name, oid) {
                if host_is_complete {
                    result.published.insert(oid.clone());
                }
            } else {
                let short = name.strip_prefix(b"refs/tags/").unwrap_or(name);
                result.local.push(String::from_utf8_lossy(short).into());
            }
        }
        result.local.sort_unstable();
        Ok(result)
    }
}

fn read_seen(mount: &Path) -> Vec<String> {
    fs::read_to_string(mount.join(".git").join(SEEN))
        .unwrap_or_default()
        .lines()
        .filter(|line| is_hex_oid(line))
        .map(str::to_owned)
        .collect()
}

/// Note a finished push, unless it went to another workspace.
pub(crate) fn remember_push(mount: &Path, remote: &str, oid: &str, git: Git) {
    if Remotes::read(mount, git).names.contains(remote) {
        remember(mount, &[oid.to_owned()]);
    }
}

/// Keep proof of publication before Git loses it. This is best effort: without it, burn only asks
/// about work that was already published.
pub(crate) fn remember(mount: &Path, seen: &[String]) {
    if seen.is_empty() {
        return;
    }
    let known: HashSet<String> = read_seen(mount).into_iter().collect();
    let new = joined(seen.iter().filter(|oid| !known.contains(*oid)));
    if !new.is_empty() {
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(mount.join(".git").join(SEEN))
            .and_then(|mut file| file.write_all(new.as_bytes()));
    }
}

#[derive(Default)]
struct Tags {
    local: Vec<String>,
    /// Object IDs whose whole history is known to exist outside the workspace.
    published: HashSet<String>,
}

/// Compare the exact object as well as the name: editing an annotation is still local work even
/// though the tag points to the same commit.
fn fetched_tag<'r>(
    git_dir: &Path,
    name: &[u8],
    oid: &str,
    remotes: &impl Fn() -> &'r Remotes,
) -> bool {
    let path = git_dir.join("logs").join(OsStr::from_bytes(name));
    let Ok(raw) = fs::read(path) else {
        return false;
    };
    let text = String::from_utf8_lossy(&raw);
    text.lines()
        .last()
        .and_then(LogEntry::parse)
        .is_some_and(|entry| entry.oid == oid && remotes().supplied(entry.message))
}

struct LogEntry<'a> {
    /// The value the ref moved to.
    oid: &'a str,
    message: &'a str,
}

impl<'a> LogEntry<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let (header, message) = line.split_once('\t')?;
        let oid = header.split(' ').nth(1).filter(|oid| is_hex_oid(oid))?;
        (!oid.bytes().all(|b| b == b'0')).then_some(Self { oid, message })
    }
}

/// Read one reflog. A missing log means there is no proof.
fn read_log(path: &Path, visit: &mut impl FnMut(LogEntry<'_>)) {
    if let Ok(raw) = fs::read(path) {
        String::from_utf8_lossy(&raw)
            .lines()
            .filter_map(LogEntry::parse)
            .for_each(visit);
    }
}

#[derive(Default)]
struct Remotes {
    names: HashSet<String>,
    urls: HashSet<String>,
    /// Remotes that lead to this or another workspace, which can be burned, so they prove nothing.
    workspaces: Vec<String>,
}

impl Remotes {
    fn read(mount: &Path, git: Git) -> Self {
        let mut remotes = Self::default();
        let args = [
            "config",
            "--null",
            "--get-regexp",
            r"^remote\..*\.(url|pushurl)$",
        ];
        // No configured remote exits nonzero, which leaves nothing to trust by name.
        let out = run_git_stdout(mount, &args, git).unwrap_or_default();
        for entry in String::from_utf8_lossy(&out).split_terminator('\0') {
            if let Some((key, url)) = entry.split_once('\n')
                && let Some((name, _)) = key
                    .strip_prefix("remote.")
                    .and_then(|key| key.rsplit_once('.'))
            {
                if is_outside_workspaces(mount, url) {
                    remotes.names.insert(name.into());
                    remotes.urls.insert(trimmed_url(url).into());
                } else {
                    remotes.workspaces.push(name.into());
                }
            }
        }
        // One bad address is enough to distrust a remote that also has a good one.
        for name in &remotes.workspaces {
            remotes.names.remove(name);
        }
        remotes
    }

    /// Whether a repository argument is a real remote. Git also fetches from `.` and from other
    /// directories, and those commits may exist only in a workspace.
    fn contains(&self, source: &str) -> bool {
        self.names.contains(source)
            || self.urls.contains(trimmed_url(source))
            || is_network_url(source)
    }

    /// `name` is a remote-tracking ref without `refs/remotes/`.
    fn is_external_ref(&self, name: &[u8]) -> bool {
        !self.workspaces.iter().any(|remote| {
            name.strip_prefix(remote.as_bytes())
                .is_some_and(|rest| rest.starts_with(b"/"))
        })
    }

    /// Recognise the reflog messages Git writes when a ref moves to exactly what a remote sent.
    fn supplied(&self, message: &str) -> bool {
        // Split at the first colon: a replayed commit's subject comes last and can say anything.
        let Some((action, outcome)) = message.split_once(": ") else {
            return false;
        };
        // `pull --rebase` marks each step, and only the first lands on what the remote sent.
        if action.ends_with(')') && !action.ends_with(" (start)") {
            return false;
        }
        let mut words = action.split(' ');
        let pulled = match words.next() {
            Some("pull") => true,
            Some("fetch") => false,
            _ => return false,
        };
        let stored = matches!(
            outcome,
            "storing ref"
                | "storing head"
                | "storing tag"
                | "updating tag"
                | "fast-forward"
                | "forced-update"
        );
        // A merge or a rebased pick creates a new commit, so only these two prove anything.
        let landed = pulled
            && (outcome == "Fast-forward"
                || action.ends_with(" (start)") && outcome.starts_with("checkout "));
        if !stored && !landed {
            return false;
        }
        match words.find(|word| !word.starts_with('-') && *word != "(start)") {
            Some(source) => self.contains(source),
            // Git used the default remote. A local upstream (`.`) can fast-forward HEAD that way
            // but never stores refs. The log does not say which remote, so all must be external.
            None => stored && self.workspaces.is_empty(),
        }
    }
}

/// The commit and source in `<oid> TAB [not-for-merge] TAB [branch 'main' of ]<url>`.
fn parse_fetch_head(line: &str) -> Option<(&str, &str)> {
    let mut fields = line.splitn(3, '\t');
    let oid = fields.next().filter(|oid| is_hex_oid(oid))?;
    let description = fields.nth(1)?;
    let source = description
        .rsplit_once(" of ")
        .map_or(description, |(_, url)| url);
    Some((oid, source))
}

/// Git drops a trailing slash and `.git` when it writes FETCH_HEAD.
fn trimmed_url(url: &str) -> &str {
    let url = url.trim_end_matches('/');
    url.strip_suffix(".git").unwrap_or(url)
}

/// A remote can be a plain directory. Only trust a repository that is there now and is not inside
/// a Bayou workspace. An ejected workspace leaves an empty folder behind.
fn is_outside_workspaces(mount: &Path, url: &str) -> bool {
    if is_network_url(url) {
        return true;
    }
    let path = url.strip_prefix("file://").unwrap_or(url);
    // Git also accepts the path without its `.git` suffix.
    let found = fs::canonicalize(mount.join(path))
        .or_else(|_| fs::canonicalize(mount.join(format!("{path}.git"))));
    let git_dir = found.ok().and_then(|repo| find_git_dir(&repo));
    let (Ok(mount), Some(git_dir)) = (fs::canonicalize(mount), git_dir) else {
        return false;
    };
    !git_dir
        .ancestors()
        .any(|dir| dir == mount || dir.join(".git").join(BASE_TAGS).exists())
}

/// Where a repository keeps its objects. A linked worktree has a `.git` file that points there.
fn find_git_dir(repo: &Path) -> Option<PathBuf> {
    let dot_git = repo.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if let Ok(link) = fs::read_to_string(&dot_git) {
        repo.join(link.strip_prefix("gitdir: ")?.trim_end())
    } else {
        repo.to_owned()
    };
    let git_dir = fs::canonicalize(git_dir).ok()?;
    git_dir.join("HEAD").is_file().then_some(git_dir)
}

fn is_network_url(source: &str) -> bool {
    if let Some((scheme, _)) = source.split_once("://") {
        return !scheme.eq_ignore_ascii_case("file");
    }
    // `git@host:path`, but not a helper such as `ext::command` or a path containing a colon.
    source.split_once(':').is_some_and(|(host, path)| {
        !host.is_empty() && !host.contains('/') && !path.starts_with(':')
    })
}

const REF_FORMAT: &str = "--format=%(objectname) %(refname)";

fn list_refs(repo: &Path, prefix: &str, git: Git) -> Result<Refs> {
    let out = run_git_stdout(repo, &["for-each-ref", REF_FORMAT, prefix], git)?;
    Ok(parse_refs(&out))
}

/// The contents of `BASE_TAGS`.
pub(crate) fn read_tags(repo: &Path, git: Git) -> Result<Vec<u8>> {
    run_git_stdout(repo, &["for-each-ref", REF_FORMAT, "refs/tags/"], git)
}

fn parse_refs(bytes: &[u8]) -> Refs {
    bytes
        .split(|&b| b == b'\n')
        .filter_map(|line| {
            let mut fields = line.splitn(2, |&b| b == b' ');
            let oid = std::str::from_utf8(fields.next()?).ok()?;
            let name = fields.next()?;
            is_hex_oid(oid).then(|| (name.to_vec(), oid.to_owned()))
        })
        .collect()
}

fn base_tags(git_dir: &Path, git: Git) -> Result<Refs> {
    match fs::read(git_dir.join(BASE_TAGS)) {
        Ok(raw) => return Ok(parse_refs(&raw)),
        Err(err) if err.kind() == io::ErrorKind::NotADirectory => return Ok(Refs::new()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    // Older workspaces have just the absolute host objects path written at creation.
    // With no identifiable host, treat every tag as local.
    if let Ok(raw) = fs::read(git_dir.join("objects/info/alternates")) {
        let path = Path::new(OsStr::from_bytes(raw.strip_suffix(b"\n").unwrap_or(&raw)));
        if path.is_absolute()
            && path.ends_with("objects")
            && let Some(host) = path.parent()
            && host != git_dir
            && host.join("HEAD").is_file()
        {
            return list_refs(host, "refs/tags/", git);
        }
    }
    Ok(Refs::new())
}

/// Thousands of object IDs can exceed ARG_MAX, so they always travel over stdin.
fn joined<'a>(oids: impl Iterator<Item = &'a String>) -> String {
    oids.flat_map(|oid| [oid.as_str(), "\n"]).collect()
}

fn negated(oids: &HashSet<String>) -> String {
    oids.iter()
        .flat_map(|oid| ["^", oid.as_str(), "\n"])
        .collect()
}

fn lines(stdout: Vec<u8>) -> Result<Vec<String>> {
    Ok(String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::to_owned)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_messages_naming_a_real_remote_prove_publication() {
        let mut remotes = Remotes {
            names: HashSet::from(["origin".to_owned()]),
            urls: HashSet::from(["/srv/mono".to_owned()]),
            workspaces: Vec::new(),
        };
        for published in [
            "fetch --tags origin: storing tag",
            "fetch -q origin refs/pull/7/head:pr-7: storing ref",
            "fetch: storing tag",
            "pull --ff-only origin main: Fast-forward",
            "pull --rebase origin main (start): checkout 49dce1e",
            "pull https://example.invalid/mono.git main: Fast-forward",
            "pull git@example.invalid:team/mono.git main: Fast-forward",
            "pull -q /srv/mono.git main: Fast-forward",
        ] {
            assert!(remotes.supplied(published), "{published}");
        }
        for local in [
            "commit: fetch origin: storing ref",
            "tag: tagging 509f925 (b)",
            "fetch . main:side: fast-forward",
            "fetch ../other-workspace main:side: storing ref",
            "fetch other-workspace main:side: storing ref",
            "fetch file:///tmp/other-workspace main:side: storing ref",
            "fetch ext::command main:side: storing ref",
            // A branch tracking another local branch fast-forwards with no remote involved.
            "pull: Fast-forward",
            "pull . topic: Fast-forward",
            "pull origin main: Merge made by the 'ort' strategy.",
            "pull --rebase origin main (pick): mine",
            "pull --rebase origin main (pick): fast-forward",
            "pull --rebase origin main (pick): fix: fast-forward",
            "pull --rebase origin main (finish): returning to refs/heads/main",
            "",
        ] {
            assert!(!remotes.supplied(local), "{local}");
        }

        let oid = "a".repeat(40);
        let fetched = |source: &str| {
            let line = format!("{oid}\t\t{source}");
            let (found, source) = parse_fetch_head(&line).unwrap();
            found == oid && remotes.contains(source)
        };
        assert!(fetched("branch 'main' of /srv/mono"));
        assert!(fetched(
            "'refs/pull/7/head' of https://example.invalid/mono"
        ));
        assert!(!fetched("branch 'topic' of ."));
        assert!(!fetched("branch 'topic' of ../other-workspace"));

        // Without a name in the message, the source could be the remote that is a workspace.
        remotes.workspaces.push("other".into());
        assert!(!remotes.supplied("fetch: storing tag"));
        assert!(remotes.supplied("fetch origin: storing tag"));
        assert!(!remotes.is_external_ref(b"other/feat/x"));
        assert!(remotes.is_external_ref(b"others/main"));
    }
}
