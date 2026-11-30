use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use tempfile::NamedTempFile;

use crate::AppError;

const PROJECT_DIR: &str = ".iroute";
const IGNORE_RULES: [&str; 3] = [
    "/.iroute/config.local.toml",
    "/.iroute/state.db*",
    "/.iroute/artifacts/",
];

pub struct ProjectPaths {
    pub root: PathBuf,
    pub user: Option<PathBuf>,
    pub project: PathBuf,
    pub local: PathBuf,
}

#[derive(Serialize)]
pub struct ConfigPath {
    pub scope: &'static str,
    pub path: Option<PathBuf>,
    pub exists: bool,
}

impl ProjectPaths {
    pub fn discover(explicit: Option<&Path>, cwd: &Path) -> Result<Self, AppError> {
        let cwd = explicit.unwrap_or(cwd);
        let resolved = cwd
            .canonicalize()
            .map_err(|_| AppError::invalid(cwd, "project directory is unavailable"))?;
        if !resolved.is_dir() {
            return Err(AppError::invalid(cwd, "project path must be a directory"));
        }
        let root = if explicit.is_some() {
            &resolved
        } else {
            resolved
                .ancestors()
                .find(|dir| {
                    dir.join(".git").exists() || dir.join(PROJECT_DIR).join("config.toml").exists()
                })
                .unwrap_or(&resolved)
        };

        let user_dir = if cfg!(any(target_os = "macos", target_os = "windows")) {
            "iRoute"
        } else {
            "iroute"
        };
        Ok(Self::new(
            root.to_owned(),
            dirs::config_dir().map(|dir| dir.join(user_dir).join("config.toml")),
        ))
    }

    pub fn new(root: PathBuf, user: Option<PathBuf>) -> Self {
        let state = root.join(PROJECT_DIR);
        Self {
            root,
            user,
            project: state.join("config.toml"),
            local: state.join("config.local.toml"),
        }
    }

    pub fn config_files(&self) -> Result<[ConfigPath; 3], AppError> {
        let user_exists = match &self.user {
            Some(path) => Self::config_exists(path, false)?,
            None => false,
        };
        Ok([
            ConfigPath {
                scope: "user",
                path: self.user.clone(),
                exists: user_exists,
            },
            ConfigPath {
                scope: "project",
                path: Some(self.project.clone()),
                exists: Self::config_exists(&self.project, true)?,
            },
            ConfigPath {
                scope: "project-local",
                path: Some(self.local.clone()),
                exists: Self::config_exists(&self.local, true)?,
            },
        ])
    }

    pub(crate) fn config_exists(path: &Path, project: bool) -> Result<bool, AppError> {
        if project {
            let parent = path
                .parent()
                .ok_or(AppError::Internal("Missing config directory"))?;
            check_project_dir(parent)?;
            return Ok(regular_file(path)?.is_some());
        }

        match fs::metadata(path) {
            Ok(metadata) if metadata.is_file() => Ok(true),
            Ok(_) => Err(AppError::invalid(path, "expected a regular config file")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(AppError::io(path, "inspect", error)),
        }
    }
}

#[derive(Serialize)]
pub struct InitResult {
    pub project: PathBuf,
    pub config_path: PathBuf,
    pub config: &'static str,
    pub gitignore_updated: bool,
}

pub fn init(paths: &ProjectPaths, force: bool) -> Result<InitResult, AppError> {
    let state = paths.root.join(PROJECT_DIR);
    let existing_dir = check_project_dir(&state)?;
    let existing_config = regular_file(&paths.project)?;
    let ignore = paths.root.join(".gitignore");
    regular_file(&ignore)?;

    if !existing_dir {
        match fs::create_dir(&state) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                check_project_dir(&state)?;
            }
            Err(error) => return Err(AppError::io(&state, "create", error)),
        }
    }
    let gitignore_updated = ensure_ignore_rules(&ignore)?;

    let config = if existing_config.is_some() && !force {
        "preserved"
    } else {
        write_config(&state, &paths.project, existing_config, force)?
    };
    Ok(InitResult {
        project: paths.root.clone(),
        config_path: paths.project.clone(),
        config,
        gitignore_updated,
    })
}

fn check_project_dir(path: &Path) -> Result<bool, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(true),
        Ok(_) => Err(AppError::invalid(
            path,
            "expected a directory without symlinks",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(AppError::io(path, "inspect", error)),
    }
}

fn regular_file(path: &Path) -> Result<Option<Metadata>, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(Some(metadata)),
        Ok(_) => Err(AppError::invalid(
            path,
            "expected a regular file without symlinks",
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AppError::io(path, "inspect", error)),
    }
}

fn ensure_ignore_rules(path: &Path) -> Result<bool, AppError> {
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options
        .open(path)
        .map_err(|error| AppError::io(path, "open", error))?;
    let metadata = file
        .metadata()
        .map_err(|error| AppError::io(path, "inspect", error))?;
    if !metadata.is_file() {
        return Err(AppError::invalid(
            path,
            "expected a regular .gitignore file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(AppError::invalid(
                path,
                "expected a .gitignore file without hard links",
            ));
        }
    }
    file.lock()
        .map_err(|error| AppError::io(path, "lock", error))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| AppError::io(path, "read", error))?;

    let newline = if bytes.windows(2).any(|pair| pair == b"\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let block = format!("{}{newline}", IGNORE_RULES.join(newline));
    if bytes.ends_with(block.as_bytes())
        && (bytes.len() == block.len() || bytes[bytes.len() - block.len() - 1] == b'\n')
    {
        return Ok(false);
    }
    let prefix = if bytes.is_empty() || bytes.ends_with(b"\n") {
        ""
    } else {
        newline
    };
    file.write_all(format!("{prefix}{block}").as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|error| AppError::io(path, "update", error))?;
    Ok(true)
}

fn write_config(
    state: &Path,
    path: &Path,
    existing: Option<Metadata>,
    force: bool,
) -> Result<&'static str, AppError> {
    let mut file = NamedTempFile::new_in(state)
        .map_err(|error| AppError::io(state, "create temp file in", error))?;
    if let Some(metadata) = &existing {
        file.as_file()
            .set_permissions(metadata.permissions())
            .map_err(|error| AppError::io(path, "preserve permissions for", error))?;
    }
    file.write_all(b"# iRoute project settings. Keep credentials in the OS credential store.\nschema_version = 1\n")
        .and_then(|()| file.as_file().sync_all())
        .map_err(|error| AppError::io(path, "write", error))?;

    if force && existing.is_some() {
        regular_file(path)?;
        file.persist(path)
            .map_err(|error| AppError::io(path, "replace", error.error))?;
        return Ok("replaced");
    }

    match file.persist_noclobber(path) {
        Ok(_) => Ok("created"),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            regular_file(path)?;
            Ok("preserved")
        }
        Err(error) => Err(AppError::io(path, "create", error.error)),
    }
}
