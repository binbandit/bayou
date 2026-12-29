use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::backend::{self, ExpectedBacking, StorageBackend};
use crate::config;
use crate::engine::{
    Background, BayouEngine, BurnOptions, CreateWorkspaceOptions, CreateWorkspaceResult,
    ForkOptions, InitOptions, PushOptions, RunOptions, SyncOptions, resolve_burn_key,
    resolve_repo_name, resolve_workspace_key,
};
use crate::error::BayouError;
use crate::paths::{BayouPaths, PrivateTempDir};
use crate::ui::{self, Align, Palette, Table, plural};

fn cli_styles() -> clap::builder::styling::Styles {
    use clap::builder::styling::{AnsiColor, Effects, Styles};
    Styles::styled()
        .header(AnsiColor::Green.on_default() | Effects::BOLD)
        .usage(AnsiColor::Green.on_default() | Effects::BOLD)
        .literal(AnsiColor::Cyan.on_default() | Effects::BOLD)
        .placeholder(AnsiColor::BrightBlack.on_default())
        .valid(AnsiColor::Green.on_default())
        .invalid(AnsiColor::Red.on_default() | Effects::BOLD)
        .error(AnsiColor::Red.on_default() | Effects::BOLD)
}

#[derive(Debug, Parser)]
#[command(
    name = "bayou",
    version,
    styles = cli_styles(),
    about = "O(1) copy-on-write ephemeral Git workspaces powered by macOS ASIF shadow layers",
    long_about = "Fast, O(1) copy-on-write ephemeral Git workspaces for large monorepos and parallel AI coding agents.\n\nKeep 1 warm base image per repo, spawn isolated native-APFS shadow workspaces in ~0.03s (0.3 to 0.5s with no spare ready), push straight to a PR branch, and burn one in ~0.2s at 10,000 files."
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

    /// Starting Git ref/commit/branch (defaults to the newest base-branch commit in the host)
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

        /// Burn the workspace even if uncommitted changes or unpushed commits remain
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

        #[arg(long, hide = true)]
        expected_instance_id: Option<String>,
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

        /// Discard uncommitted changes and unpushed commits (never stops programs using the workspace)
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

        /// Pin the current workspace across the shell helper's change of directory.
        #[arg(long, hide = true)]
        expected_instance_id: Option<String>,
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
        /// Only list one repository's workspaces: the named one, or the one you are in
        #[arg(short, long)]
        repo: Option<Option<String>>,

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

    /// Internal helper used by `bayou shell-init` to leave a workspace before unmounting it
    // Shells that loaded an older script still use the alias.
    #[command(name = "__leave-plan", alias = "__burn-plan", hide = true)]
    LeavePlan {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Internal helper started in the background to keep spare workspaces ready
    #[command(name = "__refill-spares", hide = true)]
    RefillSpares { repo: String },

    /// Internal helper started in the background to eject a volume nothing refers to any more
    #[command(name = "__eject", hide = true)]
    Eject {
        base_image: PathBuf,
        top_shadow: PathBuf,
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
                print_error(&err, &Palette::stderr());
            }
            code
        }
    }
}

fn print_error(err: &anyhow::Error, ui: &Palette) {
    match err.downcast_ref::<BayouError>() {
        Some(BayouError::DirtyWorkspace { name, reason, hint }) => {
            eprintln!(
                "{} {} has unsaved work ({})",
                ui.err(),
                ui.ws_key(name),
                ui.yellow(reason)
            );
            eprintln!("  {} {}", ui.branch(), ui.hint(hint));
        }
        Some(BayouError::BusyWorkspace { name, detail }) => {
            eprintln!("{} {} is {detail}", ui.err(), ui.ws_key(name));
            eprintln!(
                "  {} close what is using it, or leave its folder, then try again",
                ui.branch()
            );
        }
        Some(BayouError::UnmountedWorkspace { name }) => {
            eprintln!("{} {} is currently unmounted", ui.err(), ui.ws_key(name));
            eprintln!(
                "  {} run {}, {}, or {}",
                ui.branch(),
                ui.cyan(&format!("bayou resume {name}")),
                ui.cyan(&format!("bayou burn {name} --save <branch>")),
                ui.cyan(&format!("bayou burn {name} --force"))
            );
        }
        Some(BayouError::RepoNotFound(name)) => {
            eprintln!(
                "{} repository {} is not initialized",
                ui.err(),
                ui.bold(name)
            );
            eprintln!(
                "  {} run {} inside the repo first",
                ui.branch(),
                ui.cyan("bayou init")
            );
        }
        Some(BayouError::CommandFailed { cmd, code, stderr }) => {
            let status = code.map_or_else(|| "signal".into(), |c| format!("exit {c}"));
            eprintln!("{} command failed ({status}): {}", ui.err(), ui.dim(cmd));
            if !stderr.is_empty() {
                eprintln!("  {} {stderr}", ui.branch());
            }
        }
        _ => eprintln!("{} {err}", ui.err()),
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
    let engine = BayouEngine::new(BayouPaths::resolve()?, backend::default_backend())
        .with_background(Background {
            refill: start_refill,
            eject: start_eject,
        });
    let (json, quiet) = (cli.json, cli.quiet);
    let out_ui = Palette::stdout();
    let err_ui = Palette::stderr();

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
                    "{} Initialized {}{}{} base{}{} @ {}",
                    err_ui.ok(),
                    err_ui.bold(&res.repo.name),
                    err_ui.sep(),
                    format_bytes(res.base_bytes),
                    err_ui.sep(),
                    err_ui.cyan(&res.repo.base_branch),
                    err_ui.sha(head)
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
                    .map(|b| format!("{}{}", err_ui.sep(), err_ui.cyan(b)))
                    .unwrap_or_default();
                format!(
                    "{} Spawned {}{}slot {}{}:{}{branch}",
                    err_ui.ok(),
                    err_ui.ws_key(&res.workspace.key()),
                    err_ui.sep(),
                    res.workspace.slot,
                    err_ui.sep(),
                    res.env.port
                )
            })
        }

        Commands::Go(_) | Commands::Cd(_) => Err(BayouError::InvalidInput(
            "`bayou go` and `bayou cd` modify your shell directory and require shell integration.\nAdd `eval \"$(bayou shell-init zsh)\"` (or bash/fish) to your shell rc, or use `cd \"$(bayou new)\"`."
                .to_string(),
        )
        .into()),

        Commands::Run { spawn, force, mut cmd } => {
            let _shell_startup = prepare_run_shell(&mut cmd)?;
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
                    "{} Kept {} at {}",
                    err_ui.warn(),
                    err_ui.ws_key(&res.workspace_key),
                    err_ui.path(&res.mount_point)
                );
                let hint = if res.in_use {
                    format!(
                        "close that, then run {}",
                        err_ui.cyan(&format!("bayou burn {}", res.workspace_key))
                    )
                } else {
                    format!(
                        "run {} or {}",
                        err_ui.cyan(&format!("bayou push {}", res.workspace_key)),
                        err_ui.cyan(&format!("bayou burn {} --force", res.workspace_key))
                    )
                };
                eprintln!(
                    "  {} {} - {hint}",
                    err_ui.branch(),
                    err_ui.yellow(reason)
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
                    "{} Resumed {}{}{}",
                    err_ui.ok(),
                    err_ui.ws_key(&res.workspace.key()),
                    err_ui.sep(),
                    err_ui.path(&res.workspace.mount_point)
                )
            })
        }

        Commands::Fork {
            source,
            name,
            repo,
            expected_instance_id,
        } => {
            let res = engine.fork_workspace(ForkOptions {
                source,
                repo,
                cwd,
                new_name: name,
                expected_instance_id,
            })?;
            emit_workspace_result(&res, json, quiet, || {
                format!(
                    "{} Forked {}{}slot {}{}:{}",
                    err_ui.ok(),
                    err_ui.ws_key(&res.workspace.key()),
                    err_ui.sep(),
                    res.workspace.slot,
                    err_ui.sep(),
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
                    "{} Pushed {}{}{}/{} ({})",
                    err_ui.ok(),
                    err_ui.ws_key(&res.workspace_key),
                    err_ui.arrow(),
                    err_ui.dim(&res.remote),
                    err_ui.cyan(&res.branch),
                    err_ui.sha(&res.commit_sha)
                );
                if let Some(ref hint) = res.pr_hint {
                    eprintln!("  {} {}", err_ui.branch(), err_ui.cyan(hint));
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
            expected_instance_id,
        } => {
            if all || all_repos {
                let repo_scope = if all_repos {
                    None
                } else {
                    let state = engine.store().load_readonly()?;
                    Some(resolve_repo_name(&state, repo.as_deref(), &cwd)?)
                };
                let res = engine.burn_all_checked(
                    repo_scope.as_deref(),
                    force,
                    expected_instance_id.as_deref(),
                )?;
                let _ = finish(&res, json, quiet, || {
                    if res.burned.is_empty() && res.skipped.is_empty() {
                        eprintln!("{} No active workspaces to burn", err_ui.dot());
                        return;
                    }
                    if res.burned.is_empty() {
                        eprintln!(
                            "{} Kept {} (nothing burned)",
                            err_ui.warn(),
                            plural(res.skipped.len(), "workspace", "workspaces")
                        );
                        for s in &res.skipped {
                            eprintln!(
                                "  {} {}{}{}",
                                err_ui.branch(),
                                err_ui.ws_key(&s.workspace_key),
                                err_ui.sep(),
                                err_ui.yellow(&s.reason)
                            );
                        }
                        return;
                    }
                    let reclaimed: u64 = res.burned.iter().map(|b| b.reclaimed_bytes).sum();
                    eprintln!(
                        "{} Burned {}{}reclaimed {}",
                        err_ui.ok(),
                        plural(res.burned.len(), "workspace", "workspaces"),
                        err_ui.sep(),
                        err_ui.bold(&format_bytes(reclaimed))
                    );
                    for s in &res.skipped {
                        eprintln!(
                            "  {} kept {}{}{}",
                            err_ui.warn(),
                            err_ui.ws_key(&s.workspace_key),
                            err_ui.sep(),
                            err_ui.yellow(&s.reason)
                        );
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
                expected_instance_id,
            })?;
            finish(&res, json, quiet, || {
                let saved = res
                    .saved_branch
                    .as_deref()
                    .map(|b| format!("{}saved to {}", err_ui.sep(), err_ui.cyan(b)))
                    .unwrap_or_default();
                eprintln!(
                    "{} Burned {}{saved}{}reclaimed {}",
                    err_ui.ok(),
                    err_ui.ws_key(&res.workspace_key),
                    err_ui.sep(),
                    err_ui.bold(&format_bytes(res.reclaimed_bytes))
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
                    for res in &results {
                        print_sync_summary(res, &err_ui);
                    }
                })
            } else {
                let res = engine.sync_repo(SyncOptions {
                    repo,
                    cwd,
                    branch,
                    no_compact,
                    force_warm,
                })?;
                finish(&res, json, quiet, || print_sync_summary(&res, &err_ui))
            }
        }

        Commands::Ls { repo, fast } => {
            let repo = match repo {
                Some(None) => {
                    let state = engine.store().load_readonly()?;
                    Some(resolve_repo_name(&state, None, &cwd)?)
                }
                named => named.flatten(),
            };
            let views = engine.list_workspaces(repo.as_deref(), fast)?;
            if json {
                emit_json(&views)?;
            } else if views.is_empty() {
                if !quiet {
                    eprintln!(
                        "{} No active workspaces{}run {} inside an initialized repo",
                        err_ui.dot(),
                        err_ui.sep(),
                        err_ui.cyan("bayou new")
                    );
                }
            } else {
                let mut table = Table::new(vec![
                    ("WORKSPACE", Align::Left),
                    ("BRANCH", Align::Left),
                    ("SLOT", Align::Right),
                    ("PORT", Align::Right),
                    ("DELTA", Align::Right),
                    ("STATUS", Align::Left),
                    ("AGE", Align::Right),
                    ("MOUNT", Align::Left),
                ]);
                for ws in &views {
                    let branch = match ws.branch.as_deref() {
                        Some(b) => out_ui.cyan(&ui::truncate(b, 28)),
                        None => out_ui.dim("(detached)"),
                    };
                    let status = if let Some(ref err) = ws.git_error {
                        format!(
                            "{} {}",
                            out_ui.red("●"),
                            out_ui.red(&format!("error: {}", ui::truncate(err, 22)))
                        )
                    } else if !ws.mounted {
                        out_ui.dim("○ unmounted")
                    } else if let Some(ref st) = ws.git_status {
                        match st.unsaved_reason() {
                            Some(reason) => {
                                format!("{} {}", out_ui.yellow("●"), out_ui.yellow(&reason))
                            }
                            None => format!("{} {}", out_ui.green("●"), out_ui.green("clean")),
                        }
                    } else {
                        format!("{} mounted", out_ui.green("●"))
                    };
                    table.add_row(vec![
                        out_ui.ws_key(&ws.key),
                        branch,
                        out_ui.dim(&format!("#{}", ws.slot)),
                        format!(":{}", ws.port),
                        format_bytes(ws.shadow_bytes),
                        status,
                        out_ui.dim(&format_age(ws.age_secs)),
                        out_ui.path(&ws.mount_point),
                    ]);
                }
                print!("{}", table.render(&out_ui));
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
                            "{} No initialized repositories{}run {} inside a Git repo",
                            err_ui.dot(),
                            err_ui.sep(),
                            err_ui.cyan("bayou init")
                        );
                    }
                } else {
                    let mut table = Table::new(vec![
                        ("REPO", Align::Left),
                        ("BRANCH", Align::Left),
                        ("HEAD", Align::Left),
                        ("LAYERS", Align::Right),
                        ("BASE", Align::Right),
                        ("ACTIVE", Align::Right),
                        ("PATH", Align::Left),
                    ]);
                    for r in &repos {
                        let active = if r.active_workspaces > 0 {
                            out_ui.bold_green(&r.active_workspaces.to_string())
                        } else {
                            out_ui.dim("0")
                        };
                        table.add_row(vec![
                            out_ui.bold(&r.name),
                            out_ui.cyan(&r.base_branch),
                            out_ui.sha(&r.head_commit),
                            out_ui.dim(&r.sync_depth.to_string()),
                            format_bytes(r.base_bytes),
                            active,
                            out_ui.path(&r.host_path),
                        ]);
                    }
                    print!("{}", table.render(&out_ui));
                }
                Ok(ExitCode::SUCCESS)
            }
            ReposAction::Remove { name, force } => {
                let res = engine.remove_repo(&name, force)?;
                finish(&res, json, quiet, || {
                    let burned = if res.burned_workspaces > 0 {
                        format!(
                            "{}burned {}",
                            err_ui.sep(),
                            plural(res.burned_workspaces, "workspace", "workspaces")
                        )
                    } else {
                        String::new()
                    };
                    eprintln!(
                        "{} Removed {}{burned}{}reclaimed {}",
                        err_ui.ok(),
                        err_ui.bold(&res.repo),
                        err_ui.sep(),
                        err_ui.bold(&format_bytes(res.reclaimed_bytes))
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
            if !host && !repo_name && !engine.is_mounted(&rec) {
                // The caller would land in the empty folder an ejected volume leaves behind.
                return Err(BayouError::UnmountedWorkspace { name: rec.key() }.into());
            }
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
                let mut parts = Vec::new();
                if !res.stale_workspaces_removed.is_empty() {
                    parts.push(plural(
                        res.stale_workspaces_removed.len(),
                        "stale workspace",
                        "stale workspaces",
                    ));
                }
                if res.old_generations_removed > 0 {
                    parts.push(plural(
                        res.old_generations_removed,
                        "old generation",
                        "old generations",
                    ));
                }
                if !res.orphan_files_removed.is_empty() {
                    parts.push(plural(
                        res.orphan_files_removed.len(),
                        "orphan file",
                        "orphan files",
                    ));
                }
                if parts.is_empty() && res.reclaimed_bytes == 0 {
                    eprintln!("{} Nothing to reclaim", err_ui.dot());
                } else {
                    let (icon, verb) = if dry_run {
                        (err_ui.dot(), "Would reclaim")
                    } else {
                        (err_ui.ok(), "Reclaimed")
                    };
                    let detail = if parts.is_empty() {
                        String::new()
                    } else {
                        format!("{}{}", err_ui.sep(), parts.join(&err_ui.sep()))
                    };
                    eprintln!(
                        "{icon} {verb} {}{detail}",
                        err_ui.bold(&format_bytes(res.reclaimed_bytes))
                    );
                }
                if !res.unmounted_workspaces_preserved.is_empty() {
                    eprintln!(
                        "  {} preserved {}: {}",
                        err_ui.warn(),
                        plural(
                            res.unmounted_workspaces_preserved.len(),
                            "unmounted workspace",
                            "unmounted workspaces"
                        ),
                        res.unmounted_workspaces_preserved.join(", ")
                    );
                    eprintln!(
                        "    {} run {} or {}",
                        err_ui.branch(),
                        err_ui.cyan("bayou resume <ws>"),
                        err_ui.cyan("bayou gc --prune-unmounted")
                    );
                }
            })
        }

        Commands::Doctor => {
            let report = engine.doctor()?;
            if json {
                emit_json(&report)?;
            } else {
                let row = |icon: String, label: &str, value: String| {
                    println!("{icon} {}  {value}", out_ui.dim(&format!("{label:<9}")));
                };
                let (plat_icon, plat_val) = if report.platform_ok {
                    (out_ui.ok(), out_ui.green(&report.platform_detail))
                } else {
                    (out_ui.err(), out_ui.bold_red(&report.platform_detail))
                };
                row(plat_icon, "Platform", plat_val);
                row(out_ui.dot(), "Home", ui::short_home(&report.bayou_home));
                let cfg_note = if report.config_exists {
                    out_ui.green("found")
                } else {
                    out_ui.dim("using defaults")
                };
                row(
                    out_ui.dot(),
                    "Config",
                    format!("{} ({cfg_note})", ui::short_home(&report.config_path)),
                );
                row(
                    out_ui.dot(),
                    "Tracked",
                    format!(
                        "{}, {} active, {} ready",
                        plural(report.repo_count, "repo", "repos"),
                        plural(report.workspace_count, "workspace", "workspaces"),
                        plural(report.spare_workspaces, "spare", "spares")
                    ),
                );
                row(
                    out_ui.dot(),
                    "Disk",
                    out_ui.bold(&format_bytes(report.total_disk_bytes)),
                );
                if !report.unmounted_workspaces.is_empty() {
                    row(
                        out_ui.warn(),
                        "Unmounted",
                        format!(
                            "{} ({})",
                            out_ui.yellow(&plural(
                                report.unmounted_workspaces.len(),
                                "workspace",
                                "workspaces"
                            )),
                            report.unmounted_workspaces.join(", ")
                        ),
                    );
                    println!(
                        "             {} run {} or {}",
                        out_ui.branch(),
                        out_ui.cyan("bayou resume <ws>"),
                        out_ui.cyan("bayou burn <ws> --force")
                    );
                }
                if report.orphan_files > 0 {
                    row(
                        out_ui.warn(),
                        "Orphans",
                        out_ui.yellow(&plural(
                            report.orphan_files,
                            "unreferenced file",
                            "unreferenced files",
                        )),
                    );
                    println!(
                        "             {} run {}",
                        out_ui.branch(),
                        out_ui.cyan("bayou gc")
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
            print!("{}", shell_init_script(shell, "bayou"));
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
                    Err(err @ BayouError::OtherWorkspace { .. }) => {
                        eprintln!("{} {err}", err_ui.warn());
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(BayouError::DirtyWorkspace { name, reason, .. }) => {
                        eprintln!(
                            "{} Kept {}{}{} - run {} to discard",
                            err_ui.warn(),
                            err_ui.ws_key(&name),
                            err_ui.sep(),
                            err_ui.yellow(&reason),
                            err_ui.cyan(&format!("bayou burn {name} --force"))
                        );
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(BayouError::BusyWorkspace { name, detail }) => {
                        eprintln!(
                            "{} Kept {}{}{} - close that, then run {}",
                            err_ui.warn(),
                            err_ui.ws_key(&name),
                            err_ui.sep(),
                            err_ui.yellow(&detail),
                            err_ui.cyan(&format!("bayou burn {name}"))
                        );
                        Ok(ExitCode::SUCCESS)
                    }
                    Err(err) => Err(err.into()),
                }
            }
        },

        Commands::LeavePlan { args } => run_leave_plan(&engine, &cwd, &args),

        Commands::RefillSpares { repo } => {
            // Claiming a spare keeps macOS's disk service busy for about this long. Attaching
            // another volume meanwhile takes twice as long, and slows down the next `bayou new`.
            thread::sleep(Duration::from_millis(300));
            engine.refill_spares(&repo)?;
            Ok(ExitCode::SUCCESS)
        }

        Commands::Eject {
            base_image,
            top_shadow,
        } => {
            let backing = ExpectedBacking::workspace(base_image, top_shadow);
            // Its record is gone, so nothing else will eject it. Wait up to a day for what uses it.
            let waits = std::iter::repeat_n(1, 60).chain(std::iter::repeat_n(30, 2880));
            for seconds in waits {
                if engine.backend.eject(&backing).is_ok() {
                    return Ok(ExitCode::SUCCESS);
                }
                std::thread::sleep(Duration::from_secs(seconds));
            }
            engine.backend.eject(&backing)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

/// Best effort: without a spare, the next `bayou new` just takes longer.
fn start_refill(paths: &BayouPaths, repo: &str) {
    let _ = background_command().and_then(|mut command| {
        command
            .args(["__refill-spares", repo])
            .env("BAYOU_HOME", std::path::absolute(&paths.root)?)
            .env(
                "BAYOU_CONFIG",
                std::path::absolute(&paths.global_config_path)?,
            )
            .spawn()
    });
}

fn start_eject(backing: &ExpectedBacking) -> io::Result<()> {
    // A path that is used again could be another volume's by the time this runs.
    let shadow = backing
        .top_shadow
        .as_deref()
        .ok_or_else(|| io::Error::other("only a volume with its own shadow is ejected later"))?;
    background_command()?
        .arg("__eject")
        .arg(std::path::absolute(&backing.base_image)?)
        .arg(std::path::absolute(shadow)?)
        .spawn()
        .map(drop)
}

/// Bayou itself, set up to keep running after this process and the terminal it is in are done.
fn background_command() -> io::Result<Command> {
    let mut command = Command::new(std::env::current_exe()?);
    command
        // Neither a folder nor a pipe of the caller's may be kept in use.
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // Survive Ctrl-C.
        .process_group(0);
    Ok(command)
}

/// Compute `[host_dir, rewritten_argv...]` when `cwd` is inside a workspace targeted by `raw_args`.
fn plan_leave(
    state: &crate::model::BayouState,
    cwd: &Path,
    raw_args: &[&str],
) -> Option<Vec<String>> {
    let cur_key = resolve_workspace_key(state, None, None, cwd).ok()?;
    let cur_ws = state.workspaces.get(&cur_key)?;
    let parsed =
        Cli::try_parse_from(std::iter::once("bayou").chain(raw_args.iter().copied())).ok()?;
    let mut args: Vec<String> = Vec::new();
    match parsed.command {
        Commands::Burn {
            target,
            repo,
            force,
            save,
            all,
            all_repos,
            expected_instance_id: None,
        } => {
            let burning_current = if all_repos {
                true
            } else if all {
                resolve_repo_name(state, repo.as_deref(), cwd).ok()? == cur_ws.repo
            } else {
                resolve_burn_key(state, target.as_deref(), repo.as_deref(), cwd).ok()? == cur_key
            };
            if !burning_current {
                return None;
            }
            args.push("burn".into());
            args.push(format!("--expected-instance-id={}", cur_ws.instance_id));
            if force {
                args.push("--force".into());
            }
            if all_repos {
                args.push("--all-repos".into());
            } else if all {
                args.extend(["--all".into(), "-r".into(), cur_ws.repo.clone()]);
            } else {
                if let Some(branch) = save {
                    args.push(format!("--save={branch}"));
                }
                args.extend(["--".into(), cur_key]);
            }
        }
        Commands::Fork {
            source,
            name,
            repo,
            expected_instance_id: None,
        } => {
            let source = resolve_workspace_key(state, source.as_deref(), repo.as_deref(), cwd);
            if source.ok()? != cur_key {
                return None;
            }
            args.push("fork".into());
            args.push(format!("--expected-instance-id={}", cur_ws.instance_id));
            if let Some(name) = name {
                args.push(format!("--name={name}"));
            }
            args.extend(["--".into(), cur_key]);
        }
        _ => return None,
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
    out.extend(args);
    Some(out)
}

/// If `cwd` is inside a workspace that a `bayou burn` or `bayou fork` invocation would unmount, write
/// NUL-delimited `[host_dir, rewritten_argv...]` to stdout and exit 0 so shell integration can `cd` out
/// first.
fn run_leave_plan<B: StorageBackend>(
    engine: &BayouEngine<B>,
    cwd: &Path,
    raw_args: &[String],
) -> anyhow::Result<ExitCode> {
    let state = engine.store().load_readonly()?;
    let args: Vec<&str> = raw_args.iter().map(String::as_str).collect();
    let Some(out) = plan_leave(&state, cwd, &args) else {
        return Ok(ExitCode::FAILURE);
    };
    let mut stdout = io::stdout().lock();
    for part in out {
        stdout.write_all(part.as_bytes())?;
        stdout.write_all(b"\0")?;
    }
    Ok(ExitCode::SUCCESS)
}

fn print_sync_summary(res: &crate::engine::SyncResult, ui: &Palette) {
    if !res.updated {
        eprintln!(
            "{} {} already up to date{}{} @ {}",
            ui.dot(),
            ui.bold(&res.repo),
            ui.sep(),
            ui.cyan(&res.branch),
            ui.sha(&res.new_commit)
        );
    } else {
        let note = if res.compacted {
            format!(
                "compacted base{}reclaimed {}",
                ui.sep(),
                ui.bold(&format_bytes(res.reclaimed_bytes))
            )
        } else {
            plural(res.sync_depth, "stacked layer", "stacked layers")
        };
        eprintln!(
            "{} Synced {}{}{}{}{}{}{note}",
            ui.ok(),
            ui.bold(&res.repo),
            ui.sep(),
            ui.sha(&res.prev_commit),
            ui.arrow(),
            ui.sha(&res.new_commit),
            ui.sep()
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

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn fish_quote(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
    format!("'{escaped}'")
}

/// Bare interactive shells need the same CWD handoff as `bayou go`. A child binary cannot
/// release its parent shell's working directory before unmounting the workspace.
fn prepare_run_shell(command: &mut Vec<String>) -> anyhow::Result<Option<PrivateTempDir>> {
    let interactive = match command.as_slice() {
        [_] => io::stdin().is_terminal(),
        [_, flag] => flag == "-i" || flag == "--interactive",
        _ => false,
    };
    if !interactive {
        return Ok(None);
    }
    let shell = match Path::new(&command[0]).file_name().and_then(|s| s.to_str()) {
        Some("zsh") => ShellKind::Zsh,
        Some("bash") => ShellKind::Bash,
        Some("fish") => ShellKind::Fish,
        _ => return Ok(None),
    };
    let binary = command[0].clone();
    // The caller may have used a local build, or the user's rc may change PATH.
    // Both planning and burning must use this same executable.
    let exe = std::env::current_exe()?;
    let exe = exe.to_str().ok_or_else(|| {
        BayouError::InvalidInput("shell integration requires a UTF-8 executable path".into())
    })?;
    let script = match shell {
        ShellKind::Fish => shell_init_script(shell, &fish_quote(exe)),
        ShellKind::Bash | ShellKind::Zsh => format!(
            "unalias bayou 2>/dev/null || true\n{}",
            shell_init_script(shell, &shell_quote(exe))
        ),
    };
    if matches!(shell, ShellKind::Fish) {
        *command = vec![
            binary,
            "--interactive".into(),
            "--init-command".into(),
            script,
        ];
        return Ok(None);
    }

    let startup = PrivateTempDir::new(&std::env::temp_dir(), "shell")?;
    match shell {
        ShellKind::Bash => {
            let rc = startup.path().join("bashrc");
            std::fs::write(
                &rc,
                format!("[ ! -r \"$HOME/.bashrc\" ] || . \"$HOME/.bashrc\"\n{script}"),
            )?;
            *command = vec![
                binary,
                "--rcfile".into(),
                rc.to_string_lossy().into_owned(),
                "-i".into(),
            ];
        }
        ShellKind::Zsh => {
            // Forward user startup files and restore ZDOTDIR before their .zshrc runs. Keep
            // this private startup directory alive until the interactive shell has exited.
            let user_dir = std::env::var_os("ZDOTDIR");
            let restore = match &user_dir {
                Some(dir) => format!("export ZDOTDIR={}\n", shell_quote(&dir.to_string_lossy())),
                None => "unset ZDOTDIR\n".into(),
            };
            let zdotdir = shell_quote(&startup.path().to_string_lossy());
            std::fs::write(
                startup.path().join(".zshenv"),
                format!(
                    r#"{restore}
[[ ! -r "${{ZDOTDIR-$HOME}}/.zshenv" ]] || source "${{ZDOTDIR-$HOME}}/.zshenv"
_bayou_user_zdotdir="${{ZDOTDIR-$HOME}}"
_bayou_zdotdir_set="${{ZDOTDIR+x}}"
export ZDOTDIR={zdotdir}
"#
                ),
            )?;
            std::fs::write(
                startup.path().join(".zshrc"),
                format!(
                    r#"if [[ -n "$_bayou_zdotdir_set" ]]; then
  export ZDOTDIR="$_bayou_user_zdotdir"
else
  unset ZDOTDIR
fi
[[ ! -r "$_bayou_user_zdotdir/.zshrc" ]] || source "$_bayou_user_zdotdir/.zshrc"
unset _bayou_user_zdotdir _bayou_zdotdir_set
{script}"#
                ),
            )?;
            *command = vec![
                "/usr/bin/env".into(),
                format!("ZDOTDIR={}", startup.path().display()),
                binary,
                "-i".into(),
            ];
        }
        ShellKind::Fish => unreachable!(),
    }
    Ok(Some(startup))
}

fn shell_init_script(shell: ShellKind, executable: &str) -> String {
    match shell {
        ShellKind::Zsh | ShellKind::Bash => {
            r#"# Bayou shell integration - add `eval "$(bayou shell-init zsh)"` to your rc file
# Local variables are dynamically scoped in bash and zsh. Keep them out of
# the way of slot variables such as "rc" when unsetting or exporting them.
_bayou_unset_env() {
  local _bayou_k _bayou_vars="${BAYOU_EXPORTED_VARS:-}"
  while [ -n "$_bayou_vars" ]; do
    _bayou_k="${_bayou_vars%% *}"
    unset "$_bayou_k"
    case "$_bayou_vars" in *" "*) _bayou_vars="${_bayou_vars#* }" ;; *) _bayou_vars="" ;; esac
  done
}

bayou() {
  local _bayou_sub="" _bayou_seen_sub=0 _bayou_has_json=0 _bayou_arg
  local _bayou_pre_args=() _bayou_post_args=()
  for _bayou_arg in "$@"; do
    [ "$_bayou_arg" = "--json" ] && _bayou_has_json=1
    if [ "$_bayou_seen_sub" -eq 0 ]; then
      case "$_bayou_arg" in
        -q|--quiet|--json) _bayou_pre_args+=("$_bayou_arg") ;;
        *) _bayou_sub="$_bayou_arg"; _bayou_seen_sub=1 ;;
      esac
    else
      _bayou_post_args+=("$_bayou_arg")
    fi
  done

  if [ "$_bayou_sub" = "cd" ] || [ "$_bayou_sub" = "go" ]; then
    if [ "$_bayou_has_json" -eq 1 ]; then
      printf '{"error":{"kind":"invalid_input","message":"--json is not supported with `bayou %s` (use `bayou --json new` or `bayou --json path` instead)"}}\n' "$_bayou_sub"
      return 2
    fi
    local _bayou_action="path" _bayou_target _bayou_env_script
    [ "$_bayou_sub" = "go" ] && _bayou_action="new"
    _bayou_target="$(command @BAYOU@ ${_bayou_pre_args[@]+"${_bayou_pre_args[@]}"} "$_bayou_action" ${_bayou_post_args[@]+"${_bayou_post_args[@]}"})" || return $?
    # It printed help rather than a path.
    [ -d "$_bayou_target" ] || { command @BAYOU@ "$@"; return $?; }
    _bayou_env_script="$(command @BAYOU@ env "$_bayou_target")" || return $?
    cd "$_bayou_target" || return $?
    _bayou_unset_env
    eval "$_bayou_env_script"
    return 0
  fi

  if [ "$_bayou_sub" = "burn" ] || [ "$_bayou_sub" = "rm" ] || [ "$_bayou_sub" = "fork" ]; then
    local _bayou_cur_pwd="$PWD" _bayou_host_dir="" _bayou_item
    local _bayou_plan=()
    {
      if IFS= read -r -d '' _bayou_host_dir; then
        while IFS= read -r -d '' _bayou_item; do _bayou_plan+=("$_bayou_item"); done
      fi
    } < <(command @BAYOU@ __leave-plan -- "$@" 2>/dev/null)
    if [ "${#_bayou_plan[@]}" -gt 0 ]; then
      cd "${_bayou_host_dir:-$HOME}" || return $?
      local _bayou_rc=0
      command @BAYOU@ "${_bayou_plan[@]}" || _bayou_rc=$?
      # The workspace is gone after a burn, or if it was not found. A fork leaves it where it was.
      if [ ! -d "$_bayou_cur_pwd" ] || [ "$_bayou_rc" -eq 4 ] || { [ "$_bayou_rc" -eq 0 ] && [ "$_bayou_sub" != "fork" ]; }; then
        _bayou_unset_env
      else
        cd "$_bayou_cur_pwd" || true
      fi
      return $_bayou_rc
    fi
  fi

  command @BAYOU@ "$@"
}
"#
        }
        ShellKind::Fish => {
            r#"# Bayou shell integration - add `bayou shell-init fish | source` to config.fish
function _bayou_unset_env
  if set -q BAYOU_EXPORTED_VARS
    for _k in (string split ' ' -- $BAYOU_EXPORTED_VARS)
      test -n "$_k"; and set -eg $_k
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
    set -l target (command @BAYOU@ $pre_args $action $post_args); or return $status
    # It printed help rather than a path.
    if not test -d "$target"
      command @BAYOU@ $argv
      return $status
    end
    set -l env_lines (command @BAYOU@ env --shell fish $target); or return $status
    cd $target; or return $status
    _bayou_unset_env
    printf '%s\n' $env_lines | source; or return $status
    return 0
  end

  if contains -- "$sub" burn rm fork
    set -l cur_pwd $PWD
    set -l plan (command @BAYOU@ __leave-plan -- $argv 2>/dev/null | string split0)
    if test (count $plan) -ge 2
      set -l host_dir $plan[1]
      cd (test -n "$host_dir"; and echo $host_dir; or echo $HOME); or return $status
      command @BAYOU@ $plan[2..-1]
      set -l rc $status
      # The workspace is gone after a burn, or if it was not found. A fork leaves it where it was.
      if not test -d "$cur_pwd"; or test $rc -eq 4; or begin; test $rc -eq 0; and test "$sub" != fork; end
        _bayou_unset_env
      else
        cd $cur_pwd
      end
      return $rc
    end
  end

  command @BAYOU@ $argv
end
"#
        }
    }
    .replace("@BAYOU@", executable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_shell_setup_leaves_scripts_and_custom_invocations_unchanged() {
        for args in [
            vec!["zsh", "-c", "echo hello"],
            vec!["bash", "script.sh"],
            vec!["fish", "--login", "-i"],
            vec!["zsh", "-f"],
            vec!["some-agent", "-i"],
        ] {
            let original: Vec<String> = args.into_iter().map(String::from).collect();
            let mut command = original.clone();
            assert!(prepare_run_shell(&mut command).unwrap().is_none());
            assert_eq!(command, original);
        }
    }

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

        let c = Cli::try_parse_from(["bayou", "__leave-plan", "--", "--json", "burn", "--force"])
            .unwrap();
        assert!(!c.json);
        assert!(matches!(
            c.command,
            Commands::LeavePlan { ref args } if args == &["--json", "burn", "--force"]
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

    #[test]
    fn leave_plan_rewrites_matching_invocations_and_skips_unrelated_ones() {
        use crate::model::{BayouState, RepoRecord, WorkspaceRecord};

        let mut state = BayouState::default();
        let host = PathBuf::from("/tmp/my repo");
        for (repo, host_path) in [("mono", &host), ("other", &PathBuf::from("/tmp/other"))] {
            state.repos.insert(
                repo.into(),
                RepoRecord {
                    name: repo.into(),
                    host_path: host_path.clone(),
                    git_objects_dir: host_path.join(".git/objects"),
                    object_format: "sha1".into(),
                    base_branch: "main".into(),
                    remote_name: "origin".into(),
                    remote_url: None,
                    remote_push_urls: Vec::new(),
                    warm_cmd: None,
                    active_generation_id: "gen-1".into(),
                    generations: Vec::new(),
                    next_seq: 1,
                    spares: Vec::new(),
                },
            );
        }
        let mk_ws = |repo: &str, id: &str, branch: Option<&str>| WorkspaceRecord {
            id: id.into(),
            repo: repo.into(),
            instance_id: format!("inst-{id}"),
            branch: branch.map(str::to_owned),
            slot: 0,
            mount_point: PathBuf::from(format!("/tmp/mnt with space/{repo}/{id}")),
            device: "/dev/disk9".into(),
            base_image: PathBuf::from("/tmp/base.asif"),
            readonly_shadows: Vec::new(),
            shadow_path: PathBuf::from(format!("/tmp/{id}.shadow")),
            pending_shadows: Vec::new(),
            generation_id: "gen-1".into(),
            base_commit: "abc".into(),
            pinned: false,
            clean_vol_modtime: None,
            owner_pid: None,
            created_at_epoch: 1,
        };
        let cur = mk_ws("mono", "feat-a", Some("feat/a"));
        let sibling = mk_ws("mono", "feat-b", Some("feat/b"));
        let subdir = cur.mount_point.join("sub dir");
        state.workspaces.insert(cur.key(), cur);
        state.workspaces.insert(sibling.key(), sibling);

        assert_eq!(
            plan_leave(&state, &subdir, &["burn"]),
            Some(vec![
                "/tmp/my repo".into(),
                "burn".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--".into(),
                "mono/feat-a".into()
            ])
        );
        assert_eq!(
            plan_leave(
                &state,
                &subdir,
                &["--json", "-q", "rm", "-f", "--save", "saved/x", "feat/a"]
            ),
            Some(vec![
                "/tmp/my repo".into(),
                "--json".into(),
                "--quiet".into(),
                "burn".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--force".into(),
                "--save=saved/x".into(),
                "--".into(),
                "mono/feat-a".into(),
            ])
        );
        assert_eq!(
            plan_leave(&state, &subdir, &["burn", "--all"]),
            Some(vec![
                "/tmp/my repo".into(),
                "burn".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--all".into(),
                "-r".into(),
                "mono".into()
            ])
        );
        assert_eq!(
            plan_leave(&state, &subdir, &["burn", "--all-repos", "-f"]),
            Some(vec![
                "/tmp/my repo".into(),
                "burn".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--force".into(),
                "--all-repos".into()
            ])
        );

        assert_eq!(
            plan_leave(&state, &subdir, &["-q", "fork", "-n", "feat/c"]),
            Some(vec![
                "/tmp/my repo".into(),
                "--quiet".into(),
                "fork".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--name=feat/c".into(),
                "--".into(),
                "mono/feat-a".into(),
            ])
        );
        assert_eq!(
            plan_leave(&state, &subdir, &["fork", "feat/a"]),
            Some(vec![
                "/tmp/my repo".into(),
                "fork".into(),
                "--expected-instance-id=inst-feat-a".into(),
                "--".into(),
                "mono/feat-a".into(),
            ])
        );
        assert!(plan_leave(&state, &subdir, &["fork", "feat-b"]).is_none());
        assert!(plan_leave(&state, &subdir, &["new", "feat-a"]).is_none());

        // Must NOT trigger when burning another workspace, another repo, outside a workspace, or on --help/bad flags.
        assert!(plan_leave(&state, &subdir, &["burn", "feat-b"]).is_none());
        // Or when the target is another workspace's full name, which may be gone by now.
        let similar = mk_ws("mono", "mono-feat-c", Some("mono/feat-c"));
        let inside = similar.mount_point.clone();
        state.workspaces.insert(similar.key(), similar);
        assert!(plan_leave(&state, &inside, &["burn", "mono/feat-c"]).is_none());
        assert!(plan_leave(&state, &subdir, &["burn", "--all", "-r", "other"]).is_none());
        assert!(plan_leave(&state, &subdir, &["burn", "--help"]).is_none());
        assert!(plan_leave(&state, &subdir, &["burn", "--no-such-flag"]).is_none());
        assert!(plan_leave(&state, &host, &["burn"]).is_none());
    }
}
