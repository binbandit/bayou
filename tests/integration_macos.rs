#![cfg(target_os = "macos")]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

struct E2eHarness {
    _tmp: TempDir,
    bayou_home: PathBuf,
    bayou_config: PathBuf,
    host_repo: PathBuf,
    origin_bare: PathBuf,
}

impl E2eHarness {
    fn new() -> Self {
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
            bayou_home,
            bayou_config,
            host_repo,
            origin_bare,
        }
    }

    fn bayou(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_bayou"))
            .args(args)
            .current_dir(cwd)
            .env("BAYOU_HOME", &self.bayou_home)
            .env("BAYOU_CONFIG", &self.bayou_config)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .expect("spawn bayou")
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

    fn bayou_with_stdin(&self, cwd: &Path, args: &[&str], stdin_data: &str) -> Output {
        let mut child = Command::new(env!("CARGO_BIN_EXE_bayou"))
            .args(args)
            .current_dir(cwd)
            .env("BAYOU_HOME", &self.bayou_home)
            .env("BAYOU_CONFIG", &self.bayou_config)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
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

#[test]
fn real_macos_asif_end_to_end_lifecycle_and_safety() {
    let h = E2eHarness::new();

    // 1. Doctor reports macOS 26+ ASIF support OK
    let doc_json: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "doctor"])).unwrap();
    assert_eq!(doc_json["platform_ok"], true);

    // 2. Dirty host checkout before `bayou init` -> base image MUST start pristine at HEAD while
    // keeping warm ignored `node_modules/` AND persisting `--warm-cmd` for future syncs!
    fs::write(
        h.host_repo.join("packages/billing/index.ts"),
        "export const version = 999; // dirty host wip\n",
    )
    .unwrap();
    let init_json: Value = serde_json::from_str(&h.bayou_ok(
        &h.host_repo,
        &[
            "--json",
            "init",
            "--warm-cmd",
            "echo warmed >> node_modules/.warm_log",
        ],
    ))
    .unwrap();
    assert_eq!(init_json["repo"]["name"], "monorepo");
    assert_eq!(init_json["warm_cmd_ran"], true);
    // Restore host file for clean upstream commits later
    git(
        &h.host_repo,
        &["checkout", "--", "packages/billing/index.ts"],
    );

    // 3. Spawn two concurrent ASIF shadow workspaces with branch-style names -> unique mount paths!
    let ws_a = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "feat/billing-fix"]));
    let ws_b = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "fix-b"]));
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
    assert_eq!(
        fs::read_to_string(ws_b.join("packages/billing/index.ts")).unwrap(),
        "export const version = 1;\n"
    );

    let refused = h.bayou(&h.host_repo, &["--json", "burn", "feat/billing-fix"]);
    assert_eq!(refused.status.code(), Some(3));
    let refused_json: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(refused_json["error"]["kind"], "dirty_workspace");

    git(&ws_a, &["add", "."]);
    git(&ws_a, &["commit", "-q", "-m", "400-line billing fix"]);
    let expected_push_sha = git(&ws_a, &["rev-parse", "HEAD"]);

    // Push from inside ws_a defaults to current branch `feat/billing-fix`!
    let push_json: Value = serde_json::from_str(&h.bayou_ok(&ws_a, &["--json", "push"])).unwrap();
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
    fs::write(ws_a.join("tagged.txt"), "tagged\n").unwrap();
    git(&ws_a, &["add", "tagged.txt"]);
    git(&ws_a, &["commit", "-q", "-m", "tag-only commit"]);
    git(&ws_a, &["tag", "keep-me"]);
    git(&ws_a, &["checkout", "-q", "feat/billing-fix"]);
    let refused_tag = h.bayou(&h.host_repo, &["--json", "burn", "feat/billing-fix"]);
    assert_eq!(refused_tag.status.code(), Some(3));
    git(&ws_a, &["tag", "-d", "keep-me"]);

    // Clean burn succeeds WITHOUT --force once tag-only work is resolved!
    h.bayou_ok(&h.host_repo, &["burn", "feat/billing-fix"]);
    assert!(!ws_a.exists());

    // 5. Real reboot/eject simulation: commit in ws_b, capture independent SHA before eject,
    // eject directly via diskutil, verify `gc` preserves it, ordinary `burn` refuses, `resume`
    // restores it, `burn --save` refuses when a stash exists, and recovers exact SHA once clean!
    fs::write(
        ws_b.join("packages/billing/index.ts"),
        "export const version = 77;\n",
    )
    .unwrap();
    git(&ws_b, &["add", "."]);
    git(&ws_b, &["commit", "-q", "-m", "survives reboot"]);
    let expected_reboot_sha = git(&ws_b, &["rev-parse", "HEAD"]);
    let eject = Command::new("/usr/sbin/diskutil")
        .arg("eject")
        .arg(&ws_b)
        .output()
        .unwrap();
    assert!(eject.status.success(), "simulated reboot eject failed");
    assert!(!ws_b.exists());

    let gc_json: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "gc"])).unwrap();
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

    let burn_unmounted = h.bayou(&h.host_repo, &["burn", "fix-b"]);
    assert_eq!(burn_unmounted.status.code(), Some(3));

    // Resume remounts cleanly with exact committed file!
    let resumed = PathBuf::from(h.bayou_ok(&h.host_repo, &["resume", "fix-b"]));
    assert_eq!(resumed, ws_b);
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
    let stash_save_refused = h.bayou(
        &h.host_repo,
        &["--json", "burn", "fix-b", "--save", "recovered-reboot"],
    );
    assert_eq!(stash_save_refused.status.code(), Some(3));
    git(&ws_b, &["stash", "drop", "-q"]);

    // Mount a FOREIGN ASIF disk image at ws_b's mount point after ejecting ws_b ->
    // `bayou burn fix-b --force` MUST refuse to touch the foreign volume or delete ws_b's shadow!
    assert!(
        Command::new("/usr/sbin/diskutil")
            .arg("eject")
            .arg(&ws_b)
            .output()
            .unwrap()
            .status
            .success()
    );
    let stranger_img = h._tmp.path().join("stranger.asif");
    assert!(
        Command::new("/usr/sbin/diskutil")
            .args([
                "image",
                "create",
                "blank",
                "--format",
                "ASIF",
                "--size",
                "64m",
                "--volumeName",
                "bayou-stranger",
                "-fs",
                "APFS",
            ])
            .arg(&stranger_img)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("/usr/sbin/diskutil")
            .args(["image", "attach", "--nobrowse", "--mountPoint"])
            .arg(&ws_b)
            .arg(&stranger_img)
            .output()
            .unwrap()
            .status
            .success()
    );
    let foreign_burn = h.bayou(&h.host_repo, &["--json", "burn", "fix-b", "--force"]);
    assert!(
        !foreign_burn.status.success(),
        "burn --force must refuse when a foreign volume is mounted at ws_b"
    );
    assert!(
        ws_b.exists(),
        "foreign volume must remain mounted untouched"
    );
    assert!(
        Command::new("/usr/sbin/diskutil")
            .arg("eject")
            .arg(&ws_b)
            .output()
            .unwrap()
            .status
            .success()
    );

    // Now test `burn --save` directly on the UNMOUNTED workspace and verify independent SHA!
    let burn_save: Value = serde_json::from_str(&h.bayou_ok(
        &h.host_repo,
        &["--json", "burn", "fix-b", "--save", "recovered-reboot"],
    ))
    .unwrap();
    assert_eq!(burn_save["saved_branch"], "recovered-reboot");
    assert_eq!(burn_save["saved_commit"], expected_reboot_sha);
    assert_eq!(
        git(&h.host_repo, &["rev-parse", "refs/heads/recovered-reboot"]),
        expected_reboot_sha
    );

    // 6. Fork with stacked ASIF shadows + busy mount refusal vs forced termination with bounded exit!
    let ws_parent = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "parent-ws"]));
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

    // Clean up parent first; spawn a sleeper in child to verify busy refusal (exit 6) & forced kill!
    h.bayou_ok(&h.host_repo, &["burn", "parent-ws", "--force"]);
    let mut sleeper = Command::new("/bin/sleep")
        .arg("60")
        .current_dir(&ws_child)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));

    let busy_burn = h.bayou(&h.host_repo, &["--json", "burn", "child-ws"]);
    assert_eq!(busy_burn.status.code(), Some(6));
    let busy_json: Value = serde_json::from_slice(&busy_burn.stdout).unwrap();
    assert_eq!(busy_json["error"]["kind"], "busy_workspace");

    let t0 = Instant::now();
    h.bayou_ok(&h.host_repo, &["burn", "child-ws", "--force"]);
    let wait_status = sleeper.wait().unwrap();
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "sleeper should have been terminated promptly, took {:?}",
        t0.elapsed()
    );
    assert!(!wait_status.success(), "sleeper should exit via signal");
    assert!(!ws_child.exists());

    // 7. Stacked sync + persisted warm_cmd (with overlapping `bayou gc` invoked live during sync
    // via config warm_cmd) + compaction!
    let bin_exe = env!("CARGO_BIN_EXE_bayou");
    fs::write(
        &h.bayou_config,
        format!(
            r#"
[defaults]
image_size = "2g"
max_sync_depth = 2
port_base = 4100
port_stride = 10

[defaults.env]
APP_PORT = "{{{{port}}}}"
APP_DB = "bayou_slot_{{{{slot}}}}"

[repos.monorepo]
warm_cmd = "{bin_exe} gc && echo warmed >> node_modules/.warm_log"
"#
        ),
    )
    .unwrap();
    fs::write(
        h.host_repo.join("packages/billing/index.ts"),
        "export const version = 10;\n",
    )
    .unwrap();
    git(&h.host_repo, &["add", "."]);
    git(&h.host_repo, &["commit", "-q", "-m", "upstream v10"]);
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    let sync1: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "sync"])).unwrap();
    assert_eq!(sync1["updated"], true);
    assert_eq!(sync1["compacted"], false);
    assert_eq!(sync1["sync_depth"], 1);

    // Verify spawning off sync1 works (meaning overlapping `bayou gc` did NOT delete sync1 artifacts)!
    let ws_after_sync1 = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "post-sync1"]));
    assert_eq!(
        fs::read_to_string(ws_after_sync1.join("packages/billing/index.ts")).unwrap(),
        "export const version = 10;\n"
    );
    h.bayou_ok(&h.host_repo, &["burn", "post-sync1"]);

    fs::write(
        h.host_repo.join("packages/billing/index.ts"),
        "export const version = 11;\n",
    )
    .unwrap();
    git(&h.host_repo, &["add", "."]);
    git(&h.host_repo, &["commit", "-q", "-m", "upstream v11"]);
    git(&h.host_repo, &["push", "-q", "origin", "main"]);
    let sync2: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "sync"])).unwrap();
    assert_eq!(sync2["updated"], true);
    assert_eq!(sync2["compacted"], true);
    assert_eq!(sync2["sync_depth"], 0);

    // 8. `bayou --json run` keeps stdout strictly valid JSON even when child prints noisy output,
    // and verifies persisted warm_cmd ran during init + sync1 + sync2 (3 lines in .warm_log)!
    let run_json_raw = h.bayou_ok(
        &h.host_repo,
        &[
            "--json",
            "run",
            "--",
            "/bin/sh",
            "-c",
            "echo NOISY_STDOUT; test $(wc -l < node_modules/.warm_log) -eq 3 && grep -q 'version = 11' packages/billing/index.ts",
        ],
    );
    let run_json: Value = serde_json::from_str(&run_json_raw).expect("valid JSON on stdout");
    assert_eq!(run_json["exit_code"], 0);
    assert_eq!(run_json["burned"], true);

    // 9. CLI `--json` parse errors emit structured JSON (exit 2), and Claude hooks reject
    // malformed JSON, preserve dirty workspaces on remove, and burn clean workspaces idempotently!
    let bad_cli = h.bayou(&h.host_repo, &["--json", "burn", "--no-such-flag"]);
    assert_eq!(bad_cli.status.code(), Some(2));
    let bad_cli_json: Value =
        serde_json::from_slice(&bad_cli.stdout).expect("valid JSON parse error");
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
    let rm_json: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "repos", "remove", "monorepo"]))
            .unwrap();
    assert_eq!(rm_json["repo"], "monorepo");
    assert!(!h.bayou_home.join("bases/monorepo").exists());
    let repos_after: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "repos"])).unwrap();
    assert_eq!(repos_after.as_array().unwrap().len(), 0);
}

#[test]
fn real_macos_asif_volume_modtime_backdated_edit_kite_refs_and_dirty_base() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let h = E2eHarness::new();
    h.bayou_ok(&h.host_repo, &["init"]);

    // 1. Clean untouched workspace uses O(1) volume_modtime fast path in `ls` and `burn`.
    let ws_clean = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "untouched"]));
    let ls_json: Value =
        serde_json::from_str(&h.bayou_ok(&h.host_repo, &["--json", "ls"])).unwrap();
    assert_eq!(ls_json[0]["git_status"]["dirty_files"], 0);
    assert_eq!(ls_json[0]["git_status"]["untracked_files"], 0);
    h.bayou_ok(&h.host_repo, &["burn", "untouched"]);
    assert!(!ws_clean.exists());

    // 2. Same-size backdated overwrite on a real ASIF workspace MUST still be caught by `bayou burn`!
    let ws_edit = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "backdated"]));
    let target = ws_edit.join("packages/billing/index.ts");
    let orig_meta = fs::metadata(&target).unwrap();
    let orig_len = orig_meta.len();
    let replacement = "export const version = 9;\n";
    assert_eq!(replacement.len() as u64, orig_len);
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
    let refused_backdated = h.bayou(&h.host_repo, &["--json", "burn", "backdated"]);
    assert_eq!(
        refused_backdated.status.code(),
        Some(3),
        "backdated same-size edit MUST block burn"
    );
    h.bayou_ok(&h.host_repo, &["burn", "backdated", "--force"]);

    // 3. Kite `refs/kite/*` undo refs after committing & pushing MUST allow clean `bayou burn`!
    let ws_kite = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "feat/kite-clean"]));
    fs::write(
        ws_kite.join("packages/billing/index.ts"),
        "export const version = 42;\n",
    )
    .unwrap();
    git(&ws_kite, &["add", "."]);
    git(&ws_kite, &["commit", "-q", "-m", "[kite] save"]);
    let save_sha = git(&ws_kite, &["rev-parse", "HEAD"]);
    git(&ws_kite, &["update-ref", "refs/kite/pre_land", &save_sha]);
    git(&ws_kite, &["update-ref", "refs/kite/land_state", &save_sha]);
    git(
        &ws_kite,
        &["update-ref", "refs/kite/keepalive/1796640000", &save_sha],
    );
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
    let ws_dirty_base = PathBuf::from(h.bayou_ok(&h.host_repo, &["new", "dirty-base"]));
    let refused_dirty_base = h.bayou(&h.host_repo, &["--json", "burn", "dirty-base"]);
    assert_eq!(
        refused_dirty_base.status.code(),
        Some(3),
        "untouched workspace from base containing untracked non-ignored file must refuse burn"
    );
    assert!(ws_dirty_base.exists());
    h.bayou_ok(&h.host_repo, &["burn", "dirty-base", "--force"]);
}
