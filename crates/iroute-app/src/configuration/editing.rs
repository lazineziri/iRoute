use std::{
    fs,
    fs::OpenOptions,
    io::{self, Write},
};

use tempfile::NamedTempFile;
use toml::Table;
use toml_edit::DocumentMut;

use super::{DEFAULT_CONFIG, decode, merge, parse_layer};
use crate::{AppError, ProjectPaths};

#[derive(Clone, Copy)]
pub enum SettingsScope {
    User,
    Project,
}

pub fn edit_settings(
    paths: &ProjectPaths,
    scope: SettingsScope,
    update: impl FnOnce(&mut DocumentMut) -> Result<(), AppError>,
) -> Result<(), AppError> {
    let path = match scope {
        SettingsScope::User => paths
            .user
            .as_ref()
            .ok_or(AppError::Internal("User config directory unavailable"))?,
        SettingsScope::Project => {
            if !ProjectPaths::config_exists(&paths.project, true)? {
                return Err(AppError::invalid(
                    &paths.project,
                    "Run 'iroute init' before changing project settings",
                ));
            }
            &paths.project
        }
    };
    let directory = path
        .parent()
        .ok_or(AppError::Internal("Config directory unavailable"))?;
    if matches!(scope, SettingsScope::User) {
        fs::create_dir_all(directory).map_err(|error| AppError::io(directory, "create", error))?;
    }
    let lock_name = if matches!(scope, SettingsScope::Project) {
        "state.db.settings.lock"
    } else {
        "config.toml.lock"
    };
    let lock_path = directory.join(lock_name);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = options
        .open(&lock_path)
        .map_err(|error| AppError::io(&lock_path, "open", error))?;
    if !lock
        .metadata()
        .map_err(|error| AppError::io(&lock_path, "inspect", error))?
        .is_file()
    {
        return Err(AppError::invalid(
            &lock_path,
            "expected a regular lock file",
        ));
    }
    lock.lock()
        .map_err(|error| AppError::io(&lock_path, "lock", error))?;

    let meta = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Some(meta),
        Ok(_) => {
            return Err(AppError::invalid(
                path,
                "expected a regular config file without symlinks",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(AppError::io(path, "inspect", error)),
    };
    let source = if meta.is_some() {
        fs::read_to_string(path).map_err(|error| AppError::io(path, "read", error))?
    } else {
        "schema_version = 1\n".to_owned()
    };
    let mut document: DocumentMut = source
        .parse()
        .map_err(|_| AppError::invalid(path, "Malformed TOML"))?;
    update(&mut document)?;
    let replacement = document.to_string();

    let mut merged = DEFAULT_CONFIG
        .parse::<Table>()
        .map_err(|_| AppError::Internal("Invalid compiled defaults"))?;
    for layer in [
        paths.user.as_deref(),
        Some(paths.project.as_path()),
        Some(paths.local.as_path()),
    ]
    .into_iter()
    .flatten()
    {
        if layer == path {
            merge(&mut merged, parse_layer(&replacement, path)?);
        } else if ProjectPaths::config_exists(
            layer,
            layer != paths.user.as_deref().unwrap_or(path),
        )? {
            let text =
                fs::read_to_string(layer).map_err(|error| AppError::io(layer, "read", error))?;
            merge(&mut merged, parse_layer(&text, layer)?);
        } else {
            continue;
        }
        decode(merged.clone()).map_err(|message| AppError::invalid(layer, message))?;
    }

    if replacement == source && meta.is_some() {
        return Ok(());
    }
    let mut staged = NamedTempFile::new_in(directory)
        .map_err(|error| AppError::io(directory, "stage a config file in", error))?;
    if let Some(meta) = meta {
        staged
            .as_file()
            .set_permissions(meta.permissions())
            .map_err(|error| AppError::io(path, "set permissions for", error))?;
    }
    staged
        .write_all(replacement.as_bytes())
        .and_then(|()| staged.as_file().sync_all())
        .map_err(|error| AppError::io(path, "write", error))?;
    staged
        .persist(path)
        .map_err(|error| AppError::io(path, "publish", error.error))?;
    #[cfg(unix)]
    fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|error| AppError::io(directory, "sync", error))?;
    Ok(())
}
