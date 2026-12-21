use iroute_core::report::{DRAFT_TASK, PATCH_TASK, PlanTask, TaskPlan};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::{CompletedRun, RunCandidate, Store, StoreError, recovery::unfinished_runs};

#[derive(Default)]
pub struct ProjectHistory {
    pub unfinished: Vec<RunCandidate>,
    pub recent_runs: Vec<RunHistory>,
    pub older_runs: HistoryCounts,
    pub latest_report: Option<ReportReference>,
}

#[derive(Serialize)]
pub struct RunHistory {
    pub run_id: String,
    pub goal: String,
    pub status: String,
    pub started_at: String,
    pub finished_at: String,
    pub error_code: Option<String>,
}

#[derive(Default, Serialize)]
pub struct HistoryCounts {
    pub completed: u64,
    pub failed: u64,
}

#[derive(Serialize)]
pub struct ReportReference {
    pub run_id: String,
    pub goal: String,
    pub finished_at: String,
}

pub struct CommittedReport {
    pub reference: ReportReference,
    pub plan_id: String,
    pub task_id: &'static str,
    pub completed: CompletedRun,
}

#[derive(Serialize)]
pub struct RunTasks {
    pub run_id: String,
    pub goal: String,
    pub status: String,
    pub tasks: Vec<RunTask>,
}

#[derive(Serialize)]
pub struct RunTask {
    #[serde(flatten)]
    pub plan: PlanTask,
    pub status: String,
}

impl Store {
    pub fn run_tasks(
        &self,
        project: &str,
        root: &str,
        run: Option<&str>,
    ) -> Result<Option<RunTasks>, StoreError> {
        let tx = self.0.unchecked_transaction()?;
        if !has_run_schema(&tx)? {
            return Ok(None);
        }
        let record: Option<(String, String, String)> = tx
            .query_row(
                "SELECT r.id, r.status, p.plan_json FROM runs r
             JOIN plans p ON p.id = r.plan_id JOIN projects pr ON pr.id = p.project_id
             WHERE pr.id = ?1 AND pr.canonical_root = ?2 AND (?3 IS NULL OR r.id = ?3)
             ORDER BY r.rowid DESC LIMIT 1",
                params![project, root, run],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((run_id, status, serialized)) = record else {
            return Ok(None);
        };
        let plan: TaskPlan = serde_json::from_str(&serialized)?;
        let mut query = tx.prepare("SELECT status FROM tasks WHERE run_id = ?1 AND id = ?2")?;
        let mut tasks = Vec::with_capacity(plan.tasks.len());
        for task in plan.tasks {
            let status = query.query_row(params![run_id, task.id], |row| row.get(0))?;
            tasks.push(RunTask { plan: task, status });
        }
        Ok(Some(RunTasks {
            run_id,
            goal: plan.goal,
            status,
            tasks,
        }))
    }

    pub fn project_history(
        &self,
        project: &str,
        root: &str,
        cutoff_ms: u64,
    ) -> Result<ProjectHistory, StoreError> {
        let tx = self.0.unchecked_transaction()?;
        if !has_run_schema(&tx)? {
            return Ok(ProjectHistory::default());
        }
        let cutoff: String = tx.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1 / 1000.0, 'unixepoch')",
            [cutoff_ms],
            |row| row.get(0),
        )?;
        let recent_runs = {
            let mut statement = tx.prepare(
                "SELECT r.id, json_extract(p.plan_json, '$.goal'), r.status, r.created_at,
                        COALESCE(r.finished_at, r.created_at), r.error_code
                 FROM runs r JOIN plans p ON p.id = r.plan_id
                 JOIN projects pr ON pr.id = p.project_id
                 WHERE pr.id = ?1 AND pr.canonical_root = ?2 AND r.status IN ('completed', 'failed')
                   AND COALESCE(r.finished_at, r.created_at) >= ?3
                 ORDER BY COALESCE(r.finished_at, r.created_at) DESC, r.rowid DESC LIMIT 10",
            )?;
            let rows = statement.query_map(params![project, root, cutoff], |row| {
                Ok(RunHistory {
                    run_id: row.get(0)?,
                    goal: row.get(1)?,
                    status: row.get(2)?,
                    started_at: row.get(3)?,
                    finished_at: row.get(4)?,
                    error_code: row.get(5)?,
                })
            })?;
            rows.collect::<Result<_, _>>()?
        };
        let older_runs = tx.query_row(
            "SELECT COUNT(CASE WHEN r.status = 'completed' THEN 1 END),
                    COUNT(CASE WHEN r.status = 'failed' THEN 1 END)
             FROM runs r JOIN plans p ON p.id = r.plan_id
             JOIN projects pr ON pr.id = p.project_id
             WHERE pr.id = ?1 AND pr.canonical_root = ?2
               AND r.status IN ('completed', 'failed')
               AND COALESCE(r.finished_at, r.created_at) < ?3",
            params![project, root, cutoff],
            |row| {
                Ok(HistoryCounts {
                    completed: row.get(0)?,
                    failed: row.get(1)?,
                })
            },
        )?;
        let latest_report = find_report(&tx, project, root, None, |row| {
            Ok(ReportReference {
                run_id: row.get(0)?,
                goal: row.get(1)?,
                finished_at: row.get(2)?,
            })
        })?;
        Ok(ProjectHistory {
            unfinished: unfinished_runs(&tx, project, root)?,
            recent_runs,
            older_runs,
            latest_report,
        })
    }

    pub fn committed_report(
        &self,
        project: &str,
        root: &str,
        run: Option<&str>,
    ) -> Result<Option<CommittedReport>, StoreError> {
        if !has_run_schema(&self.0)? {
            return Ok(None);
        }
        let raw = find_report(&self.0, project, root, run, |row| {
            Ok((
                ReportReference {
                    run_id: row.get(0)?,
                    goal: row.get(1)?,
                    finished_at: row.get(2)?,
                },
                row.get::<_, String>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, String>(8)?,
            ))
        })?;
        raw.map(
            |(reference, plan_id, patch, result, artifact_path, sha256, media_type)| {
                Ok(CommittedReport {
                    reference,
                    plan_id,
                    task_id: if patch { PATCH_TASK } else { DRAFT_TASK },
                    completed: CompletedRun {
                        result: serde_json::from_str(&result)?,
                        artifact_path,
                        sha256,
                        media_type,
                    },
                })
            },
        )
        .transpose()
    }
}

fn has_run_schema(connection: &Connection) -> Result<bool, StoreError> {
    Ok(connection.pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))? > 0)
}

fn find_report<T>(
    connection: &Connection,
    project: &str,
    root: &str,
    run: Option<&str>,
    read: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Option<T>, StoreError> {
    Ok(connection.query_row(
        "SELECT r.id, json_extract(p.plan_json, '$.goal'), COALESCE(r.finished_at, r.created_at),
                p.id, COALESCE(json_type(p.plan_json, '$.patch') = 'object', 0),
                r.result_json, a.path, a.sha256, a.media_type
         FROM runs r JOIN plans p ON p.id = r.plan_id
         JOIN projects pr ON pr.id = p.project_id
         JOIN artifacts a ON a.run_id = r.id AND a.task_id = 'report'
         WHERE pr.id = ?1 AND pr.canonical_root = ?2 AND r.status = 'completed'
           AND (?3 IS NULL OR r.id = ?3)
         ORDER BY COALESCE(r.finished_at, r.created_at) DESC, a.rowid DESC LIMIT 1",
        params![project, root, run],
        read,
    ).optional()?)
}
