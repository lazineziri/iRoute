use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use iroute_core::{Sandbox, Security, report::SourceRef};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use crate::{ProjectPaths, execution::RunError};

pub const MAX_INPUT_BYTES: u64 = 8 * 1024;
pub(crate) const MAX_ARTIFACT_BYTES: usize = 4 * 1024 * 1024;

pub struct Input {
    pub source: SourceRef,
    pub text: String,
    pub first_line: usize,
}

pub fn read_input(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
) -> Result<Input, RunError> {
    read_bounded_input(project, security, path, MAX_INPUT_BYTES)
}

pub(crate) fn read_bounded_input(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
    max_bytes: u64,
) -> Result<Input, RunError> {
    let input = read_bounded_text(project, security, path, max_bytes)?;
    if input.text.trim().is_empty() || input.text.contains('\0') {
        return Err(RunError::invalid(
            "invalid_input",
            "The input must contain readable text.",
        ));
    }
    Ok(input)
}

pub(crate) fn read_bounded_text(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
    max_bytes: u64,
) -> Result<Input, RunError> {
    let relative = scoped_path(&project.root, security, path)?;
    let path = project.root.join(&relative);
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(&path)
        .map_err(|_| RunError::invalid("invalid_input", "Could not open the input file."))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(RunError::invalid(
            "invalid_input",
            "The input must be a regular file.",
        ));
    }

    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RunError::invalid("invalid_input", "Could not read the input file."))?;
    if bytes.len() as u64 > max_bytes {
        return Err(RunError::budget(
            "The input exceeds this workflow's file size limit.",
        ));
    }
    let sha256 = digest(&bytes);
    let text = String::from_utf8(bytes)
        .map_err(|_| RunError::invalid("invalid_input", "The input must be UTF-8 text."))?;
    let path = relative
        .to_str()
        .ok_or_else(|| RunError::invalid("invalid_input", "The input path must be UTF-8."))?;
    Ok(Input {
        source: SourceRef {
            path: path.to_owned(),
            sha256,
        },
        text,
        first_line: 1,
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn snapshot_file(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
    max_bytes: u64,
) -> Result<Option<(SourceRef, Vec<u8>)>, RunError> {
    use rustix::{
        fs::{self, Mode, OFlags},
        io::Errno,
    };
    use std::os::unix::fs::MetadataExt;
    let relative = match scoped_path(&project.root, security, path) {
        Ok(relative) => relative,
        Err(error) if error.exit == 4 => return Ok(None),
        Err(error) => return Err(error),
    };
    let name = relative
        .file_name()
        .ok_or_else(|| RunError::denied("Invalid tracked source path."))?;
    let base = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let dirs = base | OFlags::DIRECTORY;
    let parent = relative
        .parent()
        .ok_or_else(|| RunError::denied("Invalid tracked source path."))?;
    let mut directory = fs::open(&project.root, dirs, Mode::empty())
        .map_err(|_| RunError::io("Could not open the project root."))?;
    for part in parent.components() {
        directory = match fs::openat(&directory, part.as_os_str(), dirs, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(None),
            Err(_) => return Err(RunError::io("Could not open a tracked source directory.")),
        };
    }
    let file = match fs::openat(&directory, name, base, Mode::empty()) {
        Ok(fd) => File::from(fd),
        Err(Errno::NOENT | Errno::LOOP) => return Ok(None),
        Err(_) => return Err(RunError::io("Could not open a tracked source file.")),
    };
    let meta = file
        .metadata()
        .map_err(|_| RunError::io("Could not inspect a tracked source file."))?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| RunError::io("Could not read a tracked source file."))?;
    if bytes.len() as u64 > max_bytes {
        return Err(RunError::budget(
            "A source file exceeds the snapshot size limit.",
        ));
    }
    let path = relative
        .to_str()
        .ok_or_else(|| RunError::denied("Invalid tracked source path."))?;
    Ok(Some((
        SourceRef {
            path: path.into(),
            sha256: digest(&bytes),
        },
        bytes,
    )))
}

pub fn output_path(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
) -> Result<PathBuf, RunError> {
    let output = authorized_output(project, security, path)?;
    match fs::symlink_metadata(&output) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(output),
        Ok(_) => Err(RunError::invalid(
            "output_exists",
            "The output path already exists.",
        )),
        Err(_) => Err(RunError::io("Could not inspect the output path.")),
    }
}

pub fn authorized_output(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
) -> Result<PathBuf, RunError> {
    if security.sandbox == Sandbox::ReadOnly {
        return Err(RunError::denied(
            "The read-only policy disallows an export into the workspace.",
        ));
    }
    let output = inspect_output_path(project, security, path)?;
    let parent = output
        .parent()
        .ok_or_else(|| RunError::denied("Invalid output path."))?;
    if !parent.is_dir() {
        return Err(RunError::invalid(
            "invalid_output",
            "The output directory must already exist.",
        ));
    }
    Ok(output)
}

pub fn inspect_output_path(
    project: &ProjectPaths,
    security: &Security,
    path: &Path,
) -> Result<PathBuf, RunError> {
    Ok(project
        .root
        .join(scoped_path(&project.root, security, path)?))
}

pub(crate) fn scoped_path(
    root: &Path,
    security: &Security,
    path: &Path,
) -> Result<PathBuf, RunError> {
    let relative = relative_path(root, path)
        .filter(|path| path.file_name().is_some())
        .ok_or_else(|| RunError::denied("Input and output files must be inside the workspace."))?;
    let allowed = security.allowed_paths.iter().any(|scope| {
        relative_path(root, Path::new(scope)).is_some_and(|allowed| relative.starts_with(allowed))
    });
    if !allowed {
        return Err(RunError::denied(
            "The configured path policy disallows this file.",
        ));
    }

    let mut checked = root.to_path_buf();
    for part in relative.components() {
        let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
        if matches!(
            name.as_str(),
            ".git"
                | ".iroute"
                | ".ssh"
                | ".aws"
                | ".gnupg"
                | ".netrc"
                | ".npmrc"
                | "id_rsa"
                | "id_ed25519"
        ) || name.starts_with(".env")
            || name.starts_with(".iroute-patch-")
            || name.ends_with(".pem")
            || name.ends_with(".key")
            || name.ends_with(".p12")
        {
            return Err(RunError::denied(
                "The path refers to a protected workspace file.",
            ));
        }
        checked.push(part);
        if fs::symlink_metadata(&checked).is_ok_and(|metadata| metadata.is_symlink()) {
            return Err(RunError::denied(
                "The input or output path cannot contain symlinks.",
            ));
        }
    }
    Ok(relative)
}

pub(crate) fn relative_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let path = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let mut normalized = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(normalized)
}

pub fn ensure_state_directory(path: &Path) -> Result<(), RunError> {
    match fs::create_dir(path) {
        Ok(()) => sync_directory(
            path.parent()
                .ok_or_else(|| RunError::io("Invalid state directory."))?,
        ),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => check_state_directory(path),
        Err(_) => Err(RunError::io("Could not create the state directory.")),
    }
}

pub fn check_state_directory(path: &Path) -> Result<(), RunError> {
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir()) {
        Ok(())
    } else {
        Err(RunError::recovery(
            "effect_conflict",
            "A run directory is missing or is not a regular directory.",
        ))
    }
}

pub fn lock_run(paths: &ProjectPaths, run_id: &str) -> Result<File, RunError> {
    let lock = open_run_lock(paths, run_id, true)?
        .ok_or_else(|| RunError::io("Could not create the run lock."))?;
    if try_lock(&lock)? {
        Ok(lock)
    } else {
        Err(RunError::recovery(
            "run_active",
            "The run is active in another process.",
        ))
    }
}

pub fn run_is_active(paths: &ProjectPaths, run_id: &str) -> Result<bool, RunError> {
    match open_run_lock(paths, run_id, false)? {
        Some(lock) => Ok(!try_lock(&lock)?),
        None => Ok(false),
    }
}

fn open_run_lock(
    paths: &ProjectPaths,
    run_id: &str,
    create: bool,
) -> Result<Option<File>, RunError> {
    let directory = paths.project.with_file_name("state.db.locks");
    if create {
        ensure_state_directory(&directory)?;
    } else {
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            _ => check_state_directory(&directory)?,
        }
    }
    let path = directory.join(run_id);
    if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
        return Err(RunError::denied("The run lock must be a regular file."));
    }
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .create(create)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let lock = match options.open(path) {
        Ok(lock) => lock,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(RunError::io("Could not open the run lock.")),
    };
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(RunError::denied("The run lock must be a regular file."));
    }
    Ok(Some(lock))
}

fn try_lock(lock: &File) -> Result<bool, RunError> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(_)) => Err(RunError::io("Could not lock the run.")),
    }
}

pub fn report_hash(path: &Path) -> Result<Option<String>, RunError> {
    Ok(report_bytes(path)?.map(|contents| digest(&contents)))
}

pub(crate) fn report_bytes(path: &Path) -> Result<Option<Vec<u8>>, RunError> {
    report_bytes_bounded(path, MAX_ARTIFACT_BYTES as u64)
}

pub(crate) fn report_bytes_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, RunError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(metadata) if metadata.is_file() => {}
        _ => {
            return Err(RunError::recovery(
                "effect_conflict",
                "A report destination is not a regular file.",
            ));
        }
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| RunError::io("Could not inspect the report contents."))?;
    if !file.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(RunError::recovery(
            "effect_conflict",
            "A report destination is not a regular file.",
        ));
    }
    let mut contents = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut contents)
        .map_err(|_| RunError::io("Could not read the report contents."))?;
    if contents.len() as u64 > max_bytes {
        return Err(RunError::recovery(
            "effect_conflict",
            "An existing report exceeds the size limit.",
        ));
    }
    Ok(Some(contents))
}

pub fn write_once(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let parent = path
        .parent()
        .ok_or_else(|| RunError::io("Invalid output directory."))?;
    let mut temp = NamedTempFile::new_in(parent)
        .map_err(|_| RunError::io("Could not stage the output file."))?;
    temp.write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|_| RunError::io("Could not write the output file."))?;
    temp.persist_noclobber(path).map_err(|error| {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            RunError::invalid("output_exists", "The output path already exists.")
        } else {
            RunError::io("Could not publish the output file.")
        }
    })?;
    sync_directory(parent)
}

pub fn sync_directory(path: &Path) -> Result<(), RunError> {
    #[cfg(unix)]
    fs::File::open(path)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| RunError::io("Could not sync the output directory."))?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
