use std::{
    fs,
    path::{Path, PathBuf},
};

use iroute_core::Security;

use crate::{
    ProjectPaths,
    execution_files::snapshot_file,
    repository::{git_at, read_git},
    sandbox::stage_file,
};

use super::super::{
    RunError,
    cargo_test::{CargoTestPreview, Source},
};
use super::prepare::Change;

pub(super) struct Worktrees<'a> {
    pub directory: &'a Path,
    pub repository: PathBuf,
}

impl<'a> Worktrees<'a> {
    pub fn init(paths: &ProjectPaths, directory: &'a Path, base: &str) -> Result<Self, RunError> {
        let (ok, output) = read_git(
            paths,
            None,
            &[
                "rev-parse",
                "--path-format=absolute",
                "--git-path",
                "objects",
            ],
        )?;
        let objects = std::str::from_utf8(&output)
            .ok()
            .and_then(|value| value.strip_suffix('\n'))
            .filter(|value| ok && value.starts_with('/') && !value.contains(['\n', '\r']))
            .ok_or_else(worktree_error)?;
        let repository = directory.join("repository.git");
        let format = if base.len() == 40 {
            "--object-format=sha1"
        } else {
            "--object-format=sha256"
        };
        require_git(
            directory,
            &["init", "--bare", "--template=", format, "repository.git"],
        )?;
        fs::write(
            repository.join("objects/info/alternates"),
            format!("{objects}\n"),
        )
        .map_err(|_| worktree_error())?;
        require_git(
            &repository,
            &["cat-file", "-e", &format!("{base}^{{commit}}")],
        )?;
        Ok(Self {
            directory,
            repository,
        })
    }

    pub fn create(&self, branch: &str, base: &str) -> Result<PathBuf, RunError> {
        let path = self.directory.join(branch);
        let name = path.to_str().ok_or_else(worktree_error)?;
        require_git(
            &self.repository,
            &["worktree", "add", "--no-checkout", "-b", branch, name, base],
        )?;
        let (ok, actual) = git_at(&path, None, &["rev-parse", "--verify", "HEAD"])?;
        if !ok || actual.strip_suffix(b"\n") != Some(base.as_bytes()) {
            return Err(worktree_error());
        }
        Ok(path)
    }
}

pub(super) fn populate<'a>(
    root: PathBuf,
    security: &Security,
    sources: &[Source],
    changes: impl IntoIterator<Item = &'a Change>,
    approved: &CargoTestPreview,
) -> Result<Vec<Source>, RunError> {
    for source in sources {
        stage_file(&root, &source.reference.path, &source.bytes)?;
    }
    let mut staged_policy = security.clone();
    staged_policy.allowed_paths = vec![".".into()];
    let worktree = ProjectPaths::new(root, None);
    for change in changes {
        let relative = Path::new(&change.path);
        let (reference, _) = snapshot_file(&worktree, &staged_policy, relative, 256 * 1024)?
            .ok_or_else(worktree_error)?;
        if reference.sha256 != change.before_sha256 {
            return Err(worktree_error());
        }
        // This worktree starts empty and contains only the files copied above.
        fs::write(worktree.root.join(relative), &change.after.bytes)
            .map_err(|_| worktree_error())?;
    }
    approved
        .files
        .iter()
        .map(|expected| {
            let (reference, bytes) = snapshot_file(
                &worktree,
                &staged_policy,
                Path::new(&expected.path),
                2 * 1024 * 1024,
            )?
            .ok_or_else(worktree_error)?;
            if reference != *expected {
                return Err(worktree_error());
            }
            Ok(Source { reference, bytes })
        })
        .collect()
}

fn require_git(directory: &Path, args: &[&str]) -> Result<(), RunError> {
    if git_at(directory, None, args)?.0 {
        Ok(())
    } else {
        Err(worktree_error())
    }
}

fn worktree_error() -> RunError {
    RunError::recovery(
        "batch_worktree_error",
        "Could not create or verify a private Git worktree. The primary source files were untouched.",
    )
}
