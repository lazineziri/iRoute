use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use iroute_core::{Config, report::PatchFile};
use serde::{Deserialize, Serialize};

use crate::{
    ProjectPaths, coding,
    execution_files::{digest, relative_path, snapshot_file},
    repository::{read_git, tracked_paths},
    repository_index::git_head,
    sandbox,
};

use super::super::{
    RunError,
    cargo_test::{self, CargoTestPreview, Source},
    json_digest,
    patch::{authorize_patch, prepare_coding_diff},
    recovery::reporting_digest,
};

const MAX_WORKERS: usize = 8;
const MAX_PARALLEL: usize = 2;
const MAX_BATCH_DIFF: usize = 64 * 1024;
const MAX_FILE_COUNT: usize = 512;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    tasks: Vec<Assignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    id: String,
    target: String,
    patch: PathBuf,
    #[serde(default)]
    depends_on: Vec<String>,
}

#[derive(Serialize)]
pub struct BatchPreview {
    pub base_commit: String,
    pub workers: Vec<WorkerPreview>,
    pub max_parallel: usize,
    pub baseline: CargoTestPreview,
    pub integrated: CargoTestPreview,
    pub combined_diff: String,
    pub diff_sha256: String,
    pub approval_sha256: String,
}

#[derive(Serialize)]
pub struct WorkerPreview {
    pub id: String,
    pub depends_on: Vec<String>,
    pub plan_id: String,
    pub plan_sha256: String,
    pub target: PatchFile,
    pub check: CargoTestPreview,
}

pub(super) struct Prepared {
    pub preview: BatchPreview,
    pub workers: Vec<Worker>,
    pub waves: Vec<std::ops::Range<usize>>,
    pub sources: Vec<Source>,
    pub config: Config,
}

pub(super) struct Worker {
    pub sources: Vec<Source>,
    pub change: Change,
    pub predecessors: BTreeSet<usize>,
}

pub(super) struct Change {
    pub path: String,
    pub before_sha256: String,
    pub after: Source,
}

pub(super) fn prepare(
    paths: &ProjectPaths,
    config: &Config,
    manifest: &Path,
    image: &str,
) -> Result<Prepared, RunError> {
    authorize_patch(config, None)?;
    if !sandbox::valid_image_id(image) {
        return Err(RunError::invalid(
            "invalid_sandbox_image",
            "Specify a trusted local Docker image by its full sha256 image ID.",
        ));
    }
    let (at_root, prefix) = read_git(paths, None, &["rev-parse", "--show-prefix"])?;
    if !at_root || prefix != b"\n" {
        return Err(RunError::invalid(
            "not_git_root",
            "Start the coding batch from an initialized Git repository root.",
        ));
    }
    let base_commit = git_head(paths, &paths.root)?.ok_or_else(|| {
        RunError::invalid("missing_base_commit", "The repository needs a Git commit.")
    })?;
    let (_, bytes) = snapshot_file(paths, &config.security, manifest, 16 * 1024)?
        .ok_or_else(|| RunError::denied("The batch manifest must be a regular project file."))?;
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| invalid_manifest())?;
    let mut targets = BTreeSet::new();
    let mut tasks = BTreeMap::new();
    if !(2..=MAX_WORKERS).contains(&manifest.tasks.len()) {
        return Err(invalid_manifest());
    }
    for task in manifest.tasks {
        if !valid_label(&task.id)
            || relative_path(&paths.root, Path::new(&task.target))
                .as_deref()
                .and_then(Path::to_str)
                != Some(task.target.as_str())
            || !task.target.ends_with(".rs")
            || task.depends_on.iter().collect::<BTreeSet<_>>().len() != task.depends_on.len()
        {
            return Err(invalid_manifest());
        }
        if !targets.insert(task.target.to_lowercase()) {
            return Err(RunError::new(
                4,
                "batch_write_conflict",
                "Each batch task must own a different Rust file.",
            ));
        }
        if tasks.insert(task.id.clone(), task).is_some() {
            return Err(invalid_manifest());
        }
    }
    let max_parallel = (config.execution.max_parallel_tasks as usize).min(MAX_PARALLEL);
    let mut effective = config.clone();
    effective.budget.max_wall_time_seconds =
        (config.budget.max_wall_time_seconds / (tasks.len() as u64 + 2)).min(120);
    if effective.budget.max_wall_time_seconds == 0 {
        return Err(RunError::budget(
            "The batch needs time for baseline, worker and integration checks.",
        ));
    }
    let (ordered, waves) = order(tasks, max_parallel)?;
    let mut workers: Vec<Worker> = Vec::new();
    let mut previews = Vec::new();
    let mut union: BTreeMap<String, Source> = BTreeMap::new();
    let mut diff = String::new();
    let mut positions = BTreeMap::new();
    for task in ordered {
        let (plan, scoped_config, plan_sha256) =
            coding::load_checked_target(paths, config, None, Some(&task.target))?;
        if plan.baseline.head.as_deref() != Some(&base_commit) {
            return Err(stale_batch());
        }
        let (mut patch, replacement) = prepare_coding_diff(
            paths,
            &scoped_config,
            &task.patch,
            &config.security,
            &plan.task.scope.write_paths,
        )?;
        let target = patch.files.pop().ok_or_else(invalid_manifest)?;
        if target.path != task.target {
            return Err(RunError::denied(
                "A batch diff must edit its assigned target.",
            ));
        }
        let (sources, excluded) = cargo_test::collect_sources(paths, &scoped_config, true)?;
        if plan
            .verification_paths
            .iter()
            .any(|path| !sources.iter().any(|source| source.reference.path == *path))
            || !plan
                .context
                .ranges
                .iter()
                .any(|range| range.path == target.path && range.sha256 == target.before_sha256)
        {
            return Err(RunError::denied(
                "A batch plan is missing approved source or verification context.",
            ));
        }
        let change = Change {
            path: target.path.clone(),
            before_sha256: target.before_sha256.clone(),
            after: Source {
                reference: iroute_core::report::SourceRef {
                    path: target.path.clone(),
                    sha256: target.after_sha256.clone(),
                },
                bytes: replacement.into_bytes(),
            },
        };
        let mut predecessors = BTreeSet::new();
        for dependency in &task.depends_on {
            let index = *positions.get(dependency).ok_or_else(invalid_manifest)?;
            predecessors.insert(index);
            let previous: &Worker = &workers[index];
            predecessors.extend(previous.predecessors.iter().copied());
        }
        let mut staged = sources.clone();
        for &index in &predecessors {
            overlay(&mut staged, &workers[index].change)?;
        }
        overlay(&mut staged, &change)?;
        check_size(&staged, config)?;
        let check = cargo_test::preview(paths, &effective, image, &staged, excluded)?;
        for source in &sources {
            match union.entry(source.reference.path.clone()) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(source.clone());
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    if entry.get().reference != source.reference {
                        return Err(stale_batch());
                    }
                }
            }
        }
        diff.push_str(&patch.diff);
        positions.insert(task.id.clone(), workers.len());
        previews.push(WorkerPreview {
            id: task.id,
            depends_on: task.depends_on,
            plan_id: plan.task.task_id,
            plan_sha256,
            target,
            check,
        });
        workers.push(Worker {
            sources,
            change,
            predecessors,
        });
    }
    if diff.len() > MAX_BATCH_DIFF {
        return Err(RunError::budget(
            "The combined diff exceeds the 64 KiB batch limit.",
        ));
    }
    if git_head(paths, &paths.root)?.as_ref() != Some(&base_commit) {
        return Err(stale_batch());
    }
    let sources: Vec<_> = union.into_values().collect();
    check_size(&sources, config)?;
    let excluded = tracked_paths(paths, ".")?
        .len()
        .saturating_sub(sources.len());
    let baseline = cargo_test::preview(paths, &effective, image, &sources, excluded)?;
    let mut integrated_sources = sources.clone();
    for worker in &workers {
        overlay(&mut integrated_sources, &worker.change)?;
    }
    check_size(&integrated_sources, config)?;
    let integrated = cargo_test::preview(paths, &effective, image, &integrated_sources, excluded)?;
    let mut preview = BatchPreview {
        base_commit,
        max_parallel,
        workers: previews,
        baseline,
        integrated,
        diff_sha256: digest(diff.as_bytes()),
        combined_diff: diff,
        approval_sha256: String::new(),
    };
    preview.approval_sha256 = json_digest(&(
        "coding-batch-v1",
        &preview,
        &config.budget,
        reporting_digest(config)?,
    ))?;
    Ok(Prepared {
        preview,
        workers,
        waves,
        sources,
        config: effective,
    })
}

fn order(
    mut pending: BTreeMap<String, Assignment>,
    max_parallel: usize,
) -> Result<(Vec<Assignment>, Vec<std::ops::Range<usize>>), RunError> {
    let mut ordered = Vec::new();
    let mut waves = Vec::new();
    let mut finished = BTreeSet::new();
    while !pending.is_empty() {
        let ready: Vec<_> = pending
            .values()
            .filter(|task| task.depends_on.iter().all(|dep| finished.contains(dep)))
            .take(max_parallel)
            .map(|task| task.id.clone())
            .collect();
        if ready.is_empty() {
            return Err(RunError::invalid(
                "invalid_batch_dependencies",
                "The worker graph contains a cycle or an unknown dependency.",
            ));
        }
        let start = ordered.len();
        for id in ready {
            ordered.push(pending.remove(&id).ok_or_else(invalid_manifest)?);
            finished.insert(id);
        }
        waves.push(start..ordered.len());
    }
    Ok((ordered, waves))
}

fn overlay(sources: &mut [Source], change: &Change) -> Result<(), RunError> {
    let source = sources
        .iter_mut()
        .find(|source| {
            source.reference.path == change.path && source.reference.sha256 == change.before_sha256
        })
        .ok_or_else(|| {
            RunError::denied(
                "A worker or its dependency target is outside the approved Rust snapshot.",
            )
        })?;
    *source = change.after.clone();
    Ok(())
}

fn check_size(sources: &[Source], config: &Config) -> Result<(), RunError> {
    if sources.len() > MAX_FILE_COUNT.min(config.context.max_input_files as usize)
        || sources.iter().map(|file| file.bytes.len()).sum::<usize>() > cargo_test::MAX_SOURCE_BYTES
    {
        return Err(RunError::budget(
            "The batch exceeds the Cargo snapshot limits.",
        ));
    }
    Ok(())
}

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn invalid_manifest() -> RunError {
    RunError::invalid(
        "invalid_batch_manifest",
        "Provide two to eight uniquely named tasks with project-relative Rust targets and patch paths.",
    )
}

pub(super) fn stale_batch() -> RunError {
    RunError::recovery(
        "stale_batch",
        "The base, saved plans, patches or policy changed. Review a new batch preview.",
    )
}
