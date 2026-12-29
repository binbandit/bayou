#![cfg(target_os = "macos")]
#![allow(
    clippy::disallowed_methods,
    reason = "tests stop the programs they start"
)]

use std::fs;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

// DiskImages operations can intermittently fail while other tests create/attach images.
static DISK_IMAGES: Mutex<()> = Mutex::new(());

use serde_json::Value;
use tempfile::TempDir;

struct E2eHarness {
    _tmp: TempDir,
    _disk_images: MutexGuard<'static, ()>,
    bayou_home: PathBuf,
    bayou_config: PathBuf,
    host_repo: PathBuf,
    origin_bare: PathBuf,
}

impl E2eHarness {
    fn new() -> Self {
        let disk_images = DISK_IMAGES.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().expect("tempdir");
        let bayou_home = tmp.path().join("bayou-home");
        let bayou_config = tmp.path().join("config.toml");
        let origin_bare = tmp.path().join("origin.git");
        let host_repo = tmp.path().join("monorepo");

        fs::create_dir_all(&origin_bare).unwrap();
        fs::create_dir_all(host_repo.join("packages/billing")).unwrap();
        fs::create_dir_all(host_repo.join("node_modules/dep-a")).unwrap();

        git(&origin_bare, &["init", "--bare", "-b", "main"]);
        git(&host_repo, &["init", "-b", "main"]);
        git(&host_repo, &["config", "user.name", "Bayou Test"]);
        git(&host_repo, &["config", "user.email", "test@bayou.local"]);

        fs::write(host_repo.join(".gitignore"), "node_modules/\n").unwrap();
        fs::write(
            host_repo.join("packages/billing/index.ts"),
            "export const version = 1;\n",
        )
        .unwrap();
        fs::write(
            host_repo.join("node_modules/dep-a/index.js"),
            "module.exports = 'warm';\n",
        )
        .unwrap();

        git(&host_repo, &["add", "."]);
        git(&host_repo, &["commit", "-q", "-m", "initial commit"]);
        git(
            &host_repo,
            &["remote", "add", "origin", origin_bare.to_str().unwrap()],
        );
        git(&host_repo, &["push", "-q", "-u", "origin", "main"]);

        fs::write(
            &bayou_config,
            r#"
[defaults]
image_size = "2g"
max_sync_depth = 2
spare_workspaces = 0
port_base = 4100
port_stride = 10

[defaults.env]
APP_PORT = "{{port}}"
APP_DB = "bayou_slot_{{slot}}"
"#,
        )
        .unwrap();

        Self {
            _tmp: tmp,
            _disk_images: disk_images,
            bayou_home,
            bayou_config,
            host_repo,
            origin_bare,
        }
    }

    fn bayou_cmd(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_bayou"));
        cmd.args(args)
            .current_dir(cwd)
            .env("BAYOU_HOME", &self.bayou_home)
            .env("BAYOU_CONFIG", &self.bayou_config)
            .env("BAYOU_TEST_BIN", env!("CARGO_BIN_EXE_bayou"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        cmd
    }

    fn bayou(&self, cwd: &Path, args: &[&str]) -> Output {
        self.bayou_cmd(cwd, args).output().expect("spawn bayou")
    }

    fn bayou_ok(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.bayou(cwd, args);
        assert!(
            out.status.success(),
            "bayou {:?} failed ({:?}):\nSTDOUT: {}\nSTDERR: {}",
            args,
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn bayou_json(&self, cwd: &Path, args: &[&str]) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        serde_json::from_str(&self.bayou_ok(cwd, &full)).expect("valid JSON on stdout")
    }

    fn bayou_err_json(&self, cwd: &Path, args: &[&str], expected_code: i32) -> Value {
        let mut full = vec!["--json"];
        full.extend_from_slice(args);
        let out = self.bayou(cwd, &full);
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "bayou {args:?}: {out:?}"
        );
        serde_json::from_slice(&out.stdout).expect("valid JSON error on stdout")
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.bayou_home.join("state.json")).unwrap()).unwrap()
    }

    fn shadow_of(&self, name: &str) -> String {
        let ws = &self.state()["workspaces"][format!("monorepo/{name}")];
        ws["shadow_path"].as_str().unwrap().to_owned()
    }

    /// Wait for the background refill to have one spare ready, and return its mount point.
    fn spare(&self) -> PathBuf {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let spare = self.state()["repos"]["monorepo"]["spares"][0].clone();
            if spare["ready"] == true {
                return spare["mount_point"].as_str().unwrap().into();
            }
            assert!(Instant::now() < deadline, "no spare became ready");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn new_ws(&self, name: &str) -> PathBuf {
        PathBuf::from(self.bayou_ok(&self.host_repo, &["new", name]))
    }

    fn run_shell(&self, shell: &str, script: &str) -> Output {
        let startup = self._tmp.path().join("startup");
        fs::create_dir_all(&startup).unwrap();
        let mut cmd = self.bayou_cmd(&self.host_repo, &["run", "shell-burn", "--", shell, "-i"]);
        cmd.env("HOME", self._tmp.path())
            .env("ZDOTDIR", &startup)
            .env("XDG_CONFIG_HOME", &startup)
            .env("EXPECTED_ZDOTDIR", &startup)
            .env("TERM", "dumb")
            // A locally built bayou need not be installed on PATH.
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("EXPECTED_HOST", fs::canonicalize(&self.host_repo).unwrap());
        Self::with_stdin(cmd, script)
    }

    fn bayou_with_stdin(&self, cwd: &Path, args: &[&str], stdin_data: &str) -> Output {
        Self::with_stdin(self.bayou_cmd(cwd, args), stdin_data)
    }

    fn with_stdin(mut cmd: Command, stdin_data: &str) -> Output {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn bayou");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(stdin_data.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

fn diskutil(args: &[&std::ffi::OsStr]) {
    let out = Command::new("/usr/sbin/diskutil")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "diskutil {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

impl Drop for E2eHarness {
    fn drop(&mut self) {
        let _ = self.bayou(&self.host_repo, &["burn", "--all-repos", "--force"]);
        let _ = self.bayou(&self.host_repo, &["repos", "remove", "monorepo", "--force"]);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("spawn git");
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
    git(dir, &["add", "--", rel]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn pull_and_fetch_tags_preserve_only_unpublished_work() {
    let h = E2eHarness::new();
    git(
        &h.host_repo,
        &["remote", "add", "upstream", "../origin.git"],
    );
    h.bayou_ok(&h.host_repo, &["init"]);
    let ws = h.new_ws("topic");

    commit_file(&h.host_repo, "new.txt", "upstream\n", "upstream");
    git(&h.host_repo, &["tag", "latest"]);
    git(&h.host_repo, &["checkout", "--detach"]);
    git(&h.host_repo, &["commit", "--allow-empty", "-m", "tag only"]);
    git(&h.host_repo, &["tag", "-a", "release", "-m", "published"]);
    git(&h.host_repo, &["checkout", "main"]);
    git(&h.host_repo, &["push", "origin", "main", "--tags"]);

    git(&ws, &["pull", "--ff-only", "upstream", "main"]);
    git(&ws, &["fetch", "upstream"]);
    assert_eq!(git(&ws, &["tag", "-l"]), "");
    assert_eq!(
        fs::read_to_string(ws.join("new.txt")).unwrap(),
        "upstream\n"
    );
    git(&ws, &["fetch", "--tags", "upstream"]);
    assert_eq!(git(&ws, &["tag", "-l"]), "latest\nrelease");
    git(&ws, &["pack-refs", "--all"]);

    let status = || h.bayou_json(&h.host_repo, &["ls"])[0]["git_status"].clone();
    let clean = status();
    assert_eq!(clean["local_tags"], 0);
    assert_eq!(clean["commits_ahead_of_base"], 0);
    assert_eq!(clean["commits_outside_head"], 0);

    // Same name and commit, different annotation. The loose ref overrides the packed one.
    git(&ws, &["tag", "-fa", "release", "-m", "local", "release^{}"]);
    assert_eq!(status()["local_tags"], 1);
    h.bayou_err_json(&h.host_repo, &["burn", "topic"], 3);
    h.bayou_err_json(&h.host_repo, &["burn", "topic", "--save", "saved"], 3);
    git(&ws, &["tag", "-d", "release"]);

    commit_file(&ws, "own.txt", "work\n", "local");
    assert_eq!(status()["commits_ahead_of_base"], 1);
    h.bayou_err_json(&h.host_repo, &["burn", "topic"], 3);
    h.bayou_ok(&h.host_repo, &["push", "topic"]);
    h.bayou_ok(&h.host_repo, &["burn", "topic"]);
}

/// A workspace in a busy monorepo ends up holding commits and tags from many directions. Burn must
/// let go of whatever other people published, however it arrived, and still keep the user's work.
#[test]
fn only_work_made_in_the_workspace_blocks_burn() {
    let h = E2eHarness::new();
    // Deletes the tracking branch that proves a push once the remote branch is gone.
    git(&h.host_repo, &["config", "fetch.prune", "true"]);
    h.bayou_ok(&h.host_repo, &["init"]);
    let mate = h.origin_bare.with_file_name("teammate");
    git(
        &h.origin_bare,
        &["clone", "-q", ".", mate.to_str().unwrap()],
    );
    git(&mate, &["config", "user.name", "Teammate"]);
    git(&mate, &["config", "user.email", "mate@bayou.local"]);
    let burns = |ws: &Path| h.bayou_ok(&h.host_repo, &["burn", ws.to_str().unwrap()]);
    let refuses = |ws: &Path, work: &str| {
        let refused = h.bayou_err_json(&h.host_repo, &["burn", ws.to_str().unwrap()], 3);
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(work), "{message}");
    };

    // Pushed, squash-merged by a teammate, then the remote branch was deleted.
    let merged = h.new_ws("merged");
    commit_file(&merged, "merged.txt", "mine\n", "my feature");
    git(&merged, &["push", "-q", "origin", "HEAD"]);
    git(&mate, &["fetch", "-q"]);
    git(&mate, &["merge", "-q", "--squash", "origin/merged"]);
    git(&mate, &["commit", "-q", "-m", "squashed"]);
    git(&mate, &["push", "-q", "origin", "main", ":merged"]);
    git(&merged, &["fetch", "-q"]);
    burns(&merged);

    // The branch was rebased on the remote, then pulled into the workspace.
    let rebased = h.new_ws("rebased");
    let joined = h.new_ws("joined");
    let ahead = h.new_ws("ahead");
    for ws in [&rebased, &joined, &ahead] {
        let branch = git(ws, &["symbolic-ref", "--short", "HEAD"]);
        commit_file(ws, &format!("{branch}.txt"), "one\n", "pushed");
        git(ws, &["push", "-q", "-u", "origin", "HEAD"]);
        git(&mate, &["fetch", "-q"]);
        git(&mate, &["checkout", "-q", &branch]);
        git(&mate, &["rebase", "-q", "main"]);
        git(&mate, &["push", "-q", "--force", "origin", &branch]);
    }
    git(&rebased, &["pull", "-q", "--rebase"]);
    burns(&rebased);
    git(&joined, &["pull", "-q", "--no-rebase", "--no-edit"]);
    refuses(&joined, "1 unpushed commit");
    refuses(&joined, "Merge branch 'joined'");
    commit_file(&ahead, "extra.txt", "two\n", "not pushed yet");
    git(&ahead, &["pull", "-q", "--rebase"]);
    refuses(&ahead, "1 unpushed commit");
    refuses(&ahead, "not pushed yet");

    // Someone else's pull request, which no branch or tag names, and release tags the host lacks.
    let review = h.new_ws("review");
    git(&mate, &["checkout", "-q", "--detach", "main"]);
    commit_file(&mate, "pr.txt", "pr\n", "someone's pull request");
    git(&mate, &["push", "-q", "origin", "HEAD:refs/pull/7/head"]);
    git(&mate, &["tag", "-a", "v2", "-m", "release", "main"]);
    git(&mate, &["push", "-q", "origin", "v2"]);
    git(&review, &["fetch", "-q", "--tags", "origin"]);
    git(&review, &["fetch", "-q", "origin", "refs/pull/7/head"]);
    git(&review, &["checkout", "-q", "-b", "pr-7", "FETCH_HEAD"]);
    git(&review, &["tag", "mine"]);
    refuses(&review, "1 local tag: mine");
    git(&review, &["tag", "-d", "mine"]);
    // The next fetch overwrites Git's only record of where the pull request came from.
    h.bayou_ok(&h.host_repo, &["ls"]);
    git(&review, &["fetch", "-q", "--tags", "origin"]);
    burns(&review);

    // Pushed, then cleaned up on the remote from here. Git drops the tracking ref and its log.
    let cleaned = h.new_ws("cleaned");
    commit_file(&cleaned, "cleaned.txt", "mine\n", "pushed and cleaned up");
    h.bayou_ok(&cleaned, &["push"]);
    git(&cleaned, &["push", "-q", "origin", "--delete", "cleaned"]);
    burns(&cleaned);

    // Copying commits out of another workspace does not publish them.
    let copy = h.new_ws("copy");
    git(&copy, &["fetch", "-q", ahead.to_str().unwrap(), "HEAD"]);
    git(&copy, &["checkout", "-q", "-b", "copied", "FETCH_HEAD"]);
    refuses(&copy, "not pushed yet");
    git(&copy, &["remote", "add", "other", ahead.to_str().unwrap()]);
    git(&copy, &["fetch", "-q", "other"]);
    refuses(&copy, "not pushed yet");
    // Nor does changing the remote's address afterwards, once that remote is gone.
    git(
        &copy,
        &[
            "remote",
            "set-url",
            "other",
            h.origin_bare.to_str().unwrap(),
        ],
    );
    h.bayou_ok(&h.host_repo, &["ls"]);
    git(&copy, &["remote", "remove", "other"]);
    git(&copy, &["fetch", "-q", "origin"]);
    refuses(&copy, "not pushed yet");

    // A linked worktree of an ordinary repository is as good a remote as its main checkout.
    let nearby = h.new_ws("nearby");
    let linked = mate.with_file_name("linked");
    git(
        &mate,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "linked",
            linked.to_str().unwrap(),
        ],
    );
    commit_file(&linked, "linked.txt", "mate\n", "from a linked worktree");
    git(
        &nearby,
        &["remote", "add", "mate", linked.to_str().unwrap()],
    );
    git(&nearby, &["fetch", "-q", "mate"]);
    git(&nearby, &["checkout", "-q", "-b", "theirs", "mate/linked"]);
    burns(&nearby);
}

/// Each of these once looked published although the workspace held the only copy.
#[test]
fn burn_is_not_fooled_by_evidence_that_only_looks_external() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    let refuses = |ws: &Path, work: &str| {
        let refused = h.bayou_err_json(&h.host_repo, &["burn", ws.to_str().unwrap()], 3);
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(work), "{message}");
    };
    let titled = h.new_ws("titled");
    let looped = h.new_ws("looped");
    let sideways = h.new_ws("sideways");
    let pointer = h.new_ws("pointer");

    // `git pull --rebase` logs the subject of every commit it replays.
    commit_file(&titled, "titled.txt", "mine\n", "fix: fast-forward");
    commit_file(&h.host_repo, "newer.txt", "new\n", "upstream moved");
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    git(&titled, &["pull", "-q", "--rebase", "origin", "main"]);
    refuses(&titled, "fix: fast-forward");

    // A remote that leads back to the workspace is not another copy.
    commit_file(&looped, "looped.txt", "mine\n", "only copy");
    git(&looped, &["remote", "add", "self", "."]);
    git(&looped, &["fetch", "-q", "self", "HEAD"]);
    refuses(&looped, "only copy");
    git(&looped, &["fetch", "-q", "self"]);
    refuses(&looped, "only copy");
    // Its folder is still there after an eject, but nothing is in it.
    git(
        &looped,
        &["remote", "set-url", "self", looped.to_str().unwrap()],
    );
    diskutil(&["eject".as_ref(), looped.as_os_str()]);
    refuses(&looped, "only copy");

    // Pushing to another workspace is not publishing, even from Bayou.
    commit_file(&sideways, "sideways.txt", "mine\n", "pushed sideways");
    git(
        &sideways,
        &["remote", "set-url", "origin", titled.to_str().unwrap()],
    );
    h.bayou_ok(&sideways, &["push"]);
    refuses(&sideways, "pushed sideways");

    // Copying a commit into the host brings its Git LFS pointer but not the file itself.
    commit_file(&pointer, "asset.bin", "lfs pointer\n", "large asset");
    let payload = "lfs/objects/ab/cd/abcd";
    fs::create_dir_all(pointer.join(".git/lfs/objects/ab/cd")).unwrap();
    fs::write(pointer.join(".git").join(payload), "the real file").unwrap();
    git(
        &h.host_repo,
        &["fetch", "-q", pointer.to_str().unwrap(), "HEAD:copied"],
    );
    refuses(&pointer, "large asset");
    fs::create_dir_all(h.host_repo.join(".git/lfs/objects/ab/cd")).unwrap();
    fs::copy(
        pointer.join(".git").join(payload),
        h.host_repo.join(".git").join(payload),
    )
    .unwrap();
    h.bayou_ok(&h.host_repo, &["burn", "pointer"]);
}

fn attached(path: &str) -> bool {
    let info = Command::new("/usr/bin/hdiutil")
        .arg("info")
        .output()
        .unwrap();
    assert!(info.status.success(), "{info:?}");
    String::from_utf8_lossy(&info.stdout).contains(path)
}

fn assert_ejected(shadow: &str) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while attached(shadow) {
        assert!(Instant::now() < deadline, "{shadow} is still attached");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn gits_file_monitor_and_open_files_do_not_leave_a_volume_behind() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);

    // Git keeps this process running inside the workspace, but it is nobody's work.
    let ws = h.new_ws("monitored");
    let shadow = h.shadow_of("monitored");
    git(&ws, &["-c", "core.fsmonitor=true", "status"]);
    let program = Program::in_folder(&ws);
    h.bayou_err_json(&h.host_repo, &["burn", "monitored", "--force"], 6);
    // Fails if the refused burn stopped it.
    git(&ws, &["fsmonitor--daemon", "status"]);
    drop(program);
    assert!(attached(&shadow));
    h.bayou_ok(&h.host_repo, &["burn", "monitored"]);
    assert_ejected(&shadow);

    // The volume of a workspace burned by force is ejected as well.
    let ws = h.new_ws("unsaved");
    let shadow = h.shadow_of("unsaved");
    fs::write(ws.join("note.txt"), "unsaved").unwrap();
    h.bayou_ok(&h.host_repo, &["burn", "unsaved", "--force"]);
    assert!(!ws.exists());
    assert_ejected(&shadow);
}

/// A program that keeps `folder` in use until it is dropped.
struct Program(std::process::Child);

impl Program {
    fn in_folder(folder: &Path) -> Self {
        let mut sleep = Command::new("/bin/sleep");
        Self(sleep.arg("120").current_dir(folder).spawn().unwrap())
    }

    fn assert_untouched(&mut self, after: &str) {
        let exited = self.0.try_wait().unwrap();
        assert!(exited.is_none(), "stopped by `bayou {after}`: {exited:?}");
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn no_command_stops_a_program_that_uses_a_workspace() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    let ws = h.new_ws("used");
    fs::write(ws.join("note.txt"), "unsaved").unwrap();
    let mut program = Program::in_folder(&ws);
    let using = format!("in use by sleep (pid {})", program.0.id());

    for args in [
        &["burn", "used", "--force"][..],
        &["burn", "used"],
        &["burn", "used", "--save", "saved", "--force"],
        &["fork", "used", "--name", "copy"],
        &["repos", "remove", "monorepo", "--force"],
    ] {
        let error = h.bayou_err_json(&h.host_repo, args, 6);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(&using), "{args:?}: {message}");
        assert!(message.contains("monorepo/used"), "{args:?}: {message}");
        program.assert_untouched(&args.join(" "));
    }
    h.bayou_ok(&h.host_repo, &["gc", "--prune-unmounted"]);
    let all = h.bayou(&h.host_repo, &["burn", "--all", "--force"]);
    assert_eq!(all.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&all.stderr).contains(&using));
    program.assert_untouched("burn --all --force");
    assert_eq!(fs::read(ws.join("note.txt")).unwrap(), b"unsaved");

    // A part of macOS doesn't count, because it lets go when macOS asks. This one won't, so macOS is
    // what refuses here, after Bayou has tried.
    drop(program);
    let idle = h.new_ws("idle");
    let mut system_tool = Command::new("/usr/libexec/PlistBuddy");
    system_tool.arg(h._tmp.path().join("none.plist"));
    system_tool.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut program = Program(system_tool.current_dir(&ws).spawn().unwrap());
    let using = format!("in use by PID {} (/usr/libexec/PlistBuddy)", program.0.id());
    for args in [
        &["burn", "used", "--force"][..],
        &["burn", "used", "--save", "saved", "--force"],
        &["fork", "used", "--name", "copy"],
        &["repos", "remove", "monorepo", "--force"],
    ] {
        let error = h.bayou_err_json(&h.host_repo, args, 6);
        let message = error["error"]["message"].as_str().unwrap();
        assert!(message.contains(&using), "{args:?}: {message}");
        assert!(message.contains("monorepo/used"), "{args:?}: {message}");
        program.assert_untouched(&args.join(" "));
        assert_eq!(fs::read(ws.join("note.txt")).unwrap(), b"unsaved");
        assert!(idle.join("packages/billing/index.ts").exists(), "{args:?}");
    }

    // `run` keeps a workspace that its command left something running in.
    let run = h.bayou(
        &h.host_repo,
        &["run", "left", "--force", "--", "/bin/sh", "-c", "sleep 3 &"],
    );
    let kept = String::from_utf8_lossy(&run.stderr);
    assert!(
        run.status.success() && kept.contains("in use by sleep"),
        "{kept}"
    );

    // Bayou's own tools don't count, even if it was started inside the workspace.
    drop(program);
    let from_inside = h.bayou_err_json(&ws, &["burn"], 3);
    assert_eq!(from_inside["error"]["kind"], "dirty_workspace");
    fs::remove_file(ws.join("note.txt")).unwrap();
    h.bayou_ok(&ws, &["burn"]);
    assert!(!ws.exists());
}

/// The volume can disappear at any time, and macOS then gives its disk number to the next one.
#[test]
fn burning_a_workspace_whose_volume_is_gone_touches_nothing_else() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    let device_of = |name: &str| {
        let ws = &h.state()["workspaces"][format!("monorepo/{name}")];
        ws["device"].as_str().unwrap().to_owned()
    };
    let gone = h.new_ws("gone");
    let device = device_of("gone");
    // Uses the main disk, like everything else on this Mac.
    let mut bystander = Program::in_folder(&h.bayou_home);

    let eject = Command::new("/usr/sbin/diskutil")
        .arg("eject")
        .arg(&gone)
        .output();
    assert!(eject.unwrap().status.success());
    fs::create_dir_all(&gone).unwrap();
    let mut others = Vec::new();
    for name in ["other-1", "other-2", "other-3"] {
        let ws = h.new_ws(name);
        // Nothing uses the one that took over the number, so nothing would stop a wrong eject.
        let reused = device_of(name) == device;
        let program = (!reused).then(|| Program::in_folder(&ws));
        others.push((name, ws, program));
        if reused {
            break;
        }
    }

    h.bayou_ok(&h.host_repo, &["burn", "gone", "--force"]);
    bystander.assert_untouched("burn gone --force");
    for (name, ws, mut program) in others {
        if let Some(program) = &mut program {
            program.assert_untouched("burn gone --force");
        }
        assert!(ws.join("packages/billing/index.ts").exists(), "{name}");
        drop(program);
        h.bayou_ok(&h.host_repo, &["burn", name]);
    }
}

#[test]
fn a_program_left_by_a_warm_command_stops_init_until_it_is_gone() {
    let h = E2eHarness::new();
    // It also keeps the command's output open, which must not keep `init` waiting.
    let warm = "sleep 120 & echo $! > \"$PID_FILE\"";
    let pid_file = h._tmp.path().join("pid");
    let mut init = h.bayou_cmd(&h.host_repo, &["--json", "init", "--warm-cmd", warm]);
    let out = init.env("PID_FILE", &pid_file).output().unwrap();
    let pid = fs::read_to_string(&pid_file).unwrap();
    let pid = pid.trim();
    let error = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{error}");
    assert!(
        error.contains(&format!("in use by sleep (pid {pid})")),
        "{error}"
    );

    // Still running, so it was left alone.
    let stopped = Command::new("/bin/kill").arg(pid).status().unwrap();
    assert!(stopped.success());
    h.bayou_ok(&h.host_repo, &["init", "--warm-cmd", "true"]);
    h.new_ws("works");
    h.bayou_ok(&h.host_repo, &["burn", "works"]);
}

/// Change a file only through a memory map, which updates no timestamp until it is flushed.
fn edit_through_memory_map(path: &Path) {
    let file = fs::File::options()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    // SAFETY: Maps one byte of a non-empty file, writes to it and unmaps it.
    unsafe {
        let map = libc::mmap(
            std::ptr::null_mut(),
            1,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            0,
        );
        assert_ne!(map, libc::MAP_FAILED);
        drop(file);
        *map.cast::<u8>() = b'X';
        assert_eq!(libc::munmap(map, 1), 0);
    }
}

#[test]
fn new_uses_a_spare_volume_without_weakening_burn() {
    let h = E2eHarness::new();
    let config = fs::read_to_string(&h.bayou_config).unwrap();
    let with_spares = config.replace("spare_workspaces = 0", "spare_workspaces = 1");
    fs::write(&h.bayou_config, &with_spares).unwrap();
    h.bayou_ok(&h.host_repo, &["init"]);

    // Claimed: the same volume under its own name, clean, and burned without force.
    let spare = h.spare();
    let ws = h.new_ws("feat/claimed");
    assert!(ws.ends_with("feat-claimed") && !spare.exists());
    assert!(ws.join("node_modules/dep-a/index.js").exists());
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert_eq!(git(&ws, &["branch", "--show-current"]), "feat/claimed");
    let shadow = h.shadow_of("feat-claimed");
    assert!(shadow.contains("/spare-"));
    h.bayou_ok(&h.host_repo, &["burn", "feat-claimed"]);
    assert!(!Path::new(&shadow).exists());

    // Even an edit that no timestamp shows yet blocks burn.
    h.spare();
    let ws = h.new_ws("mapped");
    let edited = ws.join("packages/billing/index.ts");
    edit_through_memory_map(&edited);
    h.bayou_err_json(&h.host_repo, &["burn", "mapped"], 3);
    assert!(fs::read_to_string(&edited).unwrap().starts_with('X'));

    // A spare that something wrote to is never handed out.
    fs::write(h.spare().join("stray.txt"), "not yours\n").unwrap();
    let ws = h.new_ws("fresh");
    assert_eq!(git(&ws, &["status", "--porcelain"]), "");
    assert!(!ws.join("stray.txt").exists());

    // The earlier burn ejects in the background. Repository removal must eject its own disks.
    h.spare();
    assert_ejected(&shadow);
    h.bayou_ok(&h.host_repo, &["repos", "remove", "monorepo", "--force"]);
    assert!(!attached(h.bayou_home.to_str().unwrap()));
}

#[test]
fn new_starts_from_the_newest_published_main_in_the_host() {
    let h = E2eHarness::new();
    let base = git(&h.host_repo, &["rev-parse", "HEAD"]);
    h.bayou_ok(&h.host_repo, &["init"]);

    let newer = commit_file(&h.host_repo, "newer.txt", "new\n", "after init");
    let unpublished = h.new_ws("unpublished");
    assert_eq!(git(&unpublished, &["rev-parse", "HEAD"]), base);

    // Pushing moves origin/main in the host, as `git pull` does for someone else's commit.
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    let published = h.new_ws("published");
    assert_eq!(git(&published, &["rev-parse", "HEAD"]), newer);
    assert_eq!(git(&published, &["status", "--porcelain"]), "");
    h.bayou_ok(&h.host_repo, &["burn", "--all"]);
}

#[test]
fn real_macos_asif_end_to_end_lifecycle_and_safety() {
    let h = E2eHarness::new();

    // 1. Doctor reports macOS 26+ ASIF support OK
    assert_eq!(h.bayou_json(&h.host_repo, &["doctor"])["platform_ok"], true);

    // 2. Dirty host checkout before `bayou init` -> base image MUST start pristine at HEAD while
    // keeping warm ignored `node_modules/` AND persisting `--warm-cmd` for future syncs!
    fs::write(
        h.host_repo.join("packages/billing/index.ts"),
        "export const version = 999; // dirty host wip\n",
    )
    .unwrap();
    let init_json = h.bayou_json(
        &h.host_repo,
        &[
            "init",
            "--warm-cmd",
            "echo warmed >> node_modules/.warm_log",
        ],
    );
    assert_eq!(init_json["repo"]["name"], "monorepo");
    assert_eq!(init_json["warm_cmd_ran"], true);
    git(
        &h.host_repo,
        &["checkout", "--", "packages/billing/index.ts"],
    );

    // 3. Spawn two concurrent ASIF shadow workspaces with branch-style names -> unique mount paths!
    let ws_a = h.new_ws("feat/billing-fix");
    let ws_b = h.new_ws("fix-b");
    assert!(
        ws_a.ends_with("feat-billing-fix"),
        "expected readable path ending in feat-billing-fix, got {:?}",
        ws_a
    );
    assert!(ws_b.ends_with("fix-b"));
    assert_eq!(
        fs::read_to_string(ws_a.join("packages/billing/index.ts")).unwrap(),
        "export const version = 1;\n",
        "base must NOT inherit host dirty edits"
    );
    assert!(ws_a.join("node_modules/dep-a/index.js").exists());
    assert!(ws_a.join("node_modules/.warm_log").exists());
    assert_eq!(
        git(&ws_a, &["symbolic-ref", "--short", "HEAD"]),
        "feat/billing-fix"
    );
    assert_eq!(git(&ws_a, &["status", "--porcelain"]), "");

    // 4. Edit + commit in ws_a -> burn refused (exit 3 + structured JSON error) -> push -> clean burn!
    fs::write(
        ws_a.join("packages/billing/index.ts"),
        "export const version = 2;\n",
    )
    .unwrap();
    let listed = h.bayou_json(&h.host_repo, &["ls"]);
    let listed = listed.as_array().unwrap();
    assert_eq!(listed[0]["key"], "monorepo/feat-billing-fix");
    assert_eq!(listed[0]["git_status"]["dirty_files"], 1);
    assert_eq!(listed[1]["key"], "monorepo/fix-b");
    assert_eq!(listed[1]["git_status"]["dirty_files"], 0);
    assert_eq!(
        fs::read_to_string(ws_b.join("packages/billing/index.ts")).unwrap(),
        "export const version = 1;\n"
    );

    let refused_json = h.bayou_err_json(&h.host_repo, &["burn", "feat/billing-fix"], 3);
    assert_eq!(refused_json["error"]["kind"], "dirty_workspace");

    git(&ws_a, &["add", "."]);
    git(&ws_a, &["commit", "-q", "-m", "400-line billing fix"]);
    let expected_push_sha = git(&ws_a, &["rev-parse", "HEAD"]);

    // Push from inside ws_a defaults to current branch `feat/billing-fix`!
    let push_json = h.bayou_json(&ws_a, &["push"]);
    assert_eq!(push_json["branch"], "feat/billing-fix");
    assert_eq!(push_json["commit_sha"], expected_push_sha);
    assert_eq!(
        git(
            &h.origin_bare,
            &["rev-parse", "refs/heads/feat/billing-fix"]
        ),
        expected_push_sha
    );

    // Tag-only commit must still block ordinary burn even after HEAD is pushed.
    git(&ws_a, &["checkout", "-q", "--detach"]);
    commit_file(&ws_a, "tagged.txt", "tagged\n", "tag-only commit");
    git(&ws_a, &["tag", "keep-me"]);
    git(&ws_a, &["checkout", "-q", "feat/billing-fix"]);
    h.bayou_err_json(&h.host_repo, &["burn", "feat/billing-fix"], 3);
    git(&ws_a, &["tag", "-d", "keep-me"]);

    // Clean burn succeeds WITHOUT --force once tag-only work is resolved!
    h.bayou_ok(&h.host_repo, &["burn", "feat/billing-fix"]);
    assert!(!ws_a.exists());

    // 5. Real reboot/eject simulation: commit in ws_b, capture independent SHA before eject,
    // eject directly via diskutil, verify `gc` preserves it, ordinary `burn` refuses, `resume`
    // restores it, `burn --save` refuses when a stash exists, and recovers exact SHA once clean!
    let expected_reboot_sha = commit_file(
        &ws_b,
        "packages/billing/index.ts",
        "export const version = 77;\n",
        "survives reboot",
    );
    diskutil(&["eject".as_ref(), ws_b.as_os_str()]);
    // An editor that is still open must not leave files where the volume has to be mounted again,
    // and `bayou cd` must not land in the empty folder.
    assert!(fs::write(ws_b.join("autosave"), "").is_err());
    let path_err = h.bayou_err_json(&h.host_repo, &["path", "fix-b"], 3);
    assert_eq!(path_err["error"]["kind"], "unmounted_workspace");
    let listed = h.bayou_json(&h.host_repo, &["ls", "--fast"]);
    assert_eq!(listed[0]["mounted"], false);
    assert!(listed[0]["git_error"].is_null());

    let gc_json = h.bayou_json(&h.host_repo, &["gc"]);
    assert_eq!(
        gc_json["stale_workspaces_removed"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    assert_eq!(
        gc_json["unmounted_workspaces_preserved"],
        serde_json::json!(["monorepo/fix-b"])
    );

    assert_eq!(
        h.bayou(&h.host_repo, &["burn", "fix-b"]).status.code(),
        Some(3)
    );

    // Resume remounts cleanly with exact committed file!
    assert_eq!(
        PathBuf::from(h.bayou_ok(&h.host_repo, &["resume", "fix-b"])),
        ws_b
    );
    assert_eq!(
        fs::read_to_string(ws_b.join("packages/billing/index.ts")).unwrap(),
        "export const version = 77;\n"
    );

    // Stash on clean tree must block `burn --save` until dropped!
    fs::write(
        ws_b.join("packages/billing/index.ts"),
        "export const version = 78;\n",
    )
    .unwrap();
    git(&ws_b, &["stash", "push", "-q", "-m", "saved-stash"]);
    assert_eq!(
        h.bayou(
            &h.host_repo,
            &["--json", "burn", "fix-b", "--save", "recovered-reboot"]
        )
        .status
        .code(),
        Some(3)
    );
    git(&ws_b, &["stash", "drop", "-q"]);

    // Mount a FOREIGN ASIF disk image at ws_b's mount point after ejecting ws_b ->
    // `bayou burn fix-b --force` MUST refuse to touch the foreign volume or delete ws_b's shadow!
    diskutil(&["eject".as_ref(), ws_b.as_os_str()]);
    let stranger_img = h._tmp.path().join("stranger.asif");
    diskutil(&[
        "image".as_ref(),
        "create".as_ref(),
        "blank".as_ref(),
        "--format".as_ref(),
        "ASIF".as_ref(),
        "--size".as_ref(),
        "64m".as_ref(),
        "--volumeName".as_ref(),
        "bayou-stranger".as_ref(),
        "-fs".as_ref(),
        "APFS".as_ref(),
        stranger_img.as_os_str(),
    ]);
    diskutil(&[
        "image".as_ref(),
        "attach".as_ref(),
        "--nobrowse".as_ref(),
        "--mountPoint".as_ref(),
        ws_b.as_os_str(),
        stranger_img.as_os_str(),
    ]);
    let listed = h.bayou_json(&h.host_repo, &["ls"]);
    assert_eq!(listed[0]["mounted"], false);
    assert_eq!(listed[0]["git_error"], "foreign volume mounted at path");
    assert!(
        !h.bayou(&h.host_repo, &["--json", "burn", "fix-b", "--force"])
            .status
            .success()
    );
    assert!(
        ws_b.exists(),
        "foreign volume must remain mounted untouched"
    );
    diskutil(&["eject".as_ref(), ws_b.as_os_str()]);

    // Now test `burn --save` directly on the UNMOUNTED workspace and verify independent SHA!
    let burn_save = h.bayou_json(
        &h.host_repo,
        &["burn", "fix-b", "--save", "recovered-reboot"],
    );
    assert_eq!(burn_save["saved_branch"], "recovered-reboot");
    assert_eq!(burn_save["saved_commit"], expected_reboot_sha);
    assert_eq!(
        git(&h.host_repo, &["rev-parse", "refs/heads/recovered-reboot"]),
        expected_reboot_sha
    );

    // 6. Fork with stacked ASIF shadows
    let ws_parent = h.new_ws("parent-ws");
    fs::write(ws_parent.join("checkpoint.txt"), "shared-state\n").unwrap();
    let ws_child =
        PathBuf::from(h.bayou_ok(&h.host_repo, &["fork", "parent-ws", "--name", "child-ws"]));
    assert_eq!(
        fs::read_to_string(ws_child.join("checkpoint.txt")).unwrap(),
        "shared-state\n"
    );
    fs::write(ws_parent.join("who.txt"), "parent").unwrap();
    fs::write(ws_child.join("who.txt"), "child").unwrap();
    assert_eq!(
        fs::read_to_string(ws_parent.join("who.txt")).unwrap(),
        "parent"
    );
    assert_eq!(
        fs::read_to_string(ws_child.join("who.txt")).unwrap(),
        "child"
    );

    // Clean up parent first. The child must work without it.
    h.bayou_ok(&h.host_repo, &["burn", "parent-ws", "--force"]);
    assert!(ws_child.join("checkpoint.txt").exists());
    h.bayou_ok(&h.host_repo, &["burn", "child-ws", "--force"]);
    assert!(!ws_child.exists());

    // 7. Stacked sync + persisted warm_cmd (with overlapping `bayou gc` invoked live during sync
    // via config warm_cmd) + compaction!
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&h.bayou_config)
        .unwrap();
    writeln!(
        config,
        r#"
[repos.monorepo]
warm_cmd = '"$BAYOU_TEST_BIN" gc && echo warmed >> node_modules/.warm_log'"#
    )
    .unwrap();
    fs::write(h.host_repo.join("from-first-layer.txt"), "keep me\n").unwrap();
    git(&h.host_repo, &["add", "from-first-layer.txt"]);
    commit_file(
        &h.host_repo,
        "packages/billing/index.ts",
        "export const version = 10;\n",
        "upstream v10",
    );
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    let sync1 = h.bayou_json(&h.host_repo, &["sync"]);
    assert_eq!(sync1["updated"], true);
    assert_eq!(sync1["compacted"], false);
    assert_eq!(sync1["sync_depth"], 1);

    // Verify spawning off sync1 works (meaning overlapping `bayou gc` did NOT delete sync1 artifacts)!
    let ws_after_sync1 = h.new_ws("post-sync1");
    assert_eq!(
        fs::read_to_string(ws_after_sync1.join("packages/billing/index.ts")).unwrap(),
        "export const version = 10;\n"
    );
    commit_file(
        &h.host_repo,
        "packages/billing/index.ts",
        "export const version = 11;\n",
        "upstream v11",
    );
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    let sync2 = h.bayou_json(&h.host_repo, &["sync"]);
    assert_eq!(sync2["updated"], true);
    assert_eq!(sync2["compacted"], true);
    assert_eq!(sync2["sync_depth"], 0);
    // Compacting the stack must leave the first layer usable by its live workspace.
    assert_eq!(
        fs::read_to_string(ws_after_sync1.join("packages/billing/index.ts")).unwrap(),
        "export const version = 10;\n"
    );
    h.bayou_ok(&h.host_repo, &["burn", "post-sync1"]);

    // 8. `bayou --json run` keeps stdout strictly valid JSON even when child prints noisy output,
    // and verifies persisted warm_cmd ran during init + sync1 + sync2 (3 lines in .warm_log)!
    let run_json = h.bayou_json(
        &h.host_repo,
        &[
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo NOISY_STDOUT; test $(wc -l < node_modules/.warm_log) -eq 3 && grep -q 'version = 11' packages/billing/index.ts && grep -q 'keep me' from-first-layer.txt",
        ],
    );
    assert_eq!(run_json["exit_code"], 0);
    assert_eq!(run_json["burned"], true);

    // 9. CLI `--json` parse errors emit structured JSON (exit 2), and Claude hooks reject
    // malformed JSON, preserve dirty workspaces on remove, and burn clean workspaces idempotently!
    let bad_cli_json = h.bayou_err_json(&h.host_repo, &["burn", "--no-such-flag"], 2);
    assert_eq!(bad_cli_json["error"]["kind"], "invalid_input");

    let bad_hook = h.bayou_with_stdin(&h.host_repo, &["hook", "claude-create"], "{bad json");
    assert!(!bad_hook.status.success());
    let bad_rm = h.bayou_with_stdin(&h.host_repo, &["hook", "claude-remove"], "{bad json");
    assert!(!bad_rm.status.success());

    let hc_out = h.bayou_with_stdin(
        &h.host_repo,
        &["hook", "claude-create"],
        &serde_json::json!({ "name": "claude/task-1", "cwd": h.host_repo }).to_string(),
    );
    assert!(hc_out.status.success());
    let claude_path = PathBuf::from(String::from_utf8_lossy(&hc_out.stdout).trim());
    assert!(claude_path.join("packages/billing/index.ts").exists());

    // Dirty Claude workspace MUST be preserved on hook remove (exit 0 so hook doesn't crash Claude)!
    fs::write(claude_path.join("wip.txt"), "unsaved\n").unwrap();
    let rm_payload =
        serde_json::json!({ "worktree_path": claude_path, "cwd": h.host_repo }).to_string();
    assert!(
        h.bayou_with_stdin(&h.host_repo, &["hook", "claude-remove"], &rm_payload)
            .status
            .success()
    );
    assert!(
        claude_path.exists(),
        "dirty Claude workspace must be preserved"
    );
    fs::remove_file(claude_path.join("wip.txt")).unwrap();

    // Once clean, hook remove burns it and a second remove succeeds idempotently!
    assert!(
        h.bayou_with_stdin(&h.host_repo, &["hook", "claude-remove"], &rm_payload)
            .status
            .success()
    );
    assert!(!claude_path.exists());
    assert!(
        h.bayou_with_stdin(&h.host_repo, &["hook", "claude-remove"], &rm_payload)
            .status
            .success()
    );

    // 10. Real zsh AND bash shell-init integration test (`--json go` refusal without leaking ws,
    // `bayou go`, stay put when burning another ws, and return to host + unset slot env on burn)!
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_bayou")).parent().unwrap();
    for (shell_bin, shell_name) in [("/bin/zsh", "zsh"), ("/bin/bash", "bash")] {
        let script = format!(
            r#"
set -e
export PATH="{bin_dir}:$PATH"
eval "$(bayou shell-init {shell_name})"
if bayou --json go should-not-exist >/dev/null 2>&1; then
  echo "expected --json go to fail" >&2
  exit 1
fi
bayou go shell-ws-{shell_name}
test "$APP_PORT" = "4100"
test "$APP_DB" = "bayou_slot_0"
test "$PWD" = "$(bayou path shell-ws-{shell_name})"
bayou new other-ws-{shell_name} >/dev/null
bayou burn other-ws-{shell_name}
# Must still be inside shell-ws with env intact!
test "$PWD" = "$(bayou path shell-ws-{shell_name})"
test "$APP_PORT" = "4100"
# Failed dirty burn must restore PWD and preserve slot env!
touch dirty-shell-check.txt
if bayou burn >/dev/null 2>&1; then
  echo "expected dirty burn to fail" >&2
  exit 1
fi
test "$PWD" = "$(bayou path shell-ws-{shell_name})"
test "$APP_PORT" = "4100"
rm dirty-shell-check.txt
bayou burn
# Burning current workspace must land back in host_repo AND unset slot exports!
test "$PWD" = "{host}"
test -z "${{APP_PORT:-}}"
test -z "${{APP_DB:-}}"
test -z "${{BAYOU_SLOT:-}}"
test -z "${{BAYOU_EXPORTED_VARS:-}}"
"#,
            bin_dir = bin_dir.display(),
            shell_name = shell_name,
            host = fs::canonicalize(&h.host_repo).unwrap().display()
        );
        let out = Command::new(shell_bin)
            .args(["-c", &script])
            .current_dir(&h.host_repo)
            .env("BAYOU_HOME", &h.bayou_home)
            .env("BAYOU_CONFIG", &h.bayou_config)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{shell_name} shell-init test failed:\nSTDOUT: {}\nSTDERR: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // 11. Clean remove_repo leaves zero state and removes backing files on disk!
    assert_eq!(
        h.bayou_json(&h.host_repo, &["repos", "remove", "monorepo"])["repo"],
        "monorepo"
    );
    assert!(!h.bayou_home.join("bases/monorepo").exists());
    assert_eq!(
        h.bayou_json(&h.host_repo, &["repos"])
            .as_array()
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn fetched_tags_after_sync_allow_burn_and_save_but_rewritten_tags_block_both() {
    let h = E2eHarness::new();
    let host = &h.host_repo;
    h.bayou_ok(host, &["init"]);
    git(host, &["checkout", "-q", "--detach"]);
    commit_file(host, "build", "build\n", "tagged build");
    git(host, &["tag", "-am", "original", "ci/build"]);
    git(host, &["checkout", "-q", "main"]);
    commit_file(host, "next", "next\n", "next base");
    git(host, &["push", "-q", "origin", "main", "--tags"]);
    h.bayou_ok(host, &["sync"]);

    let clean = h.new_ws("clean");
    git(&clean, &["fetch", "-q", "origin", "--tags"]);
    assert_eq!(git(&clean, &["tag"]), "ci/build");
    h.bayou_ok(host, &["burn", "clean"]);

    let ws = h.new_ws("work");
    git(&ws, &["fetch", "-q", "origin", "--tags"]);
    let local = commit_file(&ws, "local", "keep\n", "local change");
    let original = git(&ws, &["rev-parse", "refs/tags/ci/build"]);
    git(&ws, &["tag", "-fam", "edited", "ci/build", "ci/build^{}"]);
    let listed = h.bayou_json(host, &["ls"]);
    assert_eq!(listed[0]["git_status"]["local_tags"], 1);
    assert_eq!(listed[0]["git_status"]["commits_ahead_of_base"], 1);
    h.bayou_err_json(host, &["burn", "work"], 3);
    h.bayou_err_json(host, &["burn", "work", "--save", "saved"], 3);

    git(&ws, &["update-ref", "refs/tags/ci/build", &original]);
    let listed = h.bayou_json(host, &["ls"]);
    assert_eq!(listed[0]["git_status"]["commits_ahead_of_base"], 1);
    assert_eq!(listed[0]["git_status"]["commits_outside_head"], 0);
    h.bayou_ok(host, &["burn", "work", "--save", "saved"]);
    assert_eq!(git(host, &["rev-parse", "saved"]), local);
}

#[test]
fn real_macos_asif_volume_modtime_backdated_edit_kite_refs_and_dirty_base() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);

    // 1. Clean untouched workspace uses O(1) volume_modtime fast path in `ls` and `burn`.
    let ws_clean = h.new_ws("untouched");
    let ls_json = h.bayou_json(&h.host_repo, &["ls"]);
    assert_eq!(ls_json[0]["git_status"]["dirty_files"], 0);
    assert_eq!(ls_json[0]["git_status"]["untracked_files"], 0);
    h.bayou_ok(&h.host_repo, &["burn", "untouched"]);
    assert!(!ws_clean.exists());

    // 2. Same-size backdated overwrite on a real ASIF workspace MUST still be caught by `bayou burn`!
    let ws_edit = h.new_ws("backdated");
    let target = ws_edit.join("packages/billing/index.ts");
    let orig_meta = fs::metadata(&target).unwrap();
    let replacement = "export const version = 9;\n";
    assert_eq!(replacement.len() as u64, orig_meta.len());
    fs::write(&target, replacement).unwrap();
    // Restore exact original atime & mtime to try to fool mtime+size checks!
    let c_target = CString::new(target.as_os_str().as_bytes()).unwrap();
    let times = [
        libc::timespec {
            tv_sec: orig_meta.atime(),
            tv_nsec: orig_meta.atime_nsec(),
        },
        libc::timespec {
            tv_sec: orig_meta.mtime(),
            tv_nsec: orig_meta.mtime_nsec(),
        },
    ];
    // SAFETY: Valid NUL-terminated path and initialized timespec array.
    assert_eq!(
        unsafe { libc::utimensat(libc::AT_FDCWD, c_target.as_ptr(), times.as_ptr(), 0) },
        0
    );
    h.bayou_err_json(&h.host_repo, &["burn", "backdated"], 3);
    h.bayou_ok(&h.host_repo, &["burn", "backdated", "--force"]);

    // 3. Kite `refs/kite/*` undo refs after committing & pushing MUST allow clean `bayou burn`!
    let ws_kite = h.new_ws("feat/kite-clean");
    let save_sha = commit_file(
        &ws_kite,
        "packages/billing/index.ts",
        "export const version = 42;\n",
        "[kite] save",
    );
    for r in [
        "refs/kite/pre_land",
        "refs/kite/land_state",
        "refs/kite/keepalive/1796640000",
    ] {
        git(&ws_kite, &["update-ref", r, &save_sha]);
    }
    git(
        &ws_kite,
        &["commit", "--amend", "-q", "-m", "feat: kite shipped"],
    );
    git(&ws_kite, &["push", "-q", "-u", "origin", "feat/kite-clean"]);
    h.bayou_ok(&h.host_repo, &["burn", "feat/kite-clean"]);
    assert!(!ws_kite.exists());

    // 4. Pre-existing untracked non-ignored file in host repo during `init` must prevent false
    // clean burn on untouched workspaces!
    h.bayou_ok(&h.host_repo, &["repos", "remove", "monorepo"]);
    fs::write(h.host_repo.join("untracked_note.txt"), "do not ignore\n").unwrap();
    h.bayou_ok(&h.host_repo, &["init"]);
    let ws_dirty_base = h.new_ws("dirty-base");
    h.bayou_err_json(&h.host_repo, &["burn", "dirty-base"], 3);
    assert!(ws_dirty_base.exists());
    h.bayou_ok(&h.host_repo, &["burn", "dirty-base", "--force"]);
}

#[test]
fn real_macos_burn_from_spawned_shell() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    let startup = h._tmp.path().join("startup");
    fs::create_dir(&startup).unwrap();
    fs::write(startup.join(".zshenv"), "export USER_ENV_LOADED=yes\n").unwrap();
    let rc = "export USER_RC_LOADED=yes\nalias bayou=false\n";
    fs::write(startup.join(".zshrc"), rc).unwrap();
    fs::write(h._tmp.path().join(".bashrc"), rc).unwrap();
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(&h.bayou_config)
        .unwrap();
    writeln!(config, "rc = 'slot'\n_vars = 'slot'").unwrap();
    for shell in ["/bin/zsh", "/bin/bash"] {
        let out = h.run_shell(
            shell,
            r#"
if [ -n "${ZSH_VERSION:-}" ]; then
  test "$USER_ENV_LOADED" = yes || exit 25
  test "$ZDOTDIR" = "$EXPECTED_ZDOTDIR" || exit 26
fi
test "$USER_RC_LOADED" = yes || exit 10
test "$rc" = slot && test "$_vars" = slot || exit 27
workspace="$PWD"
test "$BAYOU_SLOT" = 0 || exit 11
cd packages/billing || exit 16
previous="$PWD"
echo unsaved > note.txt
bayou burn
burn_status=$?
test "$burn_status" = 3 || exit 17
test "$PWD" = "$previous" || exit 18
test "$(cat note.txt)" = unsaved || exit 19
test "$BAYOU_SLOT" = 0 || exit 20
rm note.txt
sleep 60 &
sleeper=$!
bayou burn
burn_status=$?
kill "$sleeper"
wait "$sleeper" 2>/dev/null
test "$burn_status" = 6 || exit 21
test "$PWD" = "$previous" || exit 22
bayou burn || exit 12
test "$PWD" = "$EXPECTED_HOST" || exit 13
test ! -e "$workspace" || exit 14
test -z "${BAYOU_SLOT:-}" || exit 15
test -z "${APP_PORT:-}" || exit 23
test -z "${BAYOU_EXPORTED_VARS:-}" || exit 24
test -z "${rc+x}${_vars+x}" || exit 28
exit 0
"#,
        );
        assert!(
            out.status.success(),
            "{shell} burn failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!h.bayou_home.join("mnt/monorepo/shell-burn").exists());
        assert!(
            !h.bayou_home
                .join("shadows/monorepo/shell-burn.shadow")
                .exists()
        );
        assert!(
            h.bayou_json(&h.host_repo, &["ls", "--fast"])
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert!(!String::from_utf8_lossy(&out.stderr).contains("Kept"));
    }
}

#[test]
fn burn_from_spawned_fish_when_installed() {
    let fish = Command::new("/usr/bin/which").arg("fish").output().unwrap();
    if !fish.status.success() {
        return;
    }
    let fish = String::from_utf8(fish.stdout).unwrap();
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    let config = h._tmp.path().join("startup/fish");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.fish"), "set -gx USER_RC_LOADED yes\n").unwrap();
    let out = h.run_shell(
        fish.trim(),
        r#"
test "$USER_RC_LOADED" = yes; or exit 10
test "$BAYOU_SLOT" = 0; or exit 11
set workspace "$PWD"
bayou burn; or exit 12
test "$PWD" = "$EXPECTED_HOST"; or exit 13
test ! -e "$workspace"; or exit 14
set -q BAYOU_SLOT; and exit 15
set -q APP_PORT; and exit 16
set -q BAYOU_EXPORTED_VARS; and exit 17
exit 19
"#,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(19), "{stderr}");
    assert!(!stderr.contains("Kept"), "{stderr}");
}

/// `bayou fork` unmounts its source for a moment, so the shell has to step out of it and back in.
#[test]
fn fork_from_inside_its_source_leaves_the_shell_where_it_was() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    h.new_ws("taken");
    let mounts = fs::canonicalize(&h.bayou_home)
        .unwrap()
        .join("mnt/monorepo");
    let inside = mounts.join("shell-burn/packages/billing");
    let inside = inside.display();
    let fish = Command::new("/usr/bin/which").arg("fish").output().unwrap();
    let fish = String::from_utf8(fish.stdout).unwrap();
    let shells = ["/bin/zsh", "/bin/bash", fish.trim()];
    for shell in shells.into_iter().filter(|shell| !shell.is_empty()) {
        // Written so that all of these shells understand it.
        let out = h.run_shell(
            shell,
            r#"
cd packages/billing
echo unsaved > note.txt
bayou fork --name taken
echo "refused $PWD $BAYOU_SLOT"
bayou --json fork shell-burn --name copy > "$HOME/fork.json"
echo "forked $PWD $BAYOU_SLOT"
cat note.txt
echo more >> note.txt
bayou --quiet burn --force
exit 0
"#,
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        for expected in [
            format!("refused {inside} 1\n"),
            format!("forked {inside} 1\nunsaved\n"),
        ] {
            assert!(stdout.contains(&expected), "{shell}:\n{stdout}\n{stderr}");
        }
        assert!(stderr.contains("already exists"), "{shell}:\n{stderr}");

        // The copy has what was there at the time, and outlives its source.
        let copy = PathBuf::from(h.bayou_ok(&h.host_repo, &["path", "copy"]));
        let note = fs::read_to_string(copy.join("packages/billing/note.txt"));
        assert_eq!(note.unwrap(), "unsaved\n", "{shell}");
        h.bayou_ok(&h.host_repo, &["burn", "copy", "--force"]);
        assert_eq!(h.state()["workspaces"].as_object().unwrap().len(), 1);
    }
}

#[test]
fn shell_integration_shows_help_for_go_and_cd() {
    let h = E2eHarness::new();
    let fish = Command::new("/usr/bin/which").arg("fish").output().unwrap();
    let fish = String::from_utf8(fish.stdout).unwrap();
    for (shell, load) in [
        ("/bin/zsh", r#"eval "$("$BAYOU" shell-init zsh)""#),
        ("/bin/bash", r#"eval "$("$BAYOU" shell-init bash)""#),
        (fish.trim(), "$BAYOU shell-init fish | source"),
    ] {
        if shell.is_empty() {
            continue;
        }
        let bayou = Path::new(env!("CARGO_BIN_EXE_bayou"));
        let path = format!("{}:/usr/bin:/bin", bayou.parent().unwrap().display());
        for args in ["go --help", "go -qh", "cd -h"] {
            let out = Command::new(shell)
                .args(["-c", &format!("{load}\nbayou {args}")])
                .current_dir(&h.host_repo)
                .env("BAYOU", bayou)
                .env("PATH", &path)
                .env("HOME", h._tmp.path())
                .env("BAYOU_HOME", &h.bayou_home)
                .env("BAYOU_CONFIG", &h.bayou_config)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            let usage = format!("Usage: bayou {}", &args[..2]);
            assert!(
                out.status.success() && stdout.contains(&usage),
                "{shell} {args}:\n{stdout}\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

#[test]
fn ls_with_a_bare_repo_flag_lists_the_repository_you_are_in() {
    let h = E2eHarness::new();
    let outside = h._tmp.path();
    let other_host = outside.join("other");
    git(outside, &["clone", "-q", "origin.git", "other"]);
    h.bayou_ok(&h.host_repo, &["init"]);
    h.bayou_ok(&other_host, &["init"]);
    let ws = h.new_ws("one");
    let other_ws = PathBuf::from(h.bayou_ok(&other_host, &["new", "two"]));
    let keys = |cwd: &Path, args: &[&str]| -> Vec<String> {
        let listed = h.bayou_json(cwd, args);
        let listed = listed.as_array().unwrap().iter();
        listed
            .map(|ws| ws["key"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(keys(&h.host_repo, &["ls", "-r"]), ["monorepo/one"]);
    assert_eq!(keys(&ws, &["ls", "-r", "--fast"]), ["monorepo/one"]);
    assert_eq!(keys(&other_host, &["list", "--repo"]), ["other/two"]);
    assert_eq!(keys(&other_ws, &["ls", "-r"]), ["other/two"]);
    assert_eq!(keys(&h.host_repo, &["ls", "-r", "other"]), ["other/two"]);
    assert_eq!(keys(outside, &["ls"]).len(), 2);
    let err = h.bayou_err_json(outside, &["ls", "-r"], 2);
    let message = err["error"]["message"].as_str().unwrap();
    assert!(message.contains("available: monorepo, other"), "{message}");
}

#[test]
fn spawned_shell_never_burns_or_forks_a_replacement_during_cd_or_exit() {
    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);
    for command in ["bayou burn --force", "bayou fork --name copy"] {
        // Replace the workspace precisely between planning and execution.
        let script = r#"
chpwd() {
  test "$PWD" = "$EXPECTED_HOST" || return
  unfunction chpwd
  bayou burn shell-burn || exit 21
  bayou new shell-burn || exit 22
  echo unsaved > "$BAYOU_MOUNT/note.txt" || exit 23
}
COMMAND
test "$?" = 4 || exit 24
test "$PWD" = "$EXPECTED_HOST" || exit 25
test -z "${BAYOU_SLOT:-}" || exit 26
exit 17
"#;
        let out = h.run_shell("/bin/zsh", &script.replace("COMMAND", command));
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(17), "{command}: {stderr}");
        assert!(!stderr.contains("Kept"), "{command}: {stderr}");
        let note = h.bayou_home.join("mnt/monorepo/shell-burn/note.txt");
        assert_eq!(fs::read_to_string(note).unwrap(), "unsaved\n");
        assert_eq!(h.state()["workspaces"].as_object().unwrap().len(), 1);
        h.bayou_ok(&h.host_repo, &["burn", "shell-burn", "--force"]);
    }
}
