//! The error type of every IPC command (serialized as `{ "kind": ..., ... }`).

use gitignored_backup_core::config::ConfigError;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ApiError {
    /// `config.json` could not be loaded (corrupt or written by a newer
    /// version); nothing can be read or changed until the user decides.
    #[error("the settings are not available: {message}")]
    ConfigUnavailable { message: String },
    /// No such setting / session / prompt.
    #[error("not found: {what}")]
    NotFound { what: String },
    /// The setting has error-level validation issues; nothing was saved.
    #[error("the setting is not valid")]
    Invalid { issues: Vec<crate::dto::IssueDto> },
    /// A command argument was not acceptable.
    #[error("{message}")]
    InvalidInput { message: String },
    /// Reading or writing a file failed.
    #[error("{message}")]
    Io { message: String },
    /// The operation needs the worker / the setting, which is busy.
    #[error("another operation is in progress")]
    Busy,
    /// The user cancelled (a dialog or a confirmation).
    #[error("cancelled")]
    Cancelled,
    /// The app is shutting down.
    #[error("the app is quitting")]
    ShuttingDown,
    /// An operation of the core failed; `code` is a stable short code.
    #[error("{message}")]
    Failed { code: String, message: String },
}

impl ApiError {
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::NotFound { what: what.into() }
    }

    pub fn input(message: impl Into<String>) -> Self {
        Self::InvalidInput {
            message: message.into(),
        }
    }

    pub fn io(e: impl std::fmt::Display) -> Self {
        Self::Io {
            message: e.to_string(),
        }
    }

    pub fn failed(code: &str, e: impl std::fmt::Display) -> Self {
        Self::Failed {
            code: code.to_string(),
            message: e.to_string(),
        }
    }
}

impl From<ConfigError> for ApiError {
    fn from(e: ConfigError) -> Self {
        match e {
            ConfigError::Io { .. } => ApiError::io(e),
            other => ApiError::failed("config", other),
        }
    }
}

pub type ApiResult<T> = Result<T, ApiError>;
