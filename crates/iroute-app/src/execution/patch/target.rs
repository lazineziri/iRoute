use std::{
    ffi::{OsStr, OsString},
    fs::{File, Metadata},
    io::{Read, Write},
    os::unix::fs::MetadataExt,
    path::Path,
};

use iroute_core::{Security, report::PatchFile};
use rustix::{
    fs::{self, AtFlags, Mode, OFlags, RenameFlags},
    io::Errno,
};

use crate::{
    ProjectPaths,
    execution::RunError,
    execution_files::{authorized_output, digest, relative_path},
};

use super::{MAX_FILE_BYTES, stale_patch};

pub(super) struct Target {
    directory: File,
    name: OsString,
    staging_name: String,
}

pub(super) struct Snapshot {
    file: File,
    metadata: Metadata,
    pub bytes: Vec<u8>,
    pub hash: String,
}

impl Target {
    pub fn open(
        paths: &ProjectPaths,
        security: &Security,
        file: &PatchFile,
        run_id: &str,
    ) -> Result<Self, RunError> {
        let path = authorized_output(paths, security, Path::new(&file.path))?;
        let relative = relative_path(&paths.root, &path).ok_or_else(stale_patch)?;
        let name = relative.file_name().ok_or_else(stale_patch)?.to_owned();
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = fs::open(&paths.root, flags, Mode::empty()).map_err(|_| stale_patch())?;
        let mut directory = File::from(root);
        for component in relative.parent().ok_or_else(stale_patch)?.components() {
            let fd = fs::openat(&directory, component.as_os_str(), flags, Mode::empty())
                .map_err(|_| stale_patch())?;
            directory = File::from(fd);
        }
        Ok(Self {
            directory,
            name,
            staging_name: format!(".iroute-patch-{run_id}"),
        })
    }

    pub fn current(&self) -> Result<Option<Snapshot>, RunError> {
        self.snapshot(&self.name)
    }

    pub fn staged(&self) -> Result<Option<Snapshot>, RunError> {
        self.snapshot(OsStr::new(&self.staging_name))
    }

    fn snapshot(&self, name: &OsStr) -> Result<Option<Snapshot>, RunError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match fs::openat(&self.directory, name, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(_) => return Err(file_conflict()),
        };
        let file = File::from(fd);
        let metadata = file.metadata().map_err(|_| file_conflict())?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o7000 != 0 {
            return Err(RunError::denied(
                "Patch targets must be regular files without hard links or special mode bits.",
            ));
        }
        let mut bytes = Vec::new();
        (&file)
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| file_conflict())?;
        let current = file.metadata().map_err(|_| file_conflict())?;
        if bytes.len() as u64 > MAX_FILE_BYTES || !same_snapshot(&metadata, &current) {
            return Err(file_conflict());
        }
        let hash = digest(&bytes);
        Ok(Some(Snapshot {
            file,
            metadata,
            bytes,
            hash,
        }))
    }

    pub fn stage(&self, baseline: &Snapshot, replacement: &[u8]) -> Result<(), RunError> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let fd = fs::openat(
            &self.directory,
            self.staging_name.as_str(),
            flags,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|_| file_conflict())?;
        let mut stage = File::from(fd);
        let result = self.populate_stage(&mut stage, baseline, replacement);
        if let Err(error) = result {
            let _ = fs::unlinkat(
                &self.directory,
                self.staging_name.as_str(),
                AtFlags::empty(),
            );
            return Err(error);
        }
        Ok(())
    }

    fn populate_stage(
        &self,
        stage: &mut File,
        baseline: &Snapshot,
        replacement: &[u8],
    ) -> Result<(), RunError> {
        let metadata = stage.metadata().map_err(|_| file_conflict())?;
        if metadata.uid() != baseline.metadata.uid() || metadata.gid() != baseline.metadata.gid() {
            return Err(RunError::denied(
                "iRoute cannot preserve the patch target's owner and group.",
            ));
        }
        stage
            .write_all(replacement)
            .map_err(|_| RunError::io("Could not write the staged patch."))?;
        fs::fchmod(
            &*stage,
            Mode::from_raw_mode((baseline.metadata.mode() & 0o777) as fs::RawMode),
        )
        .map_err(|_| RunError::io("Could not preserve the patch target's permissions."))?;
        copy_attributes(&baseline.file, stage)?;
        stage
            .sync_all()
            .map_err(|_| RunError::io("Could not sync the staged patch."))?;
        self.sync()
    }

    pub fn exchange(
        &self,
        reopened: &Self,
        baseline: &Snapshot,
        patch: &PatchFile,
    ) -> Result<(), RunError> {
        let directory = self.directory.metadata().map_err(|_| file_conflict())?;
        let current_directory = reopened.directory.metadata().map_err(|_| file_conflict())?;
        if file_identity(&directory) != file_identity(&current_directory)
            || !self.current()?.is_some_and(|current| {
                current.hash == patch.before_sha256
                    && same_snapshot(&baseline.metadata, &current.metadata)
            })
            || !self
                .staged()?
                .is_some_and(|staged| staged.hash == patch.after_sha256)
        {
            return Err(stale_patch());
        }
        fs::renameat_with(&self.directory, self.staging_name.as_str(), &self.directory, &self.name, RenameFlags::EXCHANGE)
            .map_err(|_| RunError::recovery("patch_exchange_failed", "The filesystem did not complete the atomic exchange. Run 'iroute resume' to inspect the outcome."))?;
        let displaced = self.staged()?.ok_or_else(file_conflict)?;
        if displaced.hash != patch.before_sha256
            || file_identity(&displaced.metadata) != file_identity(&baseline.metadata)
        {
            return Err(file_conflict());
        }
        self.sync()
    }

    pub fn remove_staged(&self, expected_hash: &str) -> Result<(), RunError> {
        if let Some(staged) = self.staged()? {
            if staged.hash != expected_hash {
                return Err(file_conflict());
            }
            fs::unlinkat(
                &self.directory,
                self.staging_name.as_str(),
                AtFlags::empty(),
            )
            .map_err(|_| RunError::io("Could not clean up the patch staging file."))?;
        }
        self.sync()
    }

    pub fn sync(&self) -> Result<(), RunError> {
        self.directory
            .sync_all()
            .map_err(|_| RunError::io("Could not sync the patch target directory."))
    }
}

fn file_identity(metadata: &Metadata) -> (u64, u64) {
    (metadata.dev(), metadata.ino())
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    file_identity(before) == file_identity(after)
        && before.len() == after.len()
        && before.mode() == after.mode()
        && before.uid() == after.uid()
        && before.gid() == after.gid()
        && before.nlink() == after.nlink()
        && (before.mtime(), before.mtime_nsec()) == (after.mtime(), after.mtime_nsec())
        && (before.ctime(), before.ctime_nsec()) == (after.ctime(), after.ctime_nsec())
}

#[cfg(target_os = "macos")]
fn copy_attributes(source: &File, target: &File) -> Result<(), RunError> {
    let state = fs::copyfile_state_alloc()
        .map_err(|_| RunError::io("Could not allocate file metadata state."))?;
    // Both descriptors and the copyfile state are valid until the call returns.
    let copied = unsafe {
        fs::fcopyfile(
            source,
            target,
            state,
            fs::CopyfileFlags::ACL | fs::CopyfileFlags::XATTR,
        )
    };
    // SAFETY: This is the state allocated above and it is freed once.
    let released = unsafe { fs::copyfile_state_free(state) };
    copied
        .and(released)
        .map_err(|_| RunError::io("Could not preserve patch target metadata."))
}

#[cfg(target_os = "linux")]
fn copy_attributes(source: &File, target: &File) -> Result<(), RunError> {
    for file in [source, target] {
        match fs::flistxattr_query(file) {
            Ok(0) | Err(Errno::NOTSUP) => {}
            _ => {
                return Err(RunError::denied(
                    "Patch application cannot preserve extended file attributes on this filesystem.",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn file_conflict() -> RunError {
    RunError::recovery(
        "effect_conflict",
        "The patch target or its staging file differs from the journal. Inspect both files before continuing.",
    )
}
