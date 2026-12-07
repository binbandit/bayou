use std::io::{self, IsTerminal, Read};
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use serde::Deserialize;

use crate::backend;
use crate::config;
use crate::engine::{
    BayouEngine, BurnOptions, CreateWorkspaceOptions, ForkOptions, InitOptions, PushOptions,
    RunOptions, SyncOptions, resolve_repo_name,
};
use crate::error::BayouError;
use crate::paths::BayouPaths;

#[derive(Debug, Parser)]
#[command(
    name = "bayou",
    version,
    about = "O(1) copy-on-write ephemeral Git workspaces powered by macOS ASIF shadow layers",
    long_about = "Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents.\n\nKeep 1 warm base image per repo, spawn isolated native-APFS shadow workspaces in ~650ms (~8 MiB delta), push straight to a PR branch, and burn in <1ms."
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
    New {
        /// Optional workspace / branch name (e.g. `feat/login`; auto-generated `ws-N` if omitted)
        name: Option<String>,

        /// Target repository (inferred from current directory if omitted)
        #[arg(short, long)]
        repo: Option<String>,

        /// Starting Git ref/commit/branch (defaults to base image HEAD)
        #[arg(long = "ref")]
        git_ref: Option<String>,
    },

    /// Spawn a new workspace, export its slot env, and cd into it (requires `bayou shell-init`)
    Go {
        /// Optional workspace / branch name
        name: Option<String>,

        /// Target repository
        #[arg(short, long)]
        repo: Option<String>,

        /// Starting Git ref/commit/branch
        #[arg(long = "ref")]
        git_ref: Option<String>,
    },

    /// Change directory into an existing workspace and load its slot env (requires `bayou shell-init`)
    Cd {
        /// Workspace name, branch, or `repo/name`
        target: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,
    },

    /// Spawn a workspace, run a command or agent inside it, and burn cleanly on exit
    Run {
        /// Optional workspace / branch name
        name: Option<String>,

        /// Target repository (inferred from current directory if omitted)
        #[arg(short, long)]
        repo: Option<String>,

        /// Starting Git ref/commit/branch
        #[arg(long = "ref")]
        git_ref: Option<String>,

        /// Burn the workspace even if uncommitted changes, unpushed commits, or stray processes remain
        #[arg(short, long)]
        force: bool,

        /// Command and arguments to execute inside the workspace (after `--`)
        #[arg(required = true, last = true)]
        cmd: Vec<String>,
    },

    /// Re-attach an unmounted workspace (e.g. after reboot) without losing its shadow delta
    #[command(visible_alias = "mount")]
    Resume {
        /// Workspace name, `repo/name`, or omit when inside a workspace path
        target: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,
    },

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
        /// Workspace name, branch, or `repo/name` (inferred from CWD if omitted)
        target: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,

        /// Print the workspace's host repository path instead of its mount path
        #[arg(long, conflicts_with = "repo_name")]
        host: bool,

        /// Print the workspace's registered bayou repository name instead of its mount path
        #[arg(long, conflicts_with = "host")]
        repo_name: bool,
    },

    /// Print deterministic slot environment variables (`BAYOU_SLOT`, `BAYOU_PORT`, custom templates)
    Env {
        /// Workspace name, branch, or `repo/name` (inferred from CWD if omitted)
        target: Option<String>,

        /// Disambiguate repository
        #[arg(short, long)]
        repo: Option<String>,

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
                let body = serde_json::json!({
                    "error": {
                        "kind": "invalid_input",
                        "message": err.to_string().trim(),
                    }
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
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
                let body = serde_json::json!({
                    "error": {
                        "kind": kind,
                        "message": err.to_string(),
                    }
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&body).unwrap_or_default()
                );
            } else {
                eprintln!("error: {err}");
            }
            code
        }
    }
}

fn argv_requests_json(args: &[std::ffi::OsString]) -> bool {
    for arg in args.iter().skip(1) {
        if arg == "--" {
            break;
        }
        if arg == "--json" {
            return true;
        }
    }
    false
}

fn execute(cli: Cli) -> anyhow::Result<ExitCode> {
    let cwd = std::env::current_dir()?;
    let paths = BayouPaths::resolve()?;
    let engine = BayouEngine::new(paths, backend::default_backend());
    let json = cli.json;
    let quiet = cli.quiet;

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
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if !quiet {
                eprintln!(
                    "Initialized '{}' ({} base, HEAD {}, branch {})",
                    res.repo.name,
                    format_bytes(res.base_bytes),
                    short_sha(
                        res.repo
                            .active_generation()
                            .map(|g| g.head_commit.as_str())
                            .unwrap_or("")
                    ),
                    res.repo.base_branch
                );
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::New {
            name,
            repo,
            git_ref,
        } => {
            let res = engine.create_workspace(CreateWorkspaceOptions {
                repo,
                cwd,
                name,
                git_ref,
                owner_pid: None,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.workspace.mount_point.display());
                if !quiet && io::stderr().is_terminal() {
                    let branch_info = res
                        .workspace
                        .branch
                        .as_deref()
                        .map(|b| format!(", branch {b}"))
                        .unwrap_or_default();
                    eprintln!(
                        "Spawned {} (slot {}, port {}{branch_info})",
                        res.workspace.key(),
                        res.workspace.slot,
                        res.env.port
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Go { .. } | Commands::Cd { .. } => Err(BayouError::InvalidInput(
            "`bayou go` and `bayou cd` modify your shell directory and require shell integration.\nAdd `eval \"$(bayou shell-init zsh)\"` (or bash/fish) to your shell rc, or use `cd \"$(bayou new)\"`."
                .to_string(),
        )
        .into()),

        Commands::Run {
            name,
            repo,
            git_ref,
            force,
            cmd,
        } => {
            let res = engine.run_in_workspace(RunOptions {
                repo,
                cwd,
                name,
                git_ref,
                command: cmd,
                force_burn: force,
                redirect_child_stdout_to_stderr: json,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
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

        Commands::Resume { target, repo } => {
            let res = engine.resume_workspace(target.as_deref(), repo.as_deref(), &cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.workspace.mount_point.display());
                if !quiet && io::stderr().is_terminal() {
                    eprintln!(
                        "Resumed {} at {}",
                        res.workspace.key(),
                        res.workspace.mount_point.display()
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Fork { source, name, repo } => {
            let res = engine.fork_workspace(ForkOptions {
                source,
                repo,
                cwd,
                new_name: name,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else {
                println!("{}", res.workspace.mount_point.display());
                if !quiet && io::stderr().is_terminal() {
                    eprintln!(
                        "Forked {} (slot {}, port {})",
                        res.workspace.key(),
                        res.workspace.slot,
                        res.env.port
                    );
                }
            }
            Ok(ExitCode::SUCCESS)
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
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if !quiet {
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
            }
            Ok(ExitCode::SUCCESS)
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
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else if !quiet {
                    let reclaimed: u64 = res.burned.iter().map(|b| b.reclaimed_bytes).sum();
                    eprintln!(
                        "Burned {} workspace(s), reclaimed {}",
                        res.burned.len(),
                        format_bytes(reclaimed)
                    );
                    for s in &res.skipped {
                        eprintln!("  kept {} ({})", s.workspace_key, s.reason);
                    }
                }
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
                expected_instance_id: None,
            })?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if !quiet {
                let saved_note = res
                    .saved_branch
                    .as_deref()
                    .map(|b| format!(" (saved to branch '{b}')"))
                    .unwrap_or_default();
                eprintln!(
                    "Burned {}{} - reclaimed {}",
                    res.workspace_key,
                    saved_note,
                    format_bytes(res.reclaimed_bytes)
                );
            }
            Ok(ExitCode::SUCCESS)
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
                if json {
                    println!("{}", serde_json::to_string_pretty(&results)?);
                } else if !quiet {
                    for r in &results {
                        print_sync_summary(r);
                    }
                }
            } else {
                let res = engine.sync_repo(SyncOptions {
                    repo,
                    cwd,
                    branch,
                    no_compact,
                    force_warm,
                })?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else if !quiet {
                    print_sync_summary(&res);
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Ls { repo, fast } => {
            let views = engine.list_workspaces(repo.as_deref(), fast)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&views)?);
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
                    println!("{}", serde_json::to_string_pretty(&repos)?);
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
                if json {
                    println!("{}", serde_json::to_string_pretty(&res)?);
                } else if !quiet {
                    eprintln!(
                        "Removed repo '{}' (burned {} workspace(s), reclaimed {})",
                        res.repo,
                        res.burned_workspaces,
                        format_bytes(res.reclaimed_bytes)
                    );
                }
                Ok(ExitCode::SUCCESS)
            }
        },

        Commands::Path {
            target,
            repo,
            host,
            repo_name,
        } => {
            let (ws, _, host_path) =
                engine.workspace_env(target.as_deref(), repo.as_deref(), &cwd)?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "workspace": ws.key(),
                        "repo": ws.repo,
                        "mount_point": ws.mount_point,
                        "host_path": host_path,
                    }))?
                );
            } else if host {
                println!("{}", host_path.display());
            } else if repo_name {
                println!("{}", ws.repo);
            } else {
                println!("{}", ws.mount_point.display());
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Env {
            target,
            repo,
            shell,
        } => {
            let (_ws, env, _) = engine.workspace_env(target.as_deref(), repo.as_deref(), &cwd)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&env)?);
            } else {
                let mut exported_keys = Vec::with_capacity(env.vars.len() + 1);
                for (k, v) in &env.vars {
                    if !config::is_valid_shell_ident(k) {
                        return Err(BayouError::Config(format!(
                            "refusing to export unsafe shell identifier '{k}'"
                        ))
                        .into());
                    }
                    exported_keys.push(k.as_str());
                    match shell {
                        Some(ShellKind::Fish) => println!("set -gx {k} {};", fish_quote(v)),
                        _ => println!("export {k}={}", shell_quote(v)),
                    }
                }
                exported_keys.push("BAYOU_EXPORTED_VARS");
                let joined = exported_keys.join(" ");
                match shell {
                    Some(ShellKind::Fish) => {
                        println!("set -gx BAYOU_EXPORTED_VARS {};", fish_quote(&joined));
                    }
                    _ => println!("export BAYOU_EXPORTED_VARS={}", shell_quote(&joined)),
                }
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Gc {
            dry_run,
            prune_unmounted,
        } => {
            let res = engine.gc(dry_run, prune_unmounted)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&res)?);
            } else if !quiet {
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
            }
            Ok(ExitCode::SUCCESS)
        }

        Commands::Doctor => {
            let report = engine.doctor()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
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
                let effective_cwd = payload.cwd.unwrap_or(cwd);
                let res = engine.create_workspace(CreateWorkspaceOptions {
                    repo,
                    cwd: effective_cwd,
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
                let effective_cwd = payload.cwd.unwrap_or(cwd);
                match engine.burn_workspace(BurnOptions {
                    target: Some(target),
                    repo: None,
                    cwd: effective_cwd,
                    force,
                    save_branch: None,
                    expected_instance_id: None,
                }) {
                    Ok(_) | Err(BayouError::WorkspaceNotFound(_)) => Ok(ExitCode::SUCCESS),
                    Err(BayouError::DirtyWorkspace { name, reason, .. }) => {
                        eprintln!(
                            "bayou: keeping workspace '{name}' ({reason}); run `bayou burn {name} --force` to discard"
                        );
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(BayouError::BusyWorkspace { name, detail }) => {
                        eprintln!(
                            "bayou: keeping busy workspace '{name}' ({detail}); run `bayou burn {name} --force` to discard"
                        );
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(err) => Err(err.into()),
                }
            }
        },
    }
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
    if io::stdin().is_terminal() {
        return if require_non_empty {
            Err(BayouError::InvalidInput(
                "expected hook JSON payload on stdin".to_string(),
            ))
        } else {
            Ok(ClaudeHookPayload::default())
        };
    }
    let mut buf = String::new();
    io::stdin().read_to_string(&mut buf)?;
    if buf.trim().is_empty() {
        return if require_non_empty {
            Err(BayouError::InvalidInput(
                "empty hook JSON payload on stdin".to_string(),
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
  if [ -n "${BAYOU_EXPORTED_VARS:-}" ]; then
    local _k
    local _vars="$BAYOU_EXPORTED_VARS"
    while [ -n "$_vars" ]; do
      _k="${_vars%% *}"
      unset "$_k"
      case "$_vars" in
        *" "*) _vars="${_vars#* }" ;;
        *) _vars="" ;;
      esac
    done
  fi
}

bayou() {
  # Locate the subcommand even when global flags (-q / --quiet / --json) precede it.
  local sub=""
  local pre_args=()
  local post_args=()
  local seen_sub=0
  local has_json=0
  local arg
  for arg in "$@"; do
    if [ "$arg" = "--json" ]; then
      has_json=1
    fi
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
    local action="path"
    [ "$sub" = "go" ] && action="new"
    local target
    target="$(command bayou ${pre_args[@]+"${pre_args[@]}"} "$action" ${post_args[@]+"${post_args[@]}"})" || return $?
    local env_script
    env_script="$(command bayou env "$target")" || return $?
    cd "$target" || return $?
    _bayou_unset_env
    eval "$env_script"
    return 0
  fi

  if [ "$sub" = "burn" ] || [ "$sub" = "rm" ]; then
    local cur_pwd="$PWD"
    local cur_ws
    cur_ws="$(command bayou path 2>/dev/null || true)"
    if [ -n "$cur_ws" ] && [[ "$cur_pwd" == "$cur_ws"* ]]; then
      local explicit_target=""
      local is_all=0
      local is_all_repos=0
      local skip_next=0
      local repo_flag=""
      local capture_repo=0
      for arg in ${post_args[@]+"${post_args[@]}"}; do
        if [ "$capture_repo" -eq 1 ]; then
          repo_flag="$arg"
          capture_repo=0
          continue
        fi
        if [ "$skip_next" -eq 1 ]; then
          skip_next=0
          continue
        fi
        case "$arg" in
          --all) is_all=1 ;;
          --all-repos) is_all_repos=1 ;;
          -r|--repo) capture_repo=1 ;;
          --repo=*) repo_flag="${arg#--repo=}" ;;
          -r=*) repo_flag="${arg#-r=}" ;;
          --save) skip_next=1 ;;
          --save=*) ;;
          -*) ;;
          *) [ -z "$explicit_target" ] && explicit_target="$arg" ;;
        esac
      done

      # Only move out of the current workspace if this burn actually targets it.
      local burning_current=0
      if [ "$is_all_repos" -eq 1 ]; then
        burning_current=1
      elif [ "$is_all" -eq 1 ]; then
        if [ -z "$repo_flag" ] || [ "$(command bayou path -r "$repo_flag" 2>/dev/null || true)" = "$cur_ws" ]; then
          burning_current=1
        fi
      elif [ -z "$explicit_target" ]; then
        if [ -z "$repo_flag" ] || [ "$(command bayou path -r "$repo_flag" 2>/dev/null || true)" = "$cur_ws" ]; then
          burning_current=1
        fi
      else
        local target_mount
        if [ -n "$repo_flag" ]; then
          target_mount="$(command bayou path -r "$repo_flag" "$explicit_target" 2>/dev/null || true)"
        else
          target_mount="$(command bayou path "$explicit_target" 2>/dev/null || true)"
        fi
        if [ "$target_mount" = "$cur_ws" ]; then
          burning_current=1
        fi
      fi

      if [ "$burning_current" -eq 1 ]; then
        local host_dir
        host_dir="$(command bayou path --host 2>/dev/null || true)"
        local cur_repo
        cur_repo="$(command bayou path --repo-name 2>/dev/null || true)"
        cd "${host_dir:-$HOME}" || return $?
        local rc
        if [ -z "$explicit_target" ] && [ "$is_all" -eq 0 ] && [ "$is_all_repos" -eq 0 ]; then
          command bayou ${pre_args[@]+"${pre_args[@]}"} "$sub" "$cur_ws" ${post_args[@]+"${post_args[@]}"}
          rc=$?
        elif [ "$is_all" -eq 1 ] && [ -z "$repo_flag" ] && [ -n "$cur_repo" ]; then
          command bayou ${pre_args[@]+"${pre_args[@]}"} "$sub" -r "$cur_repo" ${post_args[@]+"${post_args[@]}"}
          rc=$?
        elif [ "$is_all" -eq 0 ] && [ "$is_all_repos" -eq 0 ] && [ -n "$explicit_target" ]; then
          local rewritten=()
          local replaced=0
          local rw_skip=0
          for arg in ${post_args[@]+"${post_args[@]}"}; do
            if [ "$rw_skip" -eq 1 ]; then
              rewritten+=("$arg")
              rw_skip=0
              continue
            fi
            case "$arg" in
              -r|--repo|--save) rewritten+=("$arg"); rw_skip=1 ;;
              -*) rewritten+=("$arg") ;;
              *)
                if [ "$replaced" -eq 0 ] && [ "$arg" = "$explicit_target" ]; then
                  rewritten+=("$cur_ws")
                  replaced=1
                else
                  rewritten+=("$arg")
                fi
                ;;
            esac
          done
          command bayou ${pre_args[@]+"${pre_args[@]}"} "$sub" ${rewritten[@]+"${rewritten[@]}"}
          rc=$?
        else
          command bayou "$@"
          rc=$?
        fi
        if [ "$rc" -eq 0 ]; then
          _bayou_unset_env
        elif [ -d "$cur_pwd" ]; then
          cd "$cur_pwd" || true
        else
          _bayou_unset_env
        fi
        return $rc
      fi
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
      if test -n "$_k"
        set -e $_k
      end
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
    if test "$arg" = "--json"
      set has_json 1
    end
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
    set -l action "path"
    if test "$sub" = "go"
      set action "new"
    end
    set -l target (command bayou $pre_args $action $post_args); or return $status
    set -l env_lines (command bayou env --shell fish $target); or return $status
    cd $target; or return $status
    _bayou_unset_env
    printf '%s\n' $env_lines | source; or return $status
    return 0
  end

  if test "$sub" = "burn"; or test "$sub" = "rm"
    set -l cur_pwd $PWD
    set -l cur_ws (command bayou path 2>/dev/null)
    if test -n "$cur_ws"; and string match -q -- "$cur_ws*" "$cur_pwd"
      set -l explicit_target ""
      set -l is_all 0
      set -l is_all_repos 0
      set -l skip_next 0
      set -l repo_flag ""
      set -l capture_repo 0
      for arg in $post_args
        if test $capture_repo -eq 1
          set repo_flag $arg
          set capture_repo 0
          continue
        end
        if test $skip_next -eq 1
          set skip_next 0
          continue
        end
        switch $arg
          case --all
            set is_all 1
          case --all-repos
            set is_all_repos 1
          case -r --repo
            set capture_repo 1
          case '--repo=*'
            set repo_flag (string replace -- '--repo=' '' $arg)
          case '-r=*'
            set repo_flag (string replace -- '-r=' '' $arg)
          case --save
            set skip_next 1
          case '--save=*'
          case '-*'
          case '*'
            if test -z "$explicit_target"
              set explicit_target $arg
            end
        end
      end
      set -l burning_current 0
      if test $is_all_repos -eq 1
        set burning_current 1
      else if test $is_all -eq 1
        if test -z "$repo_flag"
          set burning_current 1
        else
          set -l match_ws (command bayou path -r $repo_flag 2>/dev/null)
          if test "$match_ws" = "$cur_ws"
            set burning_current 1
          end
        end
      else if test -z "$explicit_target"
        if test -z "$repo_flag"
          set burning_current 1
        else
          set -l match_ws (command bayou path -r $repo_flag 2>/dev/null)
          if test "$match_ws" = "$cur_ws"
            set burning_current 1
          end
        end
      else
        set -l target_mount ""
        if test -n "$repo_flag"
          set target_mount (command bayou path -r $repo_flag $explicit_target 2>/dev/null)
        else
          set target_mount (command bayou path $explicit_target 2>/dev/null)
        end
        if test "$target_mount" = "$cur_ws"
          set burning_current 1
        end
      end
      if test $burning_current -eq 1
        set -l host_dir (command bayou path --host 2>/dev/null)
        set -l cur_repo (command bayou path --repo-name 2>/dev/null)
        if test -n "$host_dir"
          cd $host_dir
        else
          cd $HOME
        end
        if test -z "$explicit_target"; and test $is_all -eq 0; and test $is_all_repos -eq 0
          command bayou $pre_args $sub $cur_ws $post_args
        else if test $is_all -eq 1; and test -z "$repo_flag"; and test -n "$cur_repo"
          command bayou $pre_args $sub -r $cur_repo $post_args
        else if test $is_all -eq 0; and test $is_all_repos -eq 0; and test -n "$explicit_target"
          set -l rewritten
          set -l replaced 0
          set -l rw_skip 0
          for arg in $post_args
            if test $rw_skip -eq 1
              set -a rewritten $arg
              set rw_skip 0
              continue
            end
            switch $arg
              case -r --repo --save
                set -a rewritten $arg
                set rw_skip 1
              case '-*'
                set -a rewritten $arg
              case '*'
                if test $replaced -eq 0; and test "$arg" = "$explicit_target"
                  set -a rewritten $cur_ws
                  set replaced 1
                else
                  set -a rewritten $arg
                end
            end
          end
          command bayou $pre_args $sub $rewritten
        else
          command bayou $argv
        end
        set -l rc $status
        if test $rc -eq 0
          _bayou_unset_env
        else if test -d "$cur_pwd"
          cd $cur_pwd
        else
          _bayou_unset_env
        end
        return $rc
      end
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
        assert!(matches!(c.command, Commands::New { name: Some(_), .. }));

        let c = Cli::try_parse_from([
            "bayou", "run", "task-1", "-r", "mono", "--force", "--", "claude",
        ])
        .unwrap();
        assert!(matches!(
            c.command,
            Commands::Run {
                name: Some(_),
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
            Commands::Resume {
                target: Some(_),
                ..
            }
        ));

        let c = Cli::try_parse_from(["bayou", "--json", "ls", "--fast"]).unwrap();
        assert!(c.json);
        assert!(matches!(c.command, Commands::Ls { fast: true, .. }));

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
