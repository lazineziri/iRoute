use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
};

use iroute_core::Config;
use iroute_storage::{
    IndexChanges, IndexFile, IndexFileKind, IndexMetadata, RepositoryIndex, Store,
};
use serde::Serialize;
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::{
    ProjectPaths,
    execution::{RunError, json_digest, likely_secret, project_state_path, root_name},
    execution_files::{digest, ensure_state_directory, scoped_path, snapshot_file},
    repository::{read_git, safe_source_name},
};

const SCANNER_VERSION: u32 = 1;
const MAX_FILES: usize = 4096;
pub(crate) const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Serialize)]
pub struct IndexStatus {
    pub project: String,
    pub scanner_version: u32,
    pub state: &'static str,
    pub indexed_fingerprint: Option<String>,
    pub current_fingerprint: String,
    pub head: Option<String>,
    pub dirty: bool,
    pub files: usize,
    pub toolchains: BTreeSet<&'static str>,
}

#[derive(Serialize)]
pub struct IndexUpdate {
    #[serde(flatten)]
    pub status: IndexStatus,
    pub changes: IndexChanges,
}

#[derive(Serialize)]
pub struct RepositoryMap {
    #[serde(flatten)]
    pub status: IndexStatus,
    pub depth: u8,
    pub directories: BTreeMap<String, usize>,
    pub manifests: BTreeMap<String, IndexFile>,
}

pub fn update(
    paths: &ProjectPaths,
    config: &Config,
    refresh: bool,
) -> Result<IndexUpdate, RunError> {
    let root = root_name(paths)?;
    let project = digest(root.as_bytes());
    let previous = load(paths, &project)?;
    let snapshot = scan(paths, config)?;
    let state = project_state_path(paths)?;
    let directory = state
        .parent()
        .ok_or_else(|| RunError::io("Missing state directory."))?;
    ensure_state_directory(directory)?;
    let changes = Store::open(&state)?
        .update_repository_index(
            &project,
            root,
            previous.as_ref().map(|index| index.fingerprint.as_str()),
            &snapshot,
            refresh,
        )?
        .ok_or_else(|| {
            RunError::recovery(
                "index_changed",
                "Another scan updated the index. Retry 'iroute repo index'.",
            )
        })?;
    Ok(IndexUpdate {
        status: summarize(root, Some(&snapshot), &snapshot),
        changes,
    })
}

pub fn status(paths: &ProjectPaths, config: &Config) -> Result<IndexStatus, RunError> {
    let root = root_name(paths)?;
    let previous = load(paths, &digest(root.as_bytes()))?;
    let current = scan(paths, config)?;
    Ok(summarize(root, previous.as_ref(), &current))
}

pub fn map(paths: &ProjectPaths, config: &Config, depth: u8) -> Result<RepositoryMap, RunError> {
    let root = root_name(paths)?;
    let stored = load(paths, &digest(root.as_bytes()))?.ok_or_else(|| {
        RunError::invalid(
            "index_missing",
            "Run 'iroute repo index' to create a repository map.",
        )
    })?;
    let current = scan(paths, config)?;
    if stored != current {
        return Err(RunError::recovery(
            "index_stale",
            "The repository index is stale. Run 'iroute repo index' to update the map.",
        ));
    }
    let status = summarize(root, Some(&stored), &current);
    let mut directories = BTreeMap::new();
    let mut manifests = BTreeMap::new();
    for (name, file) in stored.files {
        let parent = Path::new(&name).parent().unwrap_or_else(|| Path::new(""));
        let directory = parent
            .components()
            .take(depth as usize)
            .collect::<std::path::PathBuf>();
        let name_for_group = if directory.as_os_str().is_empty() {
            "."
        } else {
            directory.to_str().unwrap_or(".")
        };
        *directories.entry(name_for_group.to_owned()).or_default() += 1;
        if !matches!(
            file.kind,
            IndexFileKind::RustSource | IndexFileKind::TypeScriptSource
        ) {
            manifests.insert(name, file);
        }
    }
    Ok(RepositoryMap {
        status,
        depth,
        directories,
        manifests,
    })
}

fn load(paths: &ProjectPaths, project: &str) -> Result<Option<RepositoryIndex>, RunError> {
    ProjectPaths::config_exists(&paths.project, true)
        .map_err(|_| RunError::denied("The project state directory is not safe to use."))?;
    let state = project_state_path(paths)?;
    match state.symlink_metadata() {
        Ok(_) => Ok(Store::open_read_only(&state)?.repository_index(project)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(RunError::io("Could not inspect the repository index.")),
    }
}

fn summarize(
    root: &str,
    stored: Option<&RepositoryIndex>,
    current: &RepositoryIndex,
) -> IndexStatus {
    let state = match stored {
        Some(index) if index == current => "fresh",
        Some(_) => "stale",
        None => "missing",
    };
    let toolchains = current
        .files
        .values()
        .filter_map(|file| match file.kind {
            IndexFileKind::CargoManifest => Some("cargo"),
            IndexFileKind::TypeScriptSource | IndexFileKind::TypeScriptConfig => Some("typescript"),
            _ => None,
        })
        .collect();
    IndexStatus {
        project: root.into(),
        scanner_version: SCANNER_VERSION,
        state,
        indexed_fingerprint: stored.map(|index| index.fingerprint.clone()),
        current_fingerprint: current.fingerprint.clone(),
        head: current.metadata.head.clone(),
        dirty: current.metadata.dirty,
        files: current.files.len(),
        toolchains,
    }
}

pub(crate) fn scan(paths: &ProjectPaths, config: &Config) -> Result<RepositoryIndex, RunError> {
    scan_sources(paths, config, |_, _, _| Ok(()))
}

pub(crate) fn scan_sources(
    paths: &ProjectPaths,
    config: &Config,
    mut visit: impl FnMut(&str, &IndexFile, &str) -> Result<(), RunError>,
) -> Result<RepositoryIndex, RunError> {
    let work_tree = paths
        .root
        .ancestors()
        .find(|path| path.join(".git").exists())
        .ok_or_else(|| {
            RunError::invalid(
                "not_git_repository",
                "Repository indexing requires a Git worktree.",
            )
        })?;
    let head = git_head(paths, work_tree)?;
    let tracked_args = ["ls-files", "--stage", "-z", "--", "."];
    let untracked_args = [
        "ls-files",
        "--others",
        "--exclude-standard",
        "--exclude=.iroute/",
        "--exclude=target/",
        "--exclude=dist/",
        "--exclude=node_modules/",
        "-z",
        "--",
        ".",
    ];
    let ignores_args = [
        "ls-files",
        "--cached",
        "--ignored",
        "--exclude-standard",
        "-z",
        "--",
        ".",
    ];
    let tracked = git_listing(paths, work_tree, &tracked_args)?;
    let untracked = git_listing(paths, work_tree, &untracked_args)?;
    let ignores = git_listing(paths, work_tree, &ignores_args)?;
    let ignored: BTreeSet<_> = git_records(&ignores).collect();
    let committed = if let Some(head) = &head {
        git_listing(paths, work_tree, &["ls-tree", "-r", "-z", head, "--", "."])?
    } else {
        Vec::new()
    };
    let eligible = |name: &str| {
        if ignored.contains(name) {
            return None;
        }
        let kind = source_kind(name)?;
        scoped_path(&paths.root, &config.security, Path::new(name)).ok()?;
        Some(kind)
    };
    let mut previous: BTreeMap<_, _> = git_records(&committed)
        .filter_map(|record| {
            let (header, path) = record.split_once('\t')?;
            let (mode, info) = header.split_once(' ')?;
            let oid = info.strip_prefix("blob ")?;
            (regular_mode(mode) && eligible(path).is_some()).then_some((path, (mode, oid)))
        })
        .collect();
    let mut files = BTreeMap::new();
    let mut dirty = false;
    let mut total = 0;
    let mut candidates: BTreeMap<_, _> = git_records(&tracked)
        .filter_map(|record| record.split_once('\t'))
        .map(|(stage, name)| (name, Some(stage)))
        .collect();
    for name in git_records(&untracked) {
        candidates.entry(name).or_insert(None);
    }
    for (name, staged) in candidates {
        let Some(kind) = eligible(name) else { continue };
        let baseline = previous.remove(name);
        let (mode, rest) = staged
            .and_then(|record| record.split_once(' '))
            .unwrap_or_default();
        let (oid, stage) = rest.split_once(' ').unwrap_or_default();
        if staged.is_some() && !regular_mode(mode) {
            dirty |= baseline.is_some();
            continue;
        }
        let Some((source, bytes)) =
            snapshot_file(paths, &config.security, Path::new(name), MAX_FILE_BYTES)?
        else {
            dirty |= baseline.is_some();
            continue;
        };
        total += bytes.len();
        if total > MAX_TOTAL_BYTES {
            return Err(RunError::budget(
                "The repository exceeds the index limits. Select a narrower project folder.",
            ));
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if text.contains('\0') || likely_secret(text) {
            continue;
        }
        if files.len() >= MAX_FILES {
            return Err(RunError::budget(
                "The repository exceeds the index file count limit. Select a narrower project folder.",
            ));
        }
        dirty |= stage != "0" || baseline != Some((mode, oid)) || blob_id(oid, &bytes) != oid;
        let file = IndexFile {
            sha256: source.sha256,
            bytes: bytes.len(),
            kind,
            package: package_name(kind, text),
        };
        visit(name, &file, text)?;
        files.insert(name.to_owned(), file);
    }
    dirty |= !previous.is_empty();
    if head != git_head(paths, work_tree)?
        || tracked != git_listing(paths, work_tree, &tracked_args)?
        || untracked != git_listing(paths, work_tree, &untracked_args)?
        || ignores != git_listing(paths, work_tree, &ignores_args)?
    {
        return Err(RunError::recovery(
            "repository_changed",
            "Git changed during the scan. Retry the command.",
        ));
    }
    let metadata = IndexMetadata {
        scanner_version: SCANNER_VERSION,
        head,
        dirty,
    };
    let fingerprint = json_digest(&(&metadata, &config.security.allowed_paths, &files))?;
    Ok(RepositoryIndex {
        fingerprint,
        metadata,
        files,
    })
}

fn git_listing(paths: &ProjectPaths, root: &Path, args: &[&str]) -> Result<Vec<u8>, RunError> {
    let (success, output) = read_git(paths, Some(root), args)?;
    if !success {
        return Err(RunError::invalid(
            "git_index_unavailable",
            "Could not inspect the Git worktree and index.",
        ));
    }
    Ok(output)
}

pub(crate) fn git_head(paths: &ProjectPaths, root: &Path) -> Result<Option<String>, RunError> {
    let (success, output) = read_git(
        paths,
        Some(root),
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )?;
    if !success {
        return Ok(None);
    }
    let oid = std::str::from_utf8(&output).unwrap_or_default().trim();
    if !matches!(oid.len(), 40 | 64) || !oid.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(RunError::io("Git returned an invalid HEAD object ID."));
    }
    Ok(Some(oid.into()))
}

fn git_records(output: &[u8]) -> impl Iterator<Item = &str> {
    output
        .split(|byte| *byte == 0)
        .filter(|bytes| !bytes.is_empty())
        .filter_map(|bytes| std::str::from_utf8(bytes).ok())
}

fn regular_mode(mode: &str) -> bool {
    matches!(mode, "100644" | "100755")
}

fn blob_id(oid: &str, bytes: &[u8]) -> String {
    let header = format!("blob {}\0", bytes.len());
    if oid.len() == 64 {
        let digest = Sha256::new()
            .chain_update(header)
            .chain_update(bytes)
            .finalize();
        format!("{digest:x}")
    } else {
        let digest = Sha1::new()
            .chain_update(header)
            .chain_update(bytes)
            .finalize();
        format!("{digest:x}")
    }
}

fn source_kind(path: &str) -> Option<IndexFileKind> {
    if !safe_source_name(path)
        || likely_secret(path)
        || path.split('/').any(|part| {
            let part = part.to_ascii_lowercase();
            part.starts_with('.')
                || matches!(
                    part.as_str(),
                    "target"
                        | "dist"
                        | "build"
                        | "node_modules"
                        | "vendor"
                        | "coverage"
                        | "credentials"
                        | "secrets"
                )
        })
    {
        return None;
    }
    let name = path.rsplit('/').next()?;
    match name {
        "Cargo.toml" => Some(IndexFileKind::CargoManifest),
        "package.json" => Some(IndexFileKind::PackageManifest),
        _ if name.starts_with("tsconfig") && name.ends_with(".json") => {
            Some(IndexFileKind::TypeScriptConfig)
        }
        _ => match Path::new(name).extension()?.to_str()? {
            "rs" => Some(IndexFileKind::RustSource),
            "ts" | "tsx" | "mts" | "cts" => Some(IndexFileKind::TypeScriptSource),
            _ => None,
        },
    }
}

fn package_name(kind: IndexFileKind, text: &str) -> Option<String> {
    let name = match kind {
        IndexFileKind::CargoManifest => toml::from_str::<toml::Value>(text)
            .ok()?
            .get("package")?
            .get("name")?
            .as_str()?
            .to_owned(),
        IndexFileKind::PackageManifest => serde_json::from_str::<serde_json::Value>(text)
            .ok()?
            .get("name")?
            .as_str()?
            .to_owned(),
        _ => return None,
    };
    (name.len() <= 128
        && !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'@' | b'/')
        }))
    .then_some(name)
}
