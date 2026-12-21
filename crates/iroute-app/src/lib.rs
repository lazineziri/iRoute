pub mod classify;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub mod coding;
mod configuration;
pub mod credentials;
pub mod execution;
mod execution_files;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub mod impact;
mod isolated_model;
mod project;
pub mod readiness;
mod repository;
#[cfg(all(feature = "coding", any(target_os = "linux", target_os = "macos")))]
pub mod repository_index;
pub mod routing;
mod sandbox;
pub mod settings;

pub use configuration::editing::{SettingsScope, edit_settings};
pub use configuration::{ConfigOverrides, EffectiveConfig, ExecutionOverrides};
pub use project::{ConfigPath, InitResult, ProjectPaths, init};

use std::{error::Error, fmt, path::Path};

#[derive(Debug)]
pub enum AppError {
    InvalidConfig(String),
    Io(String),
    Internal(&'static str),
}

impl AppError {
    fn invalid(path: &Path, message: impl fmt::Display) -> Self {
        Self::InvalidConfig(format!("{}: {message}", path.display()))
    }

    fn io(path: &Path, action: &str, error: std::io::Error) -> Self {
        Self::Io(format!("Could not {action} {}: {error}", path.display()))
    }
}

impl fmt::Display for AppError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) | Self::Io(message) => formatter.write_str(message),
            Self::Internal(message) => formatter.write_str(message),
        }
    }
}

impl Error for AppError {}
#[cfg(target_os = "macos")]
pub mod chatgpt;
