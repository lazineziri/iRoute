use std::{io::ErrorKind, path::PathBuf};

use iroute_core::report::TaskResult;
use iroute_storage::{HistoryCounts, ReportReference, RunCandidate, RunHistory, RunTasks, Store};
use serde::Serialize;

use crate::{ProjectPaths, execution_files::digest};

use super::{
    RunError, now_ms, project_state_path,
    recovery::{active_run, read_committed_artifact, valid_run_id},
    root_name,
};

const HISTORY_DAYS: u64 = 30;
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

pub fn tasks(paths: &ProjectPaths, run: Option<&str>) -> Result<Option<RunTasks>, RunError> {
    if run.is_some_and(|id| !valid_run_id(id)) {
        return Err(RunError::invalid(
            "invalid_run_id",
            "Provide a valid iRoute run ID.",
        ));
    }
    let root = root_name(paths)?;
    let result = match read_store(paths)? {
        Some(store) => store.run_tasks(&digest(root.as_bytes()), root, run)?,
        None => None,
    };
    if run.is_some() && result.is_none() {
        return Err(RunError::invalid(
            "unknown_run",
            "No run with that ID exists in this project.",
        ));
    }
    Ok(result)
}

#[derive(Serialize)]
pub struct ProjectHistory {
    pub recent_days: u64,
    pub active_runs: Vec<RunCandidate>,
    pub interrupted_runs: Vec<RunCandidate>,
    pub recent_runs: Vec<RunHistory>,
    pub older_runs: HistoryCounts,
    pub latest_report: Option<ReportReference>,
}

#[derive(Serialize)]
pub struct SavedReport {
    #[serde(flatten)]
    pub reference: ReportReference,
    pub plan_id: String,
    pub artifact_path: PathBuf,
    pub artifact_sha256: String,
    pub media_type: String,
    pub result: TaskResult,
    pub content: String,
}

pub fn status(paths: &ProjectPaths) -> Result<ProjectHistory, RunError> {
    let root = root_name(paths)?;
    let stored = match read_store(paths)? {
        Some(store) => store.project_history(
            &digest(root.as_bytes()),
            root,
            now_ms()?.saturating_sub(HISTORY_DAYS * DAY_MS),
        )?,
        None => iroute_storage::ProjectHistory::default(),
    };
    let mut active_runs = Vec::new();
    let mut interrupted_runs = Vec::new();
    for candidate in stored.unfinished {
        if active_run(paths, &candidate.run_id)? {
            active_runs.push(candidate);
        } else {
            interrupted_runs.push(candidate);
        }
    }
    Ok(ProjectHistory {
        recent_days: HISTORY_DAYS,
        active_runs,
        interrupted_runs,
        recent_runs: stored.recent_runs,
        older_runs: stored.older_runs,
        latest_report: stored.latest_report,
    })
}

pub fn report(paths: &ProjectPaths, run_id: Option<&str>) -> Result<SavedReport, RunError> {
    if run_id.is_some_and(|id| !valid_run_id(id)) {
        return Err(RunError::invalid(
            "invalid_run_id",
            "Provide a valid iRoute run ID.",
        ));
    }
    let not_found = || {
        RunError::invalid(
            "report_not_found",
            if run_id.is_some() {
                "This project has no completed report for that run."
            } else {
                "This project has no completed reports yet."
            },
        )
    };
    let root = root_name(paths)?;
    let store = read_store(paths)?.ok_or_else(not_found)?;
    let report = store
        .committed_report(&digest(root.as_bytes()), root, run_id)?
        .ok_or_else(not_found)?;
    let id = &report.reference.run_id;
    if !valid_run_id(id) {
        return Err(RunError::recovery(
            "invalid_checkpoint",
            "The saved report has an invalid run ID.",
        ));
    }
    let (artifact_path, bytes) =
        read_committed_artifact(paths, id, &report.completed, report.task_id)
            .map_err(|error| error.with_run(id))?;
    let content = String::from_utf8(bytes).map_err(|_| {
        RunError::recovery("invalid_checkpoint", "The saved report is not UTF-8 text.").with_run(id)
    })?;
    Ok(SavedReport {
        reference: report.reference,
        plan_id: report.plan_id,
        artifact_path,
        artifact_sha256: report.completed.sha256,
        media_type: report.completed.media_type,
        result: report.completed.result,
        content,
    })
}

pub(super) fn read_store(paths: &ProjectPaths) -> Result<Option<Store>, RunError> {
    if !ProjectPaths::config_exists(&paths.project, true)
        .map_err(|_| RunError::denied("The project state directory is not safe to use."))?
    {
        return Ok(None);
    }
    let db = project_state_path(paths)?;
    match db.symlink_metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(RunError::io("Could not inspect the project state.")),
        Ok(_) => Ok(Some(Store::open_read_only(&db)?)),
    }
}
