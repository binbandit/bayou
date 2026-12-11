use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::backend::{self, StorageBackend};
use crate::config;
use crate::engine::{
    BayouEngine, BurnOptions, CreateWorkspaceOptions, CreateWorkspaceResult, ForkOptions,
    InitOptions, PushOptions, RunOptions, SyncOptions, resolve_repo_name, resolve_workspace_key,
};
use crate::error::BayouError;
use crate::paths::BayouPaths;

#[derive(Debug, Parser)]
#[command(
    name = "bayou",
    version,
    about = "O(1) copy-on-write ephemeral Git workspaces powered by macOS ASIF shadow layers",
    long_about = "Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents.\n\nKeep 1 warm base image per repo, spawn isolated native-APFS shadow workspaces in ~0.6s, push straight to a PR branch, and burn cleanly in ~0.4s."
)]
pub struct Cli {
    /// Output machine-readable JSON (including structured error objects)
    #[arg(long, global = true)]
    pub json: bool,

    /// Suppress non-essential status messages on stderr
    #[arg(short, long, global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Args)]
pub struct SpawnArgs {
    /// Optional workspace / branch name (e.g. `feat/login`; auto-generated `ws-N` if omitted)
    pub name: Option<String>,

    /// Target repository (inferred from current directory if omitted)
    #[arg(short, long)]
    pub repo: Option<String>,

    /// Starting Git ref/commit/branch (defaults to base image HEAD)
    #[arg(long = "ref")]
    pub git_ref: Option<String>,
}

#[derive(Debug, Args)]
pub struct TargetArgs {
    /// Workspace name, branch, or `repo/name` (inferred from current directory if omitted)
    pub target: Option<String>,

    /// Disambiguate repository
    #[arg(short, long)]
    pub repo: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Register a Git repository and seed its warm base ASIF image
    Init {
        /// Path to the Git repository (defaults to current directory)
        #[arg(default_value = ".")]
        path: PathBuf,

        /// Custom short name for this repository
        #[arg(short, long)]
        name: Option<String>,

        /// Logical max capacity of the sparse ASIF base image (consumes 0 bytes until written)
        #[arg(long)]
        size: Option<String>,

        /// Command to warm dependencies/caches inside the base image (persisted for `bayou sync`)
        #[arg(long)]
        warm_cmd: Option<String>,

        /// Remote name to track (defaults to configured remote or `origin`)
        #[arg(long)]
        remote: Option<String>,
    },

    /// Spawn a new ephemeral CoW workspace and print its mount path
    #[command(visible_alias = "add")]
    New(SpawnArgs),

    /// Spawn a new workspace, export its slot env, and cd into it (requires `bayou shell-init`)
    Go(SpawnArgs),

    /// Change directory into an existing workspace and load its slot env (requires `bayou shell-init`)
    Cd(TargetArgs),

    /// Spawn a workspace, run a command or agent inside it, and burn cleanly on exit
    Run {
        #[command(flatten)]
        spawn: SpawnArgs,

        /// Burn the workspace even if uncommitted changes, unpushed commits, or stray processes remain
        #[arg(short, long)]
        force: bool,

        /// Command and arguments to execute inside the workspace (after `--`)
        #[arg(required = true, last = true)]
        cmd: Vec<String>,
    },

    /// Re-attach an unmounted workspace (e.g. after reboot) without losing its shadow delta
    #[command(visible_alias = "mount")]
    Resume(TargetArgs),

    /// Checkpoint an active workspace and fork a parallel CoW child off its exact state
    Fork {
        /// Source workspace (`name`, `repo/name`, or omit when inside a workspace)
        source: Option<String>,

        /// Name / branch for the forked child workspace
        #[arg(short, long)]
        name: Option<String>,

        /// Disambiguate repository when workspace name exists in multiple repos
        #[arg(short, long)]
        repo: Option<String>,
    },

    /// Push a workspace's HEAD to `<remote>/<branch>` so it is safely published before burning
    Push {
        /// Workspace to push (inferred from current directory if omitted)
        target: Option<String>,

        /// Remote branch name to push to (defaults to current branch, workspace branch, or workspace ID)
        #[arg(short, long)]
        branch: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,

        /// Pass `--force-with-lease` to `git push`
        #[arg(long)]
        force_with_lease: bool,
    },

    /// Tear down a workspace, eject its shadow mount, and reclaim its delta file
    #[command(visible_alias = "rm")]
    Burn {
        /// Workspace to burn (`name`, `repo/name`, path, or omit when inside a workspace)
        target: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,

        /// Discard uncommitted changes, unpushed commits, and terminate open processes
        #[arg(short, long)]
        force: bool,

        /// Fetch workspace HEAD into a local branch in the host repo before burning
        #[arg(long)]
        save: Option<String>,

        /// Burn all active workspaces in the current (or `-r`) repository
        #[arg(long, conflicts_with_all = ["target", "save", "all_repos"])]
        all: bool,

        /// Burn all active workspaces across EVERY registered repository
        #[arg(long, conflicts_with_all = ["target", "save", "repo", "all"])]
        all_repos: bool,
    },

    /// Refresh a repo's base image from remote via a zero-downtime stacked shadow layer
    Sync {
        /// Target repository (inferred from current directory if omitted)
        #[arg(short, long)]
        repo: Option<String>,

        /// Sync all initialized repositories
        #[arg(long, conflicts_with = "repo")]
        all: bool,

        /// Override branch to sync
        #[arg(short, long, conflicts_with = "all")]
        branch: Option<String>,

        /// Skip automatic compaction even if stack depth hits `max_sync_depth`
        #[arg(long)]
        no_compact: bool,

        /// Re-run warm hook even if commit SHA has not changed
        #[arg(long)]
        force_warm: bool,
    },

    /// List active workspaces across all repos (with branch, slot, delta size, git status, and age)
    #[command(visible_alias = "list")]
    Ls {
        /// Filter by repository name
        #[arg(short, long)]
        repo: Option<String>,

        /// Skip per-workspace Git status checks for instant listing on huge monorepos
        #[arg(long)]
        fast: bool,
    },

    /// Manage initialized repositories
    Repos {
        #[command(subcommand)]
        action: Option<ReposAction>,
    },

    /// Print the mount path of a workspace (for scripting or `cd "$(bayou path <ws>)"`)
    Path {
        #[command(flatten)]
        ws: TargetArgs,

        /// Print the workspace's host repository path instead of its mount path
        #[arg(long, conflicts_with = "repo_name")]
        host: bool,

        /// Print the workspace's registered bayou repository name instead of its mount path
        #[arg(long, conflicts_with = "host")]
        repo_name: bool,
    },

    /// Print deterministic slot environment variables (`BAYOU_SLOT`, `BAYOU_PORT`, custom templates)
    Env {
        #[command(flatten)]
        ws: TargetArgs,

        /// Shell syntax to emit (`zsh`/`bash` POSIX `export` by default, or `fish` `set -gx`)
        #[arg(long)]
        shell: Option<ShellKind>,
    },

    /// Sweep orphaned shadow files and old base generations (preserves unmounted workspaces by default)
    Gc {
        /// Show what would be removed without deleting anything
        #[arg(long)]
        dry_run: bool,

        /// Also discard unmounted workspaces whose shadow files still exist on disk (DESTRUCTIVE)
        #[arg(long)]
        prune_unmounted: bool,
    },

    /// Check macOS 26+ ASIF support, storage footprint, and state health
    Doctor,

    /// Print shell helper functions (`eval "$(bayou shell-init zsh)"`) for `bayou go`, `cd`, and safe `burn`
    ShellInit {
        /// Target shell
        shell: ShellKind,
    },

    /// Drop-in hooks for AI coding harnesses (Claude Code WorktreeCreate / WorktreeRemove)
    Hook {
        #[command(subcommand)]
        hook: HookCommand,
    },

    /// Internal helper used by `bayou shell-init` to plan CWD exit before burning
    #[command(name = "__burn-plan", hide = true)]
    BurnPlan {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ReposAction {
    /// List all initialized repositories
    Ls,
    /// Unregister a repository and delete its base image and shadow store
    #[command(visible_alias = "rm")]
    Remove {
        /// Repository name
        name: String,

        /// Also burn any active workspaces belonging to this repository
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ShellKind {
    Zsh,
    Bash,
    Fish,
}

#[derive(Debug, Subcommand)]
pub enum HookCommand {
    /// Handle Claude Code `WorktreeCreate` hook (reads JSON on stdin, prints mount path on stdout)
    ClaudeCreate {
        /// Explicit repository override
        #[arg(short, long)]
        repo: Option<String>,
    },
    /// Handle Claude Code `WorktreeRemove` hook (reads JSON on stdin, burns matching workspace)
    ClaudeRemove {
        /// Force-burn even if uncommitted or unpushed changes remain
        #[arg(short, long)]
        force: bool,
    },
}

#[derive(Debug, Default, Deserialize)]
struct ClaudeHookPayload {
    name: Option<String>,
    cwd: Option<PathBuf>,
    worktree_path: Option<PathBuf>,
    path: Option<PathBuf>,
}

fn emit_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn emit_error_json(kind: &str, message: &str) {
    let body = serde_json::json!({ "error": { "kind": kind, "message": message } });
    println!(
        "{}",
        serde_json::to_string_pretty(&body).unwrap_or_default()
    );
}

fn finish<T: Serialize>(
    value: &T,
    json: bool,
    quiet: bool,
    human: impl FnOnce(),
) -> anyhow::Result<ExitCode> {
    if json {
        emit_json(value)?;
    } else if !quiet {
        human();
    }
    Ok(ExitCode::SUCCESS)
}

fn emit_workspace_result(
    res: &CreateWorkspaceResult,
    json: bool,
    quiet: bool,
    summary: impl FnOnce() -> String,
) -> anyhow::Result<ExitCode> {
    if json {
        emit_json(res)?;
    } else {
        println!("{}", res.workspace.mount_point.display());
        if !quiet && io::stderr().is_terminal() {
            eprintln!("{}", summary());
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub fn run() -> ExitCode {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let wants_json = argv_requests_json(&args);
    let cli = match Cli::try_parse_from(&args) {
        Ok(cli) => cli,
        Err(err) => {
            if !err.use_stderr() {
                let _ = err.print();
                return ExitCode::SUCCESS;
            }
            if wants_json {
                emit_error_json("invalid_input", err.to_string().trim());
            } else {
                let _ = err.print();
            }
            return ExitCode::from(2);
        }
    };
    let json = cli.json;
    match execute(cli) {
        Ok(code) => code,
        Err(err) => {
            let (kind, code) = match err.downcast_ref::<BayouError>() {
                Some(be) => (be.kind(), be.exit_code()),
                None => ("error", ExitCode::FAILURE),
            };
            if json {
                emit_error_json(kind, &err.to_string());
            } else {
                eprintln!("error: {err}");
            }
            code
        }
    }
}

fn argv_requests_json(args: &[std::ffi::OsString]) -> bool {
    args.iter()
        .skip(1)
        .take_while(|a| *a != "--")
        .any(|a| a == "--json")
}

fn execute(cli: Cli) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let engine = BayouEngine::new(BayouPaths::resolve()?, backend::default_backend());
    let (json, quiet) = (cli.json, cli.quiet);

    match cli.command {
        Commands::Init {
            path,
            name,
            size,
            warm_cmd,
            remote,
        } => {
            let res = engine.init_repo(InitOptions {
                repo_path: path,
                name,
                size,
                warm_cmd,
                remote,
            })?;
            finish(&res, json, quiet, || {
                let head = res
                    .repo
                    .active_generation()
                    .map_or("", |g| g.head_commit.as_str());
                eprintln!(
                    "Initialized '{}' ({} base, HEAD {}, branch {})",
                    res.repo.name,
                    format_bytes(res.base_bytes),
                    short_sha(head),
                    res.repo.base_branch
                );
            })
        }

        Commands::New(spawn) => {
            let res = engine.create_workspace(CreateWorkspaceOptions {
                repo: spawn.repo,
                cwd,
                name: spawn.name,
                git_ref: spawn.git_ref,
                owner_pid: None,
            })?;
            emit_workspace_result(&res, json, quiet, || {
                let branch = res
                    .workspace
                    .branch
                    .as_deref()
                    .map(|b| format!(", branch {b}"))
                    .unwrap_or_default();
                format!(
                    "Spawned {} (slot {}, port {}{branch})",
                    res.workspace.key(),
                    res.workspace.slot,
                    res.env.port
                )
            })
        }

        Commands::Go(_) | Commands::Cd(_) => Err(BayouError::InvalidInput(
            "`bayou go` and `bayou cd` modify your shell directory and require shell integration.\nAdd `eval \"$(bayou shell-init zsh)\"` (or bash/fish) to your shell rc, or use `cd \"$(bayou new)\"`."
                .to_string(),
        )
        .into()),

        Commands::Run { spawn, force, cmd } => {
            let res = engine.run_in_workspace(RunOptions {
                repo: spawn.repo,
                cwd,
                name: spawn.name,
                git_ref: spawn.git_ref,
                command: cmd,
                force_burn: force,
                redirect_child_stdout_to_stderr: json,
            })?;
            if json {
                emit_json(&res)?;
            } else if !res.burned
                && !quiet
                && let Some(reason) = &res.kept_reason
            {
                eprintln!(
                    "Kept {} at {} ({reason}). Run `bayou push {}` or `bayou burn {} --force` when done.",
                    res.workspace_key,
                    res.mount_point.display(),
                    res.workspace_key,
                    res.workspace_key
                );
            }
            Ok(ExitCode::from(
                u8::try_from(res.exit_code.clamp(0, 255)).unwrap_or(1),
            ))
        }

        Commands::Resume(ws) => {
            let res = engine.resume_workspace(ws.target.as_deref(), ws.repo.as_deref(), &cwd)?;
            emit_workspace_result(&res, json, quiet, || {
                format!(
                    "Resumed {} at {}",
                    res.workspace.key(),
                    res.workspace.mount_point.display()
                )
            })
        }

        Commands::Fork { source, name, repo } => {
            let res = engine.fork_workspace(ForkOptions {
                source,
                repo,
                cwd,
                new_name: name,
            })?;
            emit_workspace_result(&res, json, quiet, || {
                format!(
                    "Forked {} (slot {}, port {})",
                    res.workspace.key(),
                    res.workspace.slot,
                    res.env.port
                )
            })
        }

        Commands::Push {
            target,
            branch,
            repo,
            force_with_lease,
        } => {
            let res = engine.push_workspace(PushOptions {
                target,
                repo,
                cwd,
                branch,
                force_with_lease,
            })?;
            finish(&res, json, quiet, || {
                eprintln!(
                    "Pushed {} -> {}/{} ({})",
                    res.workspace_key,
                    res.remote,
                    res.branch,
                    short_sha(&res.commit_sha)
                );
                if let Some(ref hint) = res.pr_hint {
                    eprintln!("  PR: {hint}");
                }
            })
        }

        Commands::Burn {
            target,
            repo,
            force,
            save,
            all,
            all_repos,
        } => {
            if all || all_repos {
                let repo_scope = if all_repos {
                    None
                } else {
                    let state = engine.store().load_readonly()?;
                    Some(resolve_repo_name(&state, repo.as_deref(), &cwd)?)
                };
                let res = engine.burn_all(repo_scope.as_deref(), force)?;
                let _ = finish(&res, json, quiet, || {
                    let reclaimed: u64 = res.burned.iter().map(|b| b.reclaimed_bytes).sum();
                    eprintln!(
                        "Burned {} workspace(s), reclaimed {}",
                        res.burned.len(),
                        format_bytes(reclaimed)
                    );
                    for s in &res.skipped {
                        eprintln!("  kept {} ({})", s.workspace_key, s.reason);
                    }
                })?;
                return Ok(if res.skipped.is_empty() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(3)
                });
            }

            let res = engine.burn_workspace(BurnOptions {
                target,
                repo,
                cwd,
                force,
                save_branch: save,
                ..Default::default()
            })?;
            finish(&res, json, quiet, || {
                let saved = res
                    .saved_branch
                    .as_deref()
                    .map(|b| format!(" (saved to branch '{b}')"))
                    .unwrap_or_default();
                eprintln!(
                    "Burned {}{saved} - reclaimed {}",
                    res.workspace_key,
                    format_bytes(res.reclaimed_bytes)
                );
            })
        }

        Commands::Sync {
            repo,
            all,
            branch,
            no_compact,
            force_warm,
        } => {
            if all {
                let results = engine.sync_all(no_compact, force_warm)?;
                finish(&results, json, quiet, || {
                    results.iter().for_each(print_sync_summary);
                })
            } else {
                let res = engine.sync_repo(SyncOptions {
                    repo,
                    cwd,
                    branch,
                    no_compact,
                    force_warm,
                })?;
                finish(&res, json, quiet, || print_sync_summary(&res))
            }
        }

        Commands::Ls { repo, fast } => {
            let views = engine.list_workspaces(repo.as_deref(), fast)?;
            if json {
                emit_json(&views)?;
            } else if views.is_empty() {
                if !quiet {
                    eprintln!("No active workspaces. Run `bayou new` inside an initialized repo.");
                }
            } else {
                println!(
                    "{:<24} {:<16} {:<5} {:<6} {:<10} {:<24} {:<6} MOUNT",
                    "WORKSPACE", "BRANCH", "SLOT", "PORT", "DELTA", "STATUS", "AGE"
                );
                for ws in &views {
                    let branch = ws.branch.as_deref().unwrap_or("(detached)");
                    let status = if let Some(ref err) = ws.git_error {
                        format!("status error: {}", truncate(err, 18))
                    } else if !ws.mounted {
                        "unmounted (resume)".to_string()
                    } else if let Some(ref st) = ws.git_status {
                        st.unsaved_reason().unwrap_or_else(|| "clean".to_string())
                    } else {
                        "mounted".to_string()
                    };
                    println!(
                        "{:<24} {:<16} {:<5} {:<6} {:<10} {:<24} {:<6} {}",
                        ws.key,
                        truncate(branch, 16),
                        ws.slot,
                        ws.port,
                        format_bytes(ws.shadow_bytes),
                        status,
                        format_age(ws.age_secs),
                        ws.mount_point.display()
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Repos { action } => match action.unwrap_or(ReposAction::Ls) {
            ReposAction::Ls => {
                let repos = engine.list_repos()?;
                if json {
                    emit_json(&repos)?;
                } else if repos.is_empty() {
                    if !quiet {
                        eprintln!(
                            "No initialized repositories. Run `bayou init` inside a Git repo."
                        );
                    }
                } else {
                    println!(
                        "{:<20} {:<12} {:<9} {:<7} {:<10} {:<7} HOST PATH",
                        "REPO", "BRANCH", "HEAD", "LAYERS", "BASE", "ACTIVE"
                    );
                    for r in &repos {
                        println!(
                            "{:<20} {:<12} {:<9} {:<7} {:<10} {:<7} {}",
                            r.name,
                            r.base_branch,
                            short_sha(&r.head_commit),
                            r.sync_depth,
                            format_bytes(r.base_bytes),
                            r.active_workspaces,
                            r.host_path.display()
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            ReposAction::Remove { name, force } => {
                let res = engine.remove_repo(&name, force)?;
                finish(&res, json, quiet, || {
                    eprintln!(
                        "Removed repo '{}' (burned {} workspace(s), reclaimed {})",
                        res.repo,
                        res.burned_workspaces,
                        format_bytes(res.reclaimed_bytes)
                    );
                })
            }
        },

        Commands::Path {
            ws,
            host,
            repo_name,
        } => {
            let (rec, _, host_path) =
                engine.workspace_env(ws.target.as_deref(), ws.repo.as_deref(), &cwd)?;
            if json {
                emit_json(&serde_json::json!({
                    "workspace": rec.key(),
                    "repo": rec.repo,
                    "mount_point": rec.mount_point,
                    "host_path": host_path,
                }))?;
            } else if host {
                println!("{}", host_path.display());
            } else if repo_name {
                println!("{}", rec.repo);
            } else {
                println!("{}", rec.mount_point.display());
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Env { ws, shell } => {
            let (_ws, env, _) =
                engine.workspace_env(ws.target.as_deref(), ws.repo.as_deref(), &cwd)?;
            if json {
                emit_json(&env)?;
            } else {
                let emit_var = |k: &str, v: &str| match shell {
                    Some(ShellKind::Fish) => println!("set -gx {k} {};", fish_quote(v)),
                    _ => println!("export {k}={}", shell_quote(v)),
                };
                let mut exported_keys = Vec::with_capacity(env.vars.len() + 1);
                for (k, v) in &env.vars {
                    if !config::is_valid_shell_ident(k) {
                        return Err(BayouError::Config(format!(
                            "refusing to export unsafe shell identifier '{k}'"
                        ))
                        .into());
                    }
                    exported_keys.push(k.as_str());
                    emit_var(k, v);
                }
                exported_keys.push("BAYOU_EXPORTED_VARS");
                emit_var("BAYOU_EXPORTED_VARS", &exported_keys.join(" "));
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Gc {
            dry_run,
            prune_unmounted,
        } => {
            let res = engine.gc(dry_run, prune_unmounted)?;
            finish(&res, json, quiet, || {
                let verb = if dry_run { "Would reclaim" } else { "Reclaimed" };
                eprintln!(
                    "{verb} {} ({} stale workspace(s), {} old generation(s), {} orphan file(s))",
                    format_bytes(res.reclaimed_bytes),
                    res.stale_workspaces_removed.len(),
                    res.old_generations_removed,
                    res.orphan_files_removed.len()
                );
                if !res.unmounted_workspaces_preserved.is_empty() {
                    eprintln!(
                        "Preserved {} unmounted workspace(s) with shadow data intact: {} (run `bayou resume <ws>` or `bayou gc --prune-unmounted`)",
                        res.unmounted_workspaces_preserved.len(),
                        res.unmounted_workspaces_preserved.join(", ")
                    );
                }
            })
        }

        Commands::Doctor => {
            let report = engine.doctor()?;
            if json {
                emit_json(&report)?;
            } else {
                println!(
                    "Platform:   {} ({})",
                    if report.platform_ok { "OK" } else { "UNSUPPORTED" },
                    report.platform_detail
                );
                println!("Home:       {}", report.bayou_home.display());
                println!(
                    "Config:     {} ({})",
                    report.config_path.display(),
                    if report.config_exists { "found" } else { "using defaults" }
                );
                println!(
                    "Tracked:    {} repo(s), {} active workspace(s)",
                    report.repo_count, report.workspace_count
                );
                println!("Disk usage: {}", format_bytes(report.total_disk_bytes));
                if !report.unmounted_workspaces.is_empty() {
                    println!(
                        "Unmounted:  {} workspace(s) ({}) - run `bayou resume <ws>` to remount or `bayou burn <ws> --force` to discard",
                        report.unmounted_workspaces.len(),
                        report.unmounted_workspaces.join(", ")
                    );
                }
                if report.orphan_files > 0 {
                    println!(
                        "Orphans:    {} unreferenced file(s) - run `bayou gc`",
                        report.orphan_files
                    );
                }
            }
            Ok(if report.platform_ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(5)
            })
        }

        Commands::ShellInit { shell } => {
            print!("{}", shell_init_script(shell));
            Ok(ExitCode::SUCCESS)
        }

        Commands::Hook { hook } => match hook {
            HookCommand::ClaudeCreate { repo } => {
                let payload = read_strict_stdin_json(false)?;
                let res = engine.create_workspace(CreateWorkspaceOptions {
                    repo,
                    cwd: payload.cwd.unwrap_or(cwd),
                    name: payload.name,
                    git_ref: None,
                    owner_pid: None,
                })?;
                // Claude Code WorktreeCreate expects ONLY the workspace path on stdout.
                println!("{}", res.workspace.mount_point.display());
                Ok(ExitCode::SUCCESS)
            }
            HookCommand::ClaudeRemove { force } => {
                let payload = read_strict_stdin_json(true)?;
                let target = payload
                    .worktree_path
                    .or(payload.path)
                    .map(|p| p.to_string_lossy().into_owned())
                    .or(payload.name)
                    .ok_or_else(|| {
                        BayouError::InvalidInput(
                            "claude-remove hook payload must specify `worktree_path`, `path`, or `name`"
                                .to_string(),
                        )
                    })?;
                match engine.burn_workspace(BurnOptions {
                    target: Some(target),
                    cwd: payload.cwd.unwrap_or(cwd),
                    force,
                    ..Default::default()
                }) {
                    Ok(_) | Err(BayouError::WorkspaceNotFound(_)) => Ok(ExitCode::SUCCESS),
                    Err(
                        BayouError::DirtyWorkspace { name, reason, .. }
                        | BayouError::BusyWorkspace {
                            name,
                            detail: reason,
                        },
                    ) => {
                        eprintln!(
                            "bayou: keeping workspace '{name}' ({reason}); run `bayou burn {name} --force` to discard"
                        );
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(err) => Err(err.into()),
                }
            }
        },

        Commands::BurnPlan { args } => run_burn_plan(&engine, &cwd, &args),
    }
}

/// If `cwd` is inside a workspace targeted by a `bayou burn` invocation, write NUL-delimited
/// `[host_dir, rewritten_argv...]` to stdout and exit 0 so shell integration can `cd` out first.
fn run_burn_plan<B: StorageBackend>(
    engine: &BayouEngine<B>,
    cwd: &Path,
    raw_args: &[String],
) -> anyhow::Result<ExitCode> {
    let state = engine.store().load_readonly()?;
    let Ok(cur_key) = resolve_workspace_key(&state, None, None, cwd) else {
        return Ok(ExitCode::FAILURE);
    };
    let Some(cur_ws) = state.workspaces.get(&cur_key) else {
        return Ok(ExitCode::FAILURE);
    };
    let Ok(parsed) =
        Cli::try_parse_from(std::iter::once("bayou").chain(raw_args.iter().map(String::as_str)))
    else {
        return Ok(ExitCode::FAILURE);
    };
    let Commands::Burn {
        target,
        repo,
        force,
        save,
        all,
        all_repos,
    } = parsed.command
    else {
        return Ok(ExitCode::FAILURE);
    };
    let burning_current = if all_repos {
        true
    } else if all {
        resolve_repo_name(&state, repo.as_deref(), cwd)
            .ok()
            .as_deref()
            == Some(cur_ws.repo.as_str())
    } else {
        resolve_workspace_key(&state, target.as_deref(), repo.as_deref(), cwd)
            .ok()
            .as_deref()
            == Some(cur_key.as_str())
    };
    if !burning_current {
        return Ok(ExitCode::FAILURE);
    }

    let host_dir = state
        .repos
        .get(&cur_ws.repo)
        .map(|r| r.host_path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut out = vec![host_dir];
    if parsed.json {
        out.push("--json".into());
    }
    if parsed.quiet {
        out.push("--quiet".into());
    }
    out.push("burn".into());
    if force {
        out.push("--force".into());
    }
    if all_repos {
        out.push("--all-repos".into());
    } else if all {
        out.extend(["--all".into(), "-r".into(), cur_ws.repo.clone()]);
    } else {
        if let Some(branch) = save {
            out.push(format!("--save={branch}"));
        }
        out.push("--".into());
        out.push(cur_key);
    }
    let mut stdout = io::stdout().lock();
    for part in out {
        stdout.write_all(part.as_bytes())?;
        stdout.write_all(b"\0")?;
    }
    Ok(ExitCode::SUCCESS)
}

fn print_sync_summary(res: &crate::engine::SyncResult) {
    if !res.updated {
        eprintln!(
            "'{}' already up to date ({} @ {})",
            res.repo,
            res.branch,
            short_sha(&res.new_commit)
        );
    } else {
        let compact_note = if res.compacted {
            format!(
                ", compacted base, reclaimed {}",
                format_bytes(res.reclaimed_bytes)
            )
        } else {
            format!(", {} stacked layer(s)", res.sync_depth)
        };
        eprintln!(
            "Synced '{}' ({} -> {}{compact_note})",
            res.repo,
            short_sha(&res.prev_commit),
            short_sha(&res.new_commit)
        );
    }
}

fn read_strict_stdin_json(require_non_empty: bool) -> Result<ClaudeHookPayload, BayouError> {
    let mut buf = String::new();
    if !io::stdin().is_terminal() {
        io::stdin().read_to_string(&mut buf)?;
    }
    if buf.trim().is_empty() {
        return if require_non_empty {
            Err(BayouError::InvalidInput(
                "expected hook JSON payload on stdin".to_string(),
            ))
        } else {
            Ok(ClaudeHookPayload::default())
        };
    }
    serde_json::from_str(&buf)
        .map_err(|e| BayouError::InvalidInput(format!("malformed hook JSON payload on stdin: {e}")))
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

pub fn format_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('~');
        out
    }
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn fish_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

fn shell_init_script(shell: ShellKind) -> &'static str {
    match shell {
        ShellKind::Zsh | ShellKind::Bash => {
            r#"# Bayou shell integration - add `eval "$(bayou shell-init zsh)"` to your rc file
_bayou_unset_env() {
  local _k _vars="${BAYOU_EXPORTED_VARS:-}"
  while [ -n "$_vars" ]; do
    _k="${_vars%% *}"
    unset "$_k"
    case "$_vars" in *" "*) _vars="${_vars#* }" ;; *) _vars="" ;; esac
  done
}

bayou() {
  local sub="" seen_sub=0 has_json=0 arg
  local pre_args=() post_args=()
  for arg in "$@"; do
    [ "$arg" = "--json" ] && has_json=1
    if [ "$seen_sub" -eq 0 ]; then
      case "$arg" in
        -q|--quiet|--json) pre_args+=("$arg") ;;
        *) sub="$arg"; seen_sub=1 ;;
      esac
    else
      post_args+=("$arg")
    fi
  done

  if [ "$sub" = "cd" ] || [ "$sub" = "go" ]; then
    if [ "$has_json" -eq 1 ]; then
      printf '{"error":{"kind":"invalid_input","message":"--json is not supported with `bayou %s` (use `bayou --json new` or `bayou --json path` instead)"}}\n' "$sub"
      return 2
    fi
    local action="path" target env_script
    [ "$sub" = "go" ] && action="new"
    target="$(command bayou ${pre_args[@]+"${pre_args[@]}"} "$action" ${post_args[@]+"${post_args[@]}"})" || return $?
    env_script="$(command bayou env "$target")" || return $?
    cd "$target" || return $?
    _bayou_unset_env
    eval "$env_script"
    return 0
  fi

  if [ "$sub" = "burn" ] || [ "$sub" = "rm" ]; then
    local cur_pwd="$PWD" host_dir="" item
    local plan=()
    {
      if IFS= read -r -d '' host_dir; then
        while IFS= read -r -d '' item; do plan+=("$item"); done
      fi
    } < <(command bayou __burn-plan -- "$@" 2>/dev/null)
    if [ "${#plan[@]}" -gt 0 ]; then
      cd "${host_dir:-$HOME}" || return $?
      command bayou "${plan[@]}"
      local rc=$?
      if [ "$rc" -eq 0 ] || [ ! -d "$cur_pwd" ]; then
        _bayou_unset_env
      else
        cd "$cur_pwd" || true
      fi
      return $rc
    fi
  fi

  command bayou "$@"
}
"#
        }
        ShellKind::Fish => {
            r#"# Bayou shell integration - add `bayou shell-init fish | source` to config.fish
function _bayou_unset_env
  if set -q BAYOU_EXPORTED_VARS
    for _k in (string split ' ' -- $BAYOU_EXPORTED_VARS)
      test -n "$_k"; and set -e $_k
    end
  end
end

function bayou
  set -l sub ""
  set -l pre_args
  set -l post_args
  set -l seen_sub 0
  set -l has_json 0
  for arg in $argv
    test "$arg" = "--json"; and set has_json 1
    if test $seen_sub -eq 0
      switch $arg
        case -q --quiet --json
          set -a pre_args $arg
        case '*'
          set sub $arg
          set seen_sub 1
      end
    else
      set -a post_args $arg
    end
  end

  if test "$sub" = "cd"; or test "$sub" = "go"
    if test $has_json -eq 1
      printf '{"error":{"kind":"invalid_input","message":"--json is not supported with `bayou %s` (use `bayou --json new` or `bayou --json path` instead)"}}\n' "$sub"
      return 2
    end
    set -l action (test "$sub" = "go"; and echo new; or echo path)
    set -l target (command bayou $pre_args $action $post_args); or return $status
    set -l env_lines (command bayou env --shell fish $target); or return $status
    cd $target; or return $status
    _bayou_unset_env
    printf '%s\n' $env_lines | source; or return $status
    return 0
  end

  if test "$sub" = "burn"; or test "$sub" = "rm"
    set -l cur_pwd $PWD
    set -l plan (command bayou __burn-plan -- $argv 2>/dev/null | string split0)
    if test (count $plan) -ge 2
      set -l host_dir $plan[1]
      cd (test -n "$host_dir"; and echo $host_dir; or echo $HOME); or return $status
      command bayou $plan[2..-1]
      set -l rc $status
      if test $rc -eq 0; or not test -d "$cur_pwd"
        _bayou_unset_env
      else
        cd $cur_pwd
      end
      return $rc
    end
  end

  command bayou $argv
end
"#
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parses_consistent_positional_workflows() {
        let c = Cli::try_parse_from(["bayou", "new", "feat/login", "--ref", "HEAD~1"]).unwrap();
        assert!(matches!(
            c.command,
            Commands::New(SpawnArgs { name: Some(_), .. })
        ));

        let c = Cli::try_parse_from([
            "bayou", "run", "task-1", "-r", "mono", "--force", "--", "claude",
        ])
        .unwrap();
        assert!(matches!(
            c.command,
            Commands::Run {
                spawn: SpawnArgs { name: Some(_), .. },
                force: true,
                ..
            }
        ));

        let c = Cli::try_parse_from(["bayou", "push", "fix-a", "-b", "feat/fix-a"]).unwrap();
        assert!(matches!(
            c.command,
            Commands::Push {
                target: Some(_),
                branch: Some(_),
                ..
            }
        ));

        let c = Cli::try_parse_from(["bayou", "resume", "fix-a"]).unwrap();
        assert!(matches!(
            c.command,
            Commands::Resume(TargetArgs {
                target: Some(_),
                ..
            })
        ));

        let c = Cli::try_parse_from(["bayou", "--json", "ls", "--fast"]).unwrap();
        assert!(c.json && matches!(c.command, Commands::Ls { fast: true, .. }));

        let c = Cli::try_parse_from(["bayou", "burn", "--all-repos", "--force"]).unwrap();
        assert!(matches!(
            c.command,
            Commands::Burn {
                all_repos: true,
                force: true,
                ..
            }
        ));

        let c = Cli::try_parse_from(["bayou", "gc", "--prune-unmounted"]).unwrap();
        assert!(matches!(
            c.command,
            Commands::Gc {
                prune_unmounted: true,
                ..
            }
        ));

        assert!(Cli::try_parse_from(["bayou", "sync", "--all", "--branch", "main"]).is_err());

        let c = Cli::try_parse_from(["bayou", "path", "--host"]).unwrap();
        assert!(matches!(c.command, Commands::Path { host: true, .. }));

        let c = Cli::try_parse_from(["bayou", "__burn-plan", "--", "--json", "burn", "--force"])
            .unwrap();
        assert!(!c.json);
        assert!(matches!(
            c.command,
            Commands::BurnPlan { ref args } if args == &["--json", "burn", "--force"]
        ));
    }

    #[test]
    fn format_helpers_output_clean_strings() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(8 * 1024 * 1024), "8.0 MiB");
        assert_eq!(format_age(45), "45s");
        assert_eq!(format_age(7200), "2h");
        assert_eq!(fish_quote(r"a'b\c"), r"'a\'b\\c'");
        assert!(argv_requests_json(&[
            "bayou".into(),
            "--json".into(),
            "ls".into(),
        ]));
        assert!(!argv_requests_json(&[
            "bayou".into(),
            "run".into(),
            "--".into(),
            "cmd".into(),
            "--json".into(),
        ]));
    }
}
