mod prepare;
mod worktree;

use std::{
    fs::{self, File},
    path::Path,
    thread,
    time::{Duration, Instant},
};

use iroute_core::Config;
use iroute_storage::{CodingBatchRecord, Store};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{
        check_state_directory, digest, ensure_state_directory, lock_run, report_hash,
        run_is_active, write_once,
    },
    sandbox::Docker,
};

use self::{
    prepare::{Prepared, prepare, stale_batch},
    worktree::{Worktrees, populate},
};
use super::{
    RunError,
    cargo_test::{self, CargoTestPreview, CheckControl, Source},
    open_store,
    recovery::artifact_directories,
    state_path,
};

pub use prepare::BatchPreview;

#[derive(Serialize)]
pub struct BatchStatus {
    #[serde(flatten)]
    pub record: CodingBatchRecord,
    pub active: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub export_path: Option<String>,
}

pub struct VerifiedBatch {
    id: String,
    project_id: String,
    approval_sha256: String,
    image: String,
    _project_lock: File,
    _batch_lock: File,
}

impl VerifiedBatch {
    pub fn id(&self) -> &str {
        &self.id
    }
}

pub fn preview(
    paths: &ProjectPaths,
    config: &Config,
    manifest: &Path,
    image: &str,
) -> Result<BatchPreview, RunError> {
    Ok(prepare(paths, config, manifest, image)?.preview)
}

pub fn verify(
    paths: &ProjectPaths,
    config: &Config,
    manifest: &Path,
    approved: &BatchPreview,
    progress: &(impl Fn(&str) + Sync),
) -> Result<VerifiedBatch, RunError> {
    state_path(paths)?;
    let prepared = prepare(paths, config, manifest, &approved.baseline.image)?;
    if prepared.preview.approval_sha256 != approved.approval_sha256 {
        return Err(stale_batch());
    }
    let project_lock = lock_run(paths, "coding-batch")?;
    let id = format!("batch-{}", Uuid::new_v4());
    let batch_lock = lock_run(paths, &id)?;
    let mut store = open_store(paths)?;
    let project_id = prepared.preview.baseline.project_id.clone();
    let approval = serde_json::to_value(&prepared.preview).map_err(|_| invalid_record())?;
    store.begin_coding_batch(&project_id, &id, &approval)?;
    progress(&format!("Coding batch {id}"));
    let result = (|| {
        let runner = Runner {
            paths,
            config: &prepared.config,
            id: &id,
            progress,
            started: Instant::now(),
            wall: Duration::from_secs(config.budget.max_wall_time_seconds),
            docker: Docker::open()?,
        };
        runner.run(&prepared, &store)?;
        if !store.transition_coding_batch(&id, "running", "verified", None)? {
            return Err(cancelled());
        }
        Ok(())
    })();
    if let Err(error) = result {
        return Err(finish_error(&store, &id, "running", error)?);
    }
    Ok(VerifiedBatch {
        id,
        project_id,
        approval_sha256: prepared.preview.approval_sha256,
        image: prepared.preview.baseline.image,
        _project_lock: project_lock,
        _batch_lock: batch_lock,
    })
}

pub fn decline(paths: &ProjectPaths, verified: VerifiedBatch) -> Result<(), RunError> {
    let store = open_store(paths)?;
    let declined = RunError::new(4, "approval_declined", "Batch export approval declined.");
    finish_error(&store, &verified.id, "verified", declined)?;
    Ok(())
}

pub fn export(
    paths: &ProjectPaths,
    config: &Config,
    manifest: &Path,
    verified: VerifiedBatch,
    progress: impl Fn(&str),
) -> Result<BatchStatus, RunError> {
    let store = open_store(paths)?;
    let id = &verified.id;
    let proposal = match prepare(paths, config, manifest, &verified.image) {
        Ok(current) if current.preview.approval_sha256 == verified.approval_sha256 => {
            current.preview
        }
        Ok(_) => return Err(finish_error(&store, id, "verified", stale_batch())?),
        Err(error) => return Err(finish_error(&store, id, "verified", error)?),
    };
    if !store.transition_coding_batch(id, "verified", "publishing", None)? {
        return Err(finish_error(&store, id, "verified", cancelled())?);
    }
    progress("Batch export intent recorded");
    (|| {
        for directory in artifact_directories(paths, id) {
            ensure_state_directory(&directory)?;
        }
        let destination = paths.root.join(export_path(id));
        write_once(&destination, proposal.combined_diff.as_bytes())?;
        progress("Batch diff published");
        settle_publication(
            paths,
            &store,
            &record(&store, &verified.project_id, Some(id))?,
        )?;
        let saved = record(&store, &verified.project_id, Some(id))?;
        if saved.status != "exported" {
            return Err(export_conflict());
        }
        Ok(status_view(saved, false))
    })()
    .map_err(|error: RunError| error.with_run(id))
}

pub fn status(
    paths: &ProjectPaths,
    id: Option<&str>,
    cancel: bool,
) -> Result<BatchStatus, RunError> {
    let store = open_store(paths)?;
    let project_id = digest(super::root_name(paths)?.as_bytes());
    let mut batch = record(&store, &project_id, id)?;
    let id = batch.id.clone();
    if run_is_active(paths, &id)? {
        if cancel {
            for phase in ["running", "verified"] {
                if store.transition_coding_batch(&id, phase, "cancelling", None)? {
                    break;
                }
            }
            batch = record(&store, &project_id, Some(&id))?;
            if batch.status == "publishing" || batch.status == "exported" {
                return Err(RunError::recovery(
                    "batch_publishing",
                    "The verified diff has reached its publication step.",
                )
                .with_run(&id));
            }
        }
        return Ok(status_view(batch, true));
    }
    let _lock = lock_run(paths, &id)?;
    batch = record(&store, &project_id, Some(&id))?;
    match batch.status.as_str() {
        "running" | "verified" => {
            store.transition_coding_batch(
                &id,
                &batch.status,
                "interrupted",
                Some("process_interrupted"),
            )?;
        }
        "cancelling" => {
            store.transition_coding_batch(
                &id,
                "cancelling",
                "cancelled",
                Some("batch_cancelled"),
            )?;
        }
        "publishing" => settle_publication(paths, &store, &batch)?,
        _ => {}
    }
    let saved = record(&store, &project_id, Some(&id))?;
    if saved.status == "exported"
        && published_hash(paths, &id)?.as_deref() != Some(expected_diff(&saved)?)
    {
        return Err(export_conflict().with_run(&id));
    }
    Ok(status_view(saved, false))
}

fn record(
    store: &Store,
    project_id: &str,
    id: Option<&str>,
) -> Result<CodingBatchRecord, RunError> {
    let record = store.coding_batch(project_id, id)?.ok_or_else(|| {
        RunError::invalid(
            "batch_not_found",
            "No matching coding batch was found in this project.",
        )
    })?;
    if !record
        .id
        .strip_prefix("batch-")
        .and_then(|suffix| Uuid::parse_str(suffix).ok())
        .is_some_and(|uuid| record.id == format!("batch-{uuid}"))
    {
        return Err(invalid_record());
    }
    Ok(record)
}

fn status_view(record: CodingBatchRecord, active: bool) -> BatchStatus {
    let export_path = (record.status == "exported").then(|| export_path(&record.id));
    BatchStatus {
        active: active
            && matches!(
                record.status.as_str(),
                "running" | "verified" | "cancelling" | "publishing"
            ),
        record,
        export_path,
    }
}

fn export_path(id: &str) -> String {
    format!(".iroute/artifacts/{id}/combined.diff")
}

fn expected_diff(record: &CodingBatchRecord) -> Result<&str, RunError> {
    record.approval["diff_sha256"]
        .as_str()
        .ok_or_else(invalid_record)
}

fn published_hash(paths: &ProjectPaths, id: &str) -> Result<Option<String>, RunError> {
    for directory in artifact_directories(paths, id) {
        match fs::symlink_metadata(&directory) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Ok(_) => check_state_directory(&directory)?,
            Err(_) => return Err(export_conflict()),
        }
    }
    report_hash(&paths.root.join(export_path(id)))
}

fn settle_publication(
    paths: &ProjectPaths,
    store: &Store,
    batch: &CodingBatchRecord,
) -> Result<(), RunError> {
    let (next, code) = match published_hash(paths, &batch.id)?.as_deref() {
        Some(hash) if hash == expected_diff(batch)? => ("exported", None),
        None => ("interrupted", Some("export_not_published")),
        Some(_) => return Err(export_conflict().with_run(&batch.id)),
    };
    if !store.transition_coding_batch(&batch.id, "publishing", next, code)? {
        return Err(invalid_record());
    }
    Ok(())
}

fn finish_error(
    store: &Store,
    id: &str,
    phase: &str,
    error: RunError,
) -> Result<RunError, RunError> {
    let stop = if error.code == "approval_declined" {
        "cancelled"
    } else {
        "failed"
    };
    if store.transition_coding_batch(id, phase, stop, Some(error.code))? {
        return Ok(error.with_run(id));
    }
    if store.transition_coding_batch(id, "cancelling", "cancelled", Some("batch_cancelled"))? {
        return Ok(cancelled().with_run(id));
    }
    Err(invalid_record().with_run(id))
}

struct Runner<'a, F> {
    paths: &'a ProjectPaths,
    config: &'a Config,
    id: &'a str,
    progress: &'a F,
    started: Instant,
    wall: Duration,
    docker: Docker,
}

impl<F: Fn(&str) + Sync> Runner<'_, F> {
    fn run(&self, prepared: &Prepared, store: &Store) -> Result<(), RunError> {
        let proposal = &prepared.preview;
        self.docker.inspect_image(&proposal.baseline.image)?;
        self.check(
            "baseline",
            "baseline",
            &proposal.baseline,
            &prepared.sources,
            true,
        )?;
        let scratch = tempfile::Builder::new()
            .prefix(&format!("iroute-{}-", self.id))
            .tempdir()
            .map_err(|_| RunError::io("Could not create the private batch directory."))?;
        store.coding_batch_event(self.id, json!({
            "event": "worktree_intent", "directory": scratch.path(), "base_commit": proposal.base_commit,
        }))?;
        let worktrees = Worktrees::init(self.paths, scratch.path(), &proposal.base_commit)?;
        for wave in &prepared.waves {
            self.ready(store, &proposal.integrated)?;
            let mut jobs = Vec::new();
            for index in wave.clone() {
                let worker = &proposal.workers[index];
                let branch = format!("worker-{}", worker.id);
                store.coding_batch_event(
                    self.id,
                    json!({
                        "event": "worker_intent", "worker": worker.id, "branch": branch,
                    }),
                )?;
                let root = worktrees.create(&branch, &proposal.base_commit)?;
                jobs.push((index, root));
            }
            thread::scope(|scope| {
                let mut handles = Vec::new();
                for (index, root) in jobs {
                    handles.push(scope.spawn(move || {
                        let view = &proposal.workers[index];
                        let worker = &prepared.workers[index];
                        let changes = worker
                            .predecessors
                            .iter()
                            .map(|&prior| &prepared.workers[prior].change)
                            .chain([&worker.change]);
                        let staged = populate(
                            root,
                            &self.config.security,
                            &worker.sources,
                            changes,
                            &view.check,
                        )?;
                        self.check("worker", &view.id, &view.check, &staged, false)
                    }));
                }
                let results: Vec<_> = handles
                    .into_iter()
                    .map(|handle| {
                        handle.join().unwrap_or_else(|_| {
                            Err(RunError::io("A coding batch worker stopped unexpectedly."))
                        })
                    })
                    .collect();
                results
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()
                    .map(|_| ())
            })?;
        }
        self.ready(store, &proposal.integrated)?;
        store.coding_batch_event(
            self.id,
            json!({
                "event": "integration_intent", "branch": "integration",
            }),
        )?;
        let integrated = populate(
            worktrees.create("integration", &proposal.base_commit)?,
            &self.config.security,
            &prepared.sources,
            prepared.workers.iter().map(|worker| &worker.change),
            &proposal.integrated,
        )?;
        self.check(
            "integration",
            "integration",
            &proposal.integrated,
            &integrated,
            false,
        )
    }

    fn ready(&self, store: &Store, snapshot: &CargoTestPreview) -> Result<(), RunError> {
        if store.coding_batch_cancelled(self.id)? {
            return Err(cancelled());
        }
        if self
            .started
            .elapsed()
            .saturating_add(Duration::from_secs(snapshot.timeout_seconds))
            > self.wall
        {
            return Err(RunError::budget(
                "The coding batch exhausted its wall-time budget.",
            ));
        }
        Ok(())
    }

    fn check(
        &self,
        phase: &str,
        label: &str,
        preview: &CargoTestPreview,
        sources: &[Source],
        baseline: bool,
    ) -> Result<(), RunError> {
        let store = Store::open_read_only(&state_path(self.paths)?)?;
        self.ready(&store, preview)?;
        let writable = open_store(self.paths)?;
        (self.progress)(&format!("Checking {phase} {label}"));
        let goal = format!("Verify coding batch {phase} {label}");
        let result = cargo_test::run_snapshot_controlled(
            self.paths,
            self.config,
            &goal,
            preview.clone(),
            sources,
            CheckControl {
                docker: &self.docker,
                progress: self.progress,
                cancelled: &|| {
                    self.started.elapsed() >= self.wall
                        || store.coding_batch_cancelled(self.id).unwrap_or(true)
                },
                on_start: &|run_id| {
                    Ok(writable.coding_batch_event(
                        self.id,
                        json!({
                            "event": "check_started", "phase": phase, "label": label,
                            "run_id": run_id, "snapshot_sha256": preview.snapshot_sha256,
                        }),
                    )?)
                },
            },
        )
        .map_err(|error| {
            if error.code == "batch_cancelled" && self.started.elapsed() >= self.wall {
                RunError::budget("The coding batch exhausted its wall-time budget.")
            } else {
                error
            }
        });
        let (run_id, exit, passed, failure) = match result {
            Ok(check) => {
                let accepted = check.outcome.is_some() || (baseline && check.output.test_failed);
                let failure = (!accepted).then(|| {
                    RunError::new(
                        5,
                        match phase {
                            "baseline" => "baseline_unverified",
                            "integration" => "batch_integration_failed",
                            _ => "batch_worker_failed",
                        },
                        match phase {
                            "baseline" => "The batch baseline did not complete its Rust tests.",
                            "integration" => "The combined patch failed its Cargo check.",
                            _ => "A coding batch worker failed its Cargo check.",
                        },
                    )
                });
                (
                    Some(check.run_id),
                    Some(check.output.exit_code),
                    accepted,
                    failure,
                )
            }
            Err(error) => (error.run_id.clone(), None, false, Some(error)),
        };
        writable.coding_batch_event(self.id, json!({
            "event": "check_finished", "phase": phase, "label": label, "run_id": run_id,
            "exit_code": exit, "accepted": passed, "error_code": failure.as_ref().map(|error| error.code),
        }))?;
        failure.map_or(Ok(()), Err)
    }
}

fn cancelled() -> RunError {
    RunError::new(4, "batch_cancelled", "The coding batch was cancelled.")
}

fn invalid_record() -> RunError {
    RunError::recovery(
        "invalid_batch_record",
        "The coding batch record was invalid.",
    )
}

fn export_conflict() -> RunError {
    RunError::recovery(
        "batch_export_conflict",
        "The published diff does not match the verification journal.",
    )
}
