use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Stable machine-readable error codes returned in JSON responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCode {
    #[serde(rename = "E_UNTRUSTED_CONFIG")]
    UntrustedConfig,
    #[serde(rename = "E_PATH_ESCAPE")]
    PathEscape,
    #[serde(rename = "E_PORT_HELD")]
    PortHeld,
    #[serde(rename = "E_DIRTY_WORKTREE")]
    DirtyWorktree,
    #[serde(rename = "E_UNPUSHED_COMMITS")]
    UnpushedCommits,
    #[serde(rename = "E_CROSS_VOLUME")]
    CrossVolume,
    #[serde(rename = "E_MISSING_ENV")]
    MissingEnv,
    #[serde(rename = "E_NOT_A_REPO")]
    NotARepo,
    #[serde(rename = "E_WORKSPACE_NOT_FOUND")]
    WorkspaceNotFound,
    #[serde(rename = "E_INVALID_ARGS")]
    InvalidArgs,
    #[serde(rename = "E_PROVISION_TIMEOUT")]
    ProvisionTimeout,
    #[serde(rename = "E_GIT_FAILED")]
    GitFailed,
    #[serde(rename = "E_IO")]
    Io,
    #[serde(rename = "E_INTERNAL")]
    Internal,
}

/// Compact structured diagnostic emitted to agents when an operation is blocked or fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredError {
    pub code: ErrorCode,
    pub msg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub keys: Vec<String>,
}

impl StructuredError {
    pub fn new(code: ErrorCode, msg: impl Into<String>) -> Self {
        Self {
            code,
            msg: msg.into(),
            fix: None,
            pid: None,
            keys: Vec::new(),
        }
    }

    pub fn with_fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }

    pub fn with_pid(mut self, pid: u32) -> Self {
        self.pid = Some(pid);
        self
    }

    pub fn with_keys(mut self, keys: Vec<String>) -> Self {
        self.keys = keys;
        self
    }
}

#[derive(Debug, Error)]
pub enum WtError {
    #[error("{}: {}", .0.code_str(), .0.msg)]
    Structured(Box<StructuredError>),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
}

impl StructuredError {
    pub fn code_str(&self) -> &'static str {
        match self.code {
            ErrorCode::UntrustedConfig => "E_UNTRUSTED_CONFIG",
            ErrorCode::PathEscape => "E_PATH_ESCAPE",
            ErrorCode::PortHeld => "E_PORT_HELD",
            ErrorCode::DirtyWorktree => "E_DIRTY_WORKTREE",
            ErrorCode::UnpushedCommits => "E_UNPUSHED_COMMITS",
            ErrorCode::CrossVolume => "E_CROSS_VOLUME",
            ErrorCode::MissingEnv => "E_MISSING_ENV",
            ErrorCode::NotARepo => "E_NOT_A_REPO",
            ErrorCode::WorkspaceNotFound => "E_WORKSPACE_NOT_FOUND",
            ErrorCode::InvalidArgs => "E_INVALID_ARGS",
            ErrorCode::ProvisionTimeout => "E_PROVISION_TIMEOUT",
            ErrorCode::GitFailed => "E_GIT_FAILED",
            ErrorCode::Io => "E_IO",
            ErrorCode::Internal => "E_INTERNAL",
        }
    }
}

impl WtError {
    pub fn structured(err: StructuredError) -> Self {
        Self::Structured(Box::new(err))
    }

    pub fn to_structured(&self) -> StructuredError {
        match self {
            Self::Structured(e) => (**e).clone(),
            Self::Io(e) => StructuredError::new(ErrorCode::Io, e.to_string()),
            Self::Json(e) => StructuredError::new(ErrorCode::Internal, e.to_string()),
            Self::Toml(e) => StructuredError::new(ErrorCode::InvalidArgs, e.to_string()),
        }
    }
}

pub type WtResult<T> = Result<T, WtError>;
