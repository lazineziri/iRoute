use std::fs::File;

use iroute_storage::SessionRecord;
use uuid::Uuid;

use crate::{ExecutionOverrides, ProjectPaths, execution_files::lock_run};

use super::{RunError, history, open_store, root_name};

const LIST_LIMIT: usize = 100;

pub struct TerminalSession {
    pub id: String,
    pub overrides: ExecutionOverrides,
    _lock: File,
}

pub enum StartSession<'a> {
    New,
    Resume(Option<&'a str>),
}

pub fn list(paths: &ProjectPaths) -> Result<Vec<SessionRecord>, RunError> {
    records(paths, None, LIST_LIMIT)
}

pub fn show(paths: &ProjectPaths, id: Option<&str>) -> Result<SessionRecord, RunError> {
    if let Some(id) = id {
        validate(id)?;
    }
    records(paths, id, 1)?.pop().ok_or_else(missing)
}

fn records(
    paths: &ProjectPaths,
    id: Option<&str>,
    limit: usize,
) -> Result<Vec<SessionRecord>, RunError> {
    let Some(store) = history::read_store(paths)? else {
        return Ok(Vec::new());
    };
    Ok(store.sessions(root_name(paths)?, id, limit)?)
}

pub fn open(
    paths: &ProjectPaths,
    start: StartSession<'_>,
) -> Result<Option<TerminalSession>, RunError> {
    if let StartSession::Resume(id) = start {
        let record = show(paths, id)?;
        let lock = session_lock(paths, &record.id)?;
        let record = show(paths, Some(&record.id))?;
        let overrides =
            serde_json::from_value::<ExecutionOverrides>(record.overrides).map_err(|_| {
                RunError::recovery(
                    "invalid_session",
                    "The saved session settings could not be read.",
                )
            })?;
        return Ok(Some(TerminalSession {
            id: record.id,
            overrides,
            _lock: lock,
        }));
    }
    if !ProjectPaths::config_exists(&paths.project, true)
        .map_err(|_| RunError::denied("The project state directory is not safe to use."))?
    {
        return Ok(None);
    }
    let id = format!("session-{}", Uuid::new_v4());
    let lock = session_lock(paths, &id)?;
    open_store(paths)?.create_session(root_name(paths)?, &id)?;
    Ok(Some(TerminalSession {
        id,
        overrides: ExecutionOverrides::default(),
        _lock: lock,
    }))
}

pub fn touch(
    paths: &ProjectPaths,
    id: &str,
    overrides: &ExecutionOverrides,
) -> Result<(), RunError> {
    open_store(paths)?.update_session(root_name(paths)?, id, overrides)?;
    Ok(())
}

pub fn link(paths: &ProjectPaths, id: &str, run_id: &str) -> Result<(), RunError> {
    open_store(paths)?.link_session_run(root_name(paths)?, id, run_id)?;
    Ok(())
}

pub fn delete(paths: &ProjectPaths, id: &str) -> Result<(), RunError> {
    show(paths, Some(id))?;
    let _lock = session_lock(paths, id)?;
    if open_store(paths)?.delete_session(root_name(paths)?, id)? {
        Ok(())
    } else {
        Err(missing())
    }
}

fn session_lock(paths: &ProjectPaths, id: &str) -> Result<File, RunError> {
    lock_run(paths, id).map_err(|error| {
        if error.code == "run_active" {
            RunError::recovery("session_active", "The session is open in another terminal.")
        } else {
            error
        }
    })
}

fn validate(id: &str) -> Result<(), RunError> {
    if !id
        .strip_prefix("session-")
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|uuid| id == format!("session-{uuid}"))
    {
        return Err(RunError::invalid(
            "invalid_session_id",
            "Provide a valid iRoute session ID.",
        ));
    }
    Ok(())
}

fn missing() -> RunError {
    RunError::invalid(
        "unknown_session",
        "No matching terminal session exists in this project.",
    )
}
