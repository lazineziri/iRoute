use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use iroute_core::{
    Budget, Config, Effort, OutputFormat, Position,
    report::{DRAFT_TASK, ModelReview, PATCH_TASK, REVIEW_TASK, TaskPlan, TaskResult},
};
use iroute_storage::{
    CompletedRun, RecoverySpec, ReportCheckpoint, RunCandidate, Store, StoredArtifact,
};
use uuid::Uuid;

use super::{
    ReportRun, RunError, RunOutcome, json_digest, now_ms, open_store, root_name, route_digest,
};
use crate::{
    ProjectPaths,
    execution_files::{
        authorized_output, check_state_directory, digest, ensure_state_directory,
        inspect_output_path, lock_run, report_bytes, report_hash, run_is_active, sync_directory,
        write_once,
    },
    repository::{self, Sources},
    routing::RouteOptions,
};

#[derive(Default)]
pub struct ProjectRuns {
    pub interrupted: Vec<RunCandidate>,
    pub has_active_run: bool,
}

pub fn project_runs(paths: &ProjectPaths) -> Result<ProjectRuns, RunError> {
    let mut runs = ProjectRuns::default();
    match paths.project.with_file_name("state.db").symlink_metadata() {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(runs),
        Err(_) => return Err(RunError::io("Could not inspect the project state.")),
        Ok(_) => {}
    }
    let store = open_store(paths)?;
    let root = root_name(paths)?;
    for candidate in store.unfinished_runs(&digest(root.as_bytes()), root)? {
        if active_run(paths, &candidate.run_id)? {
            runs.has_active_run = true;
        } else {
            runs.interrupted.push(candidate);
        }
    }
    Ok(runs)
}

pub(super) fn active_run(paths: &ProjectPaths, run_id: &str) -> Result<bool, RunError> {
    if !valid_run_id(run_id) {
        return Err(invalid_checkpoint());
    }
    run_is_active(paths, run_id)
}

pub fn resume(
    paths: &ProjectPaths,
    config: &Config,
    run_id: &str,
    allow_remote: bool,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    if !valid_run_id(run_id) {
        return Err(RunError::invalid(
            "invalid_run_id",
            "Provide a valid iRoute run ID.",
        ));
    }
    resume_run(paths, config, run_id, allow_remote, &progress)
        .map_err(|error| error.with_run(run_id))
}

/// The effort a resumed run works at. A run planned while the effort was
/// `auto` keeps the level chosen for it then, so its limits and digests are
/// the ones it started with. An effort fixed since then still wins, and the
/// stale-config check decides whether the run may continue.
fn resume_effort(current: Effort, planned: Effort) -> Effort {
    if current == Effort::Auto {
        planned
    } else {
        current
    }
}

pub(super) fn valid_run_id(run_id: &str) -> bool {
    run_id
        .strip_prefix("run-")
        .and_then(|value| Uuid::parse_str(value).ok())
        .is_some_and(|id| format!("run-{id}") == run_id)
}

fn resume_run(
    paths: &ProjectPaths,
    config: &Config,
    run_id: &str,
    allow_remote: bool,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    if !paths.project.with_file_name("state.db").exists() {
        return Err(unknown_run());
    }
    let mut store = open_store(paths)?;
    let _lock = lock_run(paths, run_id)?;
    let snapshot = store.load_run(run_id)?.ok_or_else(unknown_run)?;
    let mut resumed = config.clone();
    resumed.execution.effort = resume_effort(config.execution.effort, snapshot.plan.effort);
    let config = &resumed;
    if snapshot.canonical_root != root_name(paths)?
        || snapshot.plan.project_id != digest(root_name(paths)?.as_bytes())
    {
        return Err(RunError::denied(
            "The saved run belongs to another project.",
        ));
    }
    if snapshot.status == "failed" {
        return Err(RunError::recovery(
            "run_failed",
            "This run already failed. Start a new run after resolving its error.",
        ));
    }

    if snapshot.plan.cargo_test.is_some() {
        if let Some(completed) = snapshot.completed {
            return completed_outcome(
                paths,
                run_id,
                snapshot.plan.id,
                None,
                completed,
                None,
                DRAFT_TASK,
            );
        }
        return super::cargo_test::resume_cargo_test(paths, run_id, snapshot, &mut store, progress);
    }

    if snapshot.plan.patch.is_some() {
        if let Some(completed) = snapshot.completed {
            return completed_outcome(
                paths,
                run_id,
                snapshot.plan.id,
                None,
                completed,
                None,
                PATCH_TASK,
            );
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        return super::patch::resume_patch(
            paths,
            config,
            run_id,
            &snapshot.plan,
            snapshot.recovery.as_ref().ok_or_else(invalid_checkpoint)?,
            &mut store,
            progress,
        );
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        return Err(RunError::new(
            8,
            "patch_unsupported",
            "Patch recovery is available on macOS and Linux.",
        ));
    }

    if snapshot
        .recovery
        .as_ref()
        .is_some_and(|request| request.review_batches.is_some())
    {
        return super::batched_review::resume(
            paths,
            config,
            &mut store,
            run_id,
            snapshot,
            allow_remote,
            progress,
        );
    }

    let sources = load_source(paths, config, &snapshot.plan)?;
    let resolve_export = if snapshot.completed.is_some() {
        inspect_output_path
    } else {
        authorized_output
    };
    let export = snapshot
        .recovery
        .as_ref()
        .and_then(|request| request.export_path.as_deref())
        .map(|path| resolve_export(paths, &config.security, Path::new(path)))
        .transpose()?;
    if let Some(completed) = snapshot.completed {
        let task_route = super::task_route(&snapshot.plan, &completed.result);
        let mut outcome = completed_outcome(
            paths,
            run_id,
            snapshot.plan.id,
            export,
            completed,
            store.load_review(run_id)?,
            DRAFT_TASK,
        )?;
        outcome.task_route = task_route;
        return Ok(outcome);
    }
    let request = snapshot.recovery.ok_or_else(|| {
        RunError::recovery(
            "recovery_unavailable",
            "This older run has no recovery records. Start a new run.",
        )
    })?;
    if reporting_digest(config)? != request.reporting_digest {
        return Err(RunError::recovery(
            "stale_config",
            "Reporting settings changed since this run started. Restore the settings or start a new run.",
        ));
    }

    let run = ReportRun {
        paths,
        config,
        plan: snapshot.plan,
        export,
        sources,
        budget: restricted_budget(snapshot.budget, &config.budget),
        run_id: run_id.to_owned(),
        started: Instant::now(),
        elapsed_before: Duration::from_millis(now_ms()?.saturating_sub(request.started_at_ms)),
        chatgpt_preview: request.chatgpt_preview.as_ref(),
    };
    let position = run
        .plan
        .tasks
        .iter()
        .find(|task| task.id == DRAFT_TASK)
        .and_then(|task| task.preferred_slot.as_deref())
        .and_then(|name| {
            Position::ALL
                .into_iter()
                .find(|position| position.name() == name)
        })
        .unwrap_or_default();
    let options = RouteOptions {
        position,
        allow_remote: allow_remote && request.remote_allowed,
        approval: None,
    };
    if request.chatgpt_preview.is_some()
        && store.step(run_id, "model")?.is_none()
        && store.load_checkpoint(run_id)?.is_none()
    {
        super::chatgpt_preview::authorize(config, options)?;
    }
    run.drive(&mut store, &request, options, progress)
}

fn unknown_run() -> RunError {
    RunError::invalid("unknown_run", "No run with that ID exists in this project.")
}

pub(super) fn load_source(
    paths: &ProjectPaths,
    config: &Config,
    plan: &TaskPlan,
) -> Result<Sources, RunError> {
    let draft = plan
        .tasks
        .iter()
        .find(|task| task.id == DRAFT_TASK)
        .ok_or_else(invalid_checkpoint)?;
    let sources = repository::restore(paths, config, &draft.inputs, plan.repository.as_ref())?;
    if sources.fingerprint()? != plan.source_digest {
        return Err(invalid_checkpoint());
    }
    Ok(sources)
}

pub(super) fn invalid_checkpoint() -> RunError {
    RunError::new(
        5,
        "invalid_checkpoint",
        "The saved run failed its recovery integrity checks.",
    )
}

pub(super) fn reporting_digest(config: &Config) -> Result<String, RunError> {
    // Change this version if report rendering changes the bytes of a saved draft.
    json_digest(&(1, &config.reporting))
}

pub(super) fn relative_export<'a>(
    paths: &ProjectPaths,
    path: &'a Path,
) -> Result<&'a str, RunError> {
    path.strip_prefix(&paths.root)
        .ok()
        .and_then(Path::to_str)
        .ok_or_else(|| {
            RunError::invalid(
                "invalid_output",
                "The export path must be valid UTF-8 inside the project.",
            )
        })
}

pub(super) fn restricted_budget(original: Budget, current: &Budget) -> Budget {
    Budget {
        max_model_calls: original.max_model_calls.min(current.max_model_calls),
        max_total_tokens: original.max_total_tokens.min(current.max_total_tokens),
        max_api_cost_usd: original.max_api_cost_usd.min(current.max_api_cost_usd),
        max_wall_time_seconds: original
            .max_wall_time_seconds
            .min(current.max_wall_time_seconds),
    }
}

impl ReportRun<'_> {
    pub(super) fn drive(
        &self,
        store: &mut Store,
        request: &RecoverySpec,
        options: RouteOptions,
        progress: &impl Fn(&str),
    ) -> Result<RunOutcome, RunError> {
        let checkpoint = if let Some(checkpoint) = store.load_checkpoint(&self.run_id)? {
            checkpoint
        } else {
            if store.step(&self.run_id, "model")?.is_some() {
                store.mark_uncertain(&self.run_id, "model")?;
                return Err(RunError::recovery(
                    "inference_uncertain",
                    "The provider may already have processed this request. Start a new run if you want another inference.",
                ));
            }
            let native = self
                .plan
                .tasks
                .iter()
                .any(|task| task.id == DRAFT_TASK && task.kind == "tool");
            if request.route_digest
                != route_digest(
                    self.paths,
                    self.config,
                    options.position,
                    native,
                    self.review_slot(),
                    self.plan.repository.is_some(),
                    self.chatgpt_preview,
                )?
            {
                return Err(RunError::recovery(
                    "stale_config",
                    "Execution settings changed since this run started. Restore the settings or start a new run.",
                ));
            }
            let generated = if native {
                self.generate_tool_checkpoint(store)
            } else {
                self.generate_checkpoint(store, options, request.reuse, progress)
            };
            match generated {
                Ok(checkpoint) => checkpoint,
                Err(error) => {
                    store.fail_run(&self.run_id, error.code)?;
                    return Err(error);
                }
            }
        };
        progress("Verified report checkpoint recorded");
        self.publish(store, checkpoint, request, options, progress)
    }

    fn publish(
        &self,
        store: &mut Store,
        checkpoint: ReportCheckpoint,
        request: &RecoverySpec,
        options: RouteOptions,
        progress: &impl Fn(&str),
    ) -> Result<RunOutcome, RunError> {
        let mut result = checkpoint.result;
        validate_result(&result, &self.run_id)?;
        let known_tokens = result
            .usage
            .input_tokens
            .unwrap_or(0)
            .saturating_add(result.usage.output_tokens.unwrap_or(0));
        if known_tokens > self.budget.max_total_tokens
            || result
                .usage
                .cost_usd
                .is_some_and(|cost| cost > self.budget.max_api_cost_usd)
        {
            return Err(RunError::budget(
                "The checkpoint exceeds the current budget.",
            ));
        }
        let sources = load_source(self.paths, self.config, &self.plan)?;
        let draft = sources.verify(&checkpoint.draft_json)?;
        result.verification = self.verification(&draft);
        let preliminary = self.render(&draft, &result, None)?;
        if digest(&preliminary) != checkpoint.sha256 {
            return Err(invalid_checkpoint());
        }

        let review = if let Some(position) = self.review_slot() {
            let review = if let Some(review) = store.load_review(&self.run_id)? {
                review
            } else {
                if store.step(&self.run_id, "review-model")?.is_some() {
                    store.mark_uncertain(&self.run_id, "review-model")?;
                    return Err(RunError::recovery(
                        "inference_uncertain",
                        "The reviewing provider may already have processed the draft. Start a new run to request another review.",
                    ));
                }
                if self.budget.max_model_calls < 2 {
                    return Err(RunError::budget(
                        "The current budget cannot cover the second model call.",
                    ));
                }
                if result.usage.billing_kind == "api" && result.usage.cost_usd.is_none() {
                    return Err(RunError::budget(
                        "The reviewing call requires usage totals from the first API call.",
                    ));
                }
                if request.route_digest
                    != route_digest(
                        self.paths,
                        self.config,
                        options.position,
                        false,
                        Some(position),
                        self.plan.repository.is_some(),
                        self.chatgpt_preview,
                    )?
                {
                    return Err(RunError::recovery(
                        "stale_config",
                        "Review routing settings changed. Restore the settings or start a new run.",
                    ));
                }
                // A check the user did not ask for prefers a model other
                // than the one that wrote the draft.
                let avoid = self
                    .plan
                    .tasks
                    .iter()
                    .any(|task| {
                        task.id == REVIEW_TASK
                            && task
                                .capabilities
                                .iter()
                                .any(|tag| tag == super::INDEPENDENT_MODEL_TAG)
                    })
                    .then(|| format!("{}/{}", result.executor.provider, result.executor.model));
                self.perform_review(
                    store,
                    &draft,
                    RouteOptions {
                        position,
                        ..options
                    },
                    avoid,
                    progress,
                )?
            };
            if !review.accepted {
                return Err(RunError::incomplete(
                    "The reviewing model rejected the draft.",
                ));
            }
            let review_tokens = review
                .usage
                .input_tokens
                .unwrap_or(0)
                .saturating_add(review.usage.output_tokens.unwrap_or(0));
            if known_tokens.saturating_add(review_tokens) > self.budget.max_total_tokens
                || result.usage.cost_usd.unwrap_or(0.0) + review.usage.cost_usd.unwrap_or(0.0)
                    > self.budget.max_api_cost_usd
            {
                return Err(RunError::budget(
                    "The draft and review exceed the current budget.",
                ));
            }
            result.verification.checks.push(
                "A second model accepted the draft after a review of coverage and grounding".into(),
            );
            Some(review)
        } else {
            None
        };
        let bytes = if review.is_some() {
            self.render(&draft, &result, review.as_ref())?
        } else {
            preliminary
        };
        let (artifact, relative, sha256) = self.publish_files(store, &bytes, progress, || {
            load_source(self.paths, self.config, &self.plan).map(|_| ())
        })?;
        result.artifacts = vec![relative.clone()];
        let cache = super::cache::cache_write(
            self.config,
            &self.plan.project_id,
            checkpoint.cache_admission.as_ref(),
            bytes.len(),
        )?;
        store.complete_run(
            &result,
            StoredArtifact {
                path: &relative,
                sha256: &sha256,
                media_type: media_type(self.config.reporting.output_format),
            },
            cache,
        )?;
        progress("Report committed");
        let task_route = super::task_route(&self.plan, &result);
        Ok(RunOutcome {
            plan_id: self.plan.id.clone(),
            artifact_path: artifact,
            artifact_sha256: sha256,
            export_path: self.export.clone(),
            result,
            review,
            task_route,
        })
    }

    pub(super) fn publish_files(
        &self,
        store: &mut Store,
        bytes: &[u8],
        progress: &impl Fn(&str),
        recheck_sources: impl FnOnce() -> Result<(), RunError>,
    ) -> Result<(PathBuf, String, String), RunError> {
        let sha256 = digest(bytes);

        let format = self.config.reporting.output_format;
        let relative = artifact_name(&self.run_id, &sha256, format);
        let artifact = self.paths.root.join(&relative);
        let directories = artifact_directories(self.paths, &self.run_id);
        let effect = Publication {
            run_id: &self.run_id,
            sha256: &sha256,
            bytes,
        };
        // Validate existing ancestors before inspecting or creating the fixed artifact path.
        for directory in &directories {
            if directory.symlink_metadata().is_ok() {
                check_state_directory(directory)?;
            }
        }
        effect.apply(
            store,
            "artifact",
            &relative,
            &artifact,
            || {
                for directory in &directories {
                    ensure_state_directory(directory)?;
                }
                Ok(())
            },
            progress,
        )?;
        if let Some(export) = &self.export {
            let export = authorized_output(self.paths, &self.config.security, export)?;
            effect.apply(
                store,
                "export",
                relative_export(self.paths, &export)?,
                &export,
                || Ok(()),
                progress,
            )?;
        }

        progress("Report files published");
        recheck_sources()?;
        check_published(&artifact, &sha256)?;
        if let Some(export) = &self.export {
            let checked = authorized_output(self.paths, &self.config.security, export)?;
            check_published(&checked, &sha256)?;
        }
        Ok((artifact, relative, sha256))
    }
}

pub(super) struct Publication<'a> {
    pub run_id: &'a str,
    pub sha256: &'a str,
    pub bytes: &'a [u8],
}

impl Publication<'_> {
    pub(super) fn apply(
        &self,
        store: &mut Store,
        step: &str,
        relative: &str,
        path: &Path,
        prepare: impl FnOnce() -> Result<(), RunError>,
        progress: &dyn Fn(&str),
    ) -> Result<(), RunError> {
        let action = json_digest(&(step, relative, self.sha256))?;
        let existing = report_hash(path)?;
        if let Some(intent) = store.step(self.run_id, step)? {
            if intent.action_digest != action {
                return Err(invalid_checkpoint());
            }
            match (intent.state.as_str(), existing.as_deref()) {
                ("applied", Some(hash)) if hash == self.sha256 => return Ok(()),
                ("pending", Some(hash)) if hash == self.sha256 => {
                    sync_directory(path.parent().ok_or_else(invalid_checkpoint)?)?;
                    store.finish_output(self.run_id, step, self.sha256)?;
                    return Ok(());
                }
                ("pending", None) if step == "artifact" => {
                    // In the private content-addressed directory the same bytes can be
                    // recreated without touching anyone else's path or content.
                }
                ("pending", None) => {
                    return Err(RunError::recovery(
                        "effect_uncertain",
                        "The export may already have been published and removed. Inspect the destination before starting a new run.",
                    ));
                }
                _ => return Err(effect_conflict()),
            }
        } else {
            if existing.is_some() {
                return Err(effect_conflict());
            }
            let approval = if step == "export" {
                "explicit_output"
            } else {
                "run_artifact"
            };
            store.begin_output(self.run_id, step, relative, self.sha256, &action, approval)?;
        }

        progress(if step == "export" {
            "Export intent recorded"
        } else {
            "Artifact intent recorded"
        });
        prepare()?;
        write_once(path, self.bytes)?;
        progress(if step == "export" {
            "Report export published"
        } else {
            "Report artifact published"
        });
        check_published(path, self.sha256)?;
        store.finish_output(self.run_id, step, self.sha256)?;
        Ok(())
    }
}

pub(super) fn completed_outcome(
    paths: &ProjectPaths,
    run_id: &str,
    plan_id: String,
    export: Option<PathBuf>,
    completed: CompletedRun,
    review: Option<ModelReview>,
    task_id: &str,
) -> Result<RunOutcome, RunError> {
    let (artifact_path, _) = read_committed_artifact(paths, run_id, &completed, task_id)?;
    if let Some(export) = &export {
        check_published(export, &completed.sha256)?;
    }
    Ok(RunOutcome {
        plan_id,
        artifact_path,
        artifact_sha256: completed.sha256,
        export_path: export,
        result: completed.result,
        review,
        task_route: None,
    })
}

pub(super) fn read_committed_artifact(
    paths: &ProjectPaths,
    run_id: &str,
    completed: &CompletedRun,
    task_id: &str,
) -> Result<(PathBuf, Vec<u8>), RunError> {
    validate_task_result(&completed.result, run_id, task_id)?;
    let format = match completed.media_type.as_str() {
        "text/markdown" => OutputFormat::Md,
        "application/json" => OutputFormat::Json,
        _ => return Err(invalid_checkpoint()),
    };
    if completed.sha256.len() != 64
        || !completed
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid_checkpoint());
    }
    let relative = artifact_name(run_id, &completed.sha256, format);
    if completed.artifact_path != relative || completed.result.artifacts != [relative.as_str()] {
        return Err(invalid_checkpoint());
    }
    for directory in artifact_directories(paths, run_id) {
        check_state_directory(&directory)?;
    }
    let artifact = paths.root.join(relative);
    let bytes = report_bytes(&artifact)?
        .filter(|bytes| digest(bytes) == completed.sha256)
        .ok_or_else(effect_conflict)?;
    Ok((artifact, bytes))
}

pub(super) fn validate_result(result: &TaskResult, run_id: &str) -> Result<(), RunError> {
    validate_task_result(result, run_id, DRAFT_TASK)
}

fn validate_task_result(result: &TaskResult, run_id: &str, task_id: &str) -> Result<(), RunError> {
    if result.schema_version == 1
        && result.run_id == run_id
        && result.task_id == task_id
        && result.status == "completed"
        && result.verification.passed
    {
        Ok(())
    } else {
        Err(invalid_checkpoint())
    }
}

pub(super) fn check_published(path: &Path, sha256: &str) -> Result<(), RunError> {
    if report_hash(path)?.as_deref() == Some(sha256) {
        Ok(())
    } else {
        Err(effect_conflict())
    }
}

fn effect_conflict() -> RunError {
    RunError::recovery(
        "effect_conflict",
        "A report destination differs from the journal. Inspect the files before continuing.",
    )
}

pub(super) fn artifact_directories(paths: &ProjectPaths, run_id: &str) -> [PathBuf; 2] {
    let base = paths.project.with_file_name("artifacts");
    let run = base.join(run_id);
    [base, run]
}

pub(super) fn artifact_name(run_id: &str, digest: &str, format: OutputFormat) -> String {
    format!(
        ".iroute/artifacts/{run_id}/{digest}.{}",
        super::extension(format)
    )
}

pub(super) fn media_type(format: OutputFormat) -> &'static str {
    match format {
        OutputFormat::Md => "text/markdown",
        OutputFormat::Json => "application/json",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resumed_run_keeps_its_planned_effort_unless_one_is_fixed() {
        assert_eq!(resume_effort(Effort::Auto, Effort::High), Effort::High);
        assert_eq!(resume_effort(Effort::Auto, Effort::Auto), Effort::Auto);
        assert_eq!(resume_effort(Effort::Low, Effort::High), Effort::Low);
    }
}
