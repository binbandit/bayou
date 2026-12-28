use std::process::ExitCode;

use thiserror::Error;

pub type Result<T> = std::result::Result<T, BayouError>;

#[derive(Debug, Error)]
pub enum BayouError {
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),

    #[error("repository '{0}' is not initialized in bayou (run `bayou init` first)")]
    RepoNotFound(String),

    #[error("repository '{0}' is already initialized")]
    RepoAlreadyExists(String),

    #[error("workspace '{0}' not found")]
    WorkspaceNotFound(String),

    #[error("workspace '{target}' not found; to burn '{found}', use its full name")]
    OtherWorkspace { target: String, found: String },

    #[error("workspace '{0}' already exists")]
    WorkspaceAlreadyExists(String),

    #[error("workspace '{name}' has unsaved work ({reason}); {hint}")]
    DirtyWorkspace {
        name: String,
        reason: String,
        hint: String,
    },

    #[error(
        "workspace '{name}' is busy ({detail}); close what is using it, or leave its folder, then try again"
    )]
    BusyWorkspace { name: String, detail: String },

    #[error(
        "workspace '{name}' is currently unmounted (e.g. after reboot); run `bayou resume {name}` to remount, `bayou burn {name} --save <branch>` to recover commits, or `--force` to discard"
    )]
    UnmountedWorkspace { name: String },

    #[error("command `{cmd}` failed (exit {code:?}): {stderr}")]
    CommandFailed {
        cmd: String,
        code: Option<i32>,
        stderr: String,
    },

    #[error("git error: {0}")]
    Git(String),

    #[error("storage backend error: {0}")]
    Backend(String),

    #[error("state error: {0}")]
    State(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl BayouError {
    /// Backends only know a busy volume by its path.
    pub(crate) fn for_workspace(self, key: &str) -> Self {
        match self {
            Self::BusyWorkspace { detail, .. } => Self::BusyWorkspace {
                name: key.to_owned(),
                detail,
            },
            other => other,
        }
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::UnsupportedPlatform(_) => "unsupported_platform",
            Self::RepoNotFound(_) => "repo_not_found",
            Self::RepoAlreadyExists(_) => "repo_already_exists",
            Self::WorkspaceNotFound(_) | Self::OtherWorkspace { .. } => "workspace_not_found",
            Self::WorkspaceAlreadyExists(_) => "workspace_already_exists",
            Self::DirtyWorkspace { .. } => "dirty_workspace",
            Self::BusyWorkspace { .. } => "busy_workspace",
            Self::UnmountedWorkspace { .. } => "unmounted_workspace",
            Self::CommandFailed { .. } => "command_failed",
            Self::Git(_) => "git_error",
            Self::Backend(_) => "backend_error",
            Self::State(_) => "state_error",
            Self::Config(_) => "config_error",
            Self::InvalidInput(_) => "invalid_input",
            Self::Io(_) => "io_error",
        }
    }

    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::InvalidInput(_) | Self::Config(_) => ExitCode::from(2),
            Self::DirtyWorkspace { .. } | Self::UnmountedWorkspace { .. } => ExitCode::from(3),
            Self::RepoNotFound(_) | Self::WorkspaceNotFound(_) | Self::OtherWorkspace { .. } => {
                ExitCode::from(4)
            }
            Self::UnsupportedPlatform(_) => ExitCode::from(5),
            Self::BusyWorkspace { .. } => ExitCode::from(6),
            _ => ExitCode::FAILURE,
        }
    }
}
