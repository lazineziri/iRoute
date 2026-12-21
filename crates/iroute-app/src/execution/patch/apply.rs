use iroute_core::{
    Approval, Config, OutputFormat,
    report::{
        ModelExecutor, PATCH_TASK, PatchFile, PatchManifest, TaskPlan, TaskResult, Usage,
        Verification,
    },
};
use iroute_storage::{RecoverySpec, Store, StoredArtifact};
use serde_json::json;
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{check_state_directory, digest, ensure_state_directory, lock_run},
};

use super::{
    PatchPreview, RunError, apply_hunks, authorize_patch, file_header, invalid_plan,
    load_patch_plan, patch_tasks, single_file, stale_patch,
    target::{Target, file_conflict},
    verified_patch,
};
use crate::execution::{
    RunOutcome, extension, json_digest, markdown, now_ms, open_store, pretty_json,
    recovery::{
        Publication, artifact_directories, artifact_name, check_published, media_type,
        reporting_digest,
    },
    root_name,
};

const PATCH_LOCK: &str = "patch-application";

pub fn apply_patch(
    paths: &ProjectPaths,
    config: &Config,
    approved: &PatchPreview,
    approval: Option<Approval>,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    authorize_patch(config, approval)?;
    let plan = load_patch_plan(paths, Some(&approved.plan_id))?;
    let manifest = validate_plan(&plan)?;
    if plan.source_digest != approved.source_digest
        || manifest.diff != approved.diff
        || manifest.files != approved.files
    {
        return Err(invalid_plan());
    }
    apply_plan(paths, config, &plan, false, progress)
}

#[cfg(feature = "coding")]
pub(crate) fn apply_verified_patch(
    paths: &ProjectPaths,
    config: &Config,
    goal: &str,
    manifest: PatchManifest,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    authorize_patch(config, None)?;
    if manifest.coding_verification.is_none() {
        return Err(invalid_plan());
    }
    let report = format!("report.{}", extension(config.reporting.output_format));
    let tasks = patch_tasks(&manifest.files, &report);
    let mut plan = crate::execution::plan_snapshot(
        paths,
        config,
        goal,
        report,
        tasks,
        json_digest(&manifest)?,
    )?;
    plan.patch = Some(manifest);
    apply_plan(paths, config, &plan, true, progress)
}

fn apply_plan(
    paths: &ProjectPaths,
    config: &Config,
    plan: &TaskPlan,
    persist: bool,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let manifest = validate_plan(plan)?;
    if plan.required_artifacts[0] != format!("report.{}", extension(config.reporting.output_format))
    {
        return Err(RunError::recovery(
            "stale_config",
            "The report format changed since the patch was planned. Create a new patch plan with the current settings.",
        ));
    }
    let file = single_file(&manifest.files)?;
    let run_id = format!("run-{}", Uuid::new_v4());
    let mut store = open_store(paths)?;
    let _project_lock = lock_run(paths, PATCH_LOCK)?;
    // Acquire the run lock before the intent becomes visible to resume.
    let _run_lock = lock_run(paths, &run_id)?;
    let target = Target::open(paths, &config.security, file, &run_id)?;
    let baseline = target
        .current()?
        .filter(|snapshot| snapshot.hash == file.before_sha256)
        .ok_or_else(stale_patch)?;
    let mut lines = manifest.diff.split_terminator('\n').peekable();
    let text = std::str::from_utf8(&baseline.bytes).map_err(|_| stale_patch())?;
    if file_header(&mut lines)? != file.path {
        return Err(invalid_plan());
    }
    let replacement = apply_hunks(&mut lines, text)?;
    if lines.next().is_some() || digest(replacement.as_bytes()) != file.after_sha256 {
        return Err(invalid_plan());
    }
    let request = RecoverySpec {
        route_digest: patch_action(plan)?,
        reporting_digest: reporting_digest(config)?,
        export_path: None,
        remote_allowed: false,
        reuse: false,
        chatgpt_preview: None,
        review_batches: None,
        started_at_ms: now_ms()?,
    };
    if let Some(prior) = store.begin_patch_run(
        &run_id,
        plan,
        file,
        &config.budget,
        &request,
        persist.then_some(root_name(paths)?),
    )? {
        return Err(RunError::recovery(
            "patch_run_exists",
                "This plan or target already has a patch run. Use 'iroute resume' to inspect the existing run.",
        )
        .with_run(&prior));
    }

    let run = PatchRun {
        paths,
        config,
        run_id: &run_id,
        plan,
        request: &request,
    };
    (|| -> Result<RunOutcome, RunError> {
        progress(&format!("Run {run_id}"));
        progress("Patch write intent recorded");
        if let Err(error) = target.stage(&baseline, replacement.as_bytes()) {
            store.stop_patch_before_effect(&run_id, error.code)?;
            return Err(error);
        }
        progress("Patch file staged");
        let reopened = Target::open(paths, &config.security, file, &run_id)?;
        target.exchange(&reopened, &baseline, file)?;
        progress("Patch file exchanged");
        let current = Target::open(paths, &config.security, file, &run_id)?;
        run.finish(&mut store, file, &current, &progress)
    })()
    .map_err(|error| error.with_run(&run_id))
}

pub(in crate::execution) fn resume_patch(
    paths: &ProjectPaths,
    config: &Config,
    run_id: &str,
    plan: &TaskPlan,
    request: &RecoverySpec,
    store: &mut Store,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let manifest = validate_plan(plan)?;
    let file = single_file(&manifest.files)?;
    let _project_lock = lock_run(paths, PATCH_LOCK)?;
    let target = Target::open(paths, &config.security, file, run_id)?;
    PatchRun {
        paths,
        config,
        run_id,
        plan,
        request,
    }
    .finish(store, file, &target, progress)
}

struct PatchRun<'a> {
    paths: &'a ProjectPaths,
    config: &'a Config,
    run_id: &'a str,
    plan: &'a TaskPlan,
    request: &'a RecoverySpec,
}

impl PatchRun<'_> {
    fn finish(
        &self,
        store: &mut Store,
        file: &PatchFile,
        target: &Target,
        progress: &impl Fn(&str),
    ) -> Result<RunOutcome, RunError> {
        let action = patch_action(self.plan)?;
        if action != self.request.route_digest
            || self.request.export_path.is_some()
            || self.request.remote_allowed
        {
            return Err(invalid_plan());
        }
        let effect = store
            .verify_patch_effect(self.run_id, file, &action)?
            .ok_or_else(invalid_plan)?;
        let current = target.current()?.map(|snapshot| snapshot.hash);
        let staged = target.staged()?.map(|snapshot| snapshot.hash);
        let expected = current.as_deref() == Some(file.after_sha256.as_str());
        if effect == "pending" {
            if expected && staged.as_deref() == Some(file.before_sha256.as_str()) {
                target.sync()?;
                store.finish_patch_effect(self.run_id, &file.after_sha256)?;
            } else if current.as_deref() == Some(file.before_sha256.as_str())
                && staged
                    .as_deref()
                    .is_none_or(|hash| hash == file.after_sha256)
            {
                target.remove_staged(&file.after_sha256)?;
                let error = if manifest_has_verification(self.plan) {
                    RunError::recovery(
                        "patch_not_applied",
                        "The original file is intact. Run 'iroute code apply' for fresh approvals.",
                    )
                } else {
                    RunError::recovery(
                        "patch_not_applied",
                        "The original file is intact. Run 'iroute apply' to review and approve another attempt.",
                    )
                };
                store.stop_patch_before_effect(self.run_id, error.code)?;
                return Err(error);
            } else {
                return Err(file_conflict());
            }
        } else if effect != "applied" || !expected {
            return Err(file_conflict());
        }
        target.remove_staged(&file.before_sha256)?;
        self.publish(store, file, target, progress)
    }

    fn publish(
        &self,
        store: &mut Store,
        file: &PatchFile,
        target: &Target,
        progress: &impl Fn(&str),
    ) -> Result<RunOutcome, RunError> {
        if reporting_digest(self.config)? != self.request.reporting_digest {
            return Err(RunError::recovery(
                "stale_config",
                "Restore the original reporting settings to finish the patch receipt.",
            ));
        }
        let mut result = TaskResult {
            schema_version: 1,
            run_id: self.run_id.into(),
            task_id: PATCH_TASK.into(),
            status: "completed".into(),
            artifacts: vec![],
            verification: Verification {
                passed: true,
                checks: vec![
                    "Interactive approval bound to the saved patch manifest".into(),
                    "Original and resulting content match the approved SHA-256 hashes".into(),
                ],
                limitations: vec![
                    "Verification covers the file change. Build and test commands were not run."
                        .into(),
                ],
            },
            executor: ModelExecutor {
                kind: "tool".into(),
                slot: "".into(),
                provider: "builtin".into(),
                model: PATCH_TASK.into(),
            },
            usage: Usage::local(Some(0), Some(0)),
            attempts: 1,
            elapsed_ms: now_ms()?.saturating_sub(self.request.started_at_ms),
            cache: None,
        };
        let coding = self
            .plan
            .patch
            .as_ref()
            .and_then(|patch| patch.coding_verification.as_ref());
        if coding.is_some() {
            result
                .verification
                .checks
                .push("The approved staged Rust snapshot passed offline Cargo tests.".into());
            result.verification.limitations = vec![
                "The receipt covers the pinned sandbox snapshot and its available tests.".into(),
            ];
        }
        let format = self.config.reporting.output_format;
        let path = if self.config.reporting.redact_paths {
            "target"
        } else {
            &file.path
        };
        let bytes = match format {
            OutputFormat::Json => {
                let mut receipt = json!({
                    "schema_version": 1, "run_id": self.run_id, "plan_id": self.plan.id,
                    "manifest_sha256": self.plan.source_digest, "path": path,
                    "before_sha256": file.before_sha256, "after_sha256": file.after_sha256,
                    "verification": result.verification,
                });
                if let Some(coding) = coding {
                    receipt["coding_verification"] = json!(coding);
                }
                pretty_json(&receipt)?
            }
            OutputFormat::Md => {
                let mut receipt = format!(
                    "# Patch applied\n\nRun {}\n\nPlan {}\n\nManifest SHA-256 `{}`\n\nFile {}\n\nBefore SHA-256 `{}`\n\nAfter SHA-256 `{}`\n\nThe verified file hashes match the approved change.\n",
                    self.run_id,
                    self.plan.id,
                    self.plan.source_digest,
                    markdown(path),
                    file.before_sha256,
                    file.after_sha256,
                );
                if let Some(coding) = coding {
                    use std::fmt::Write;
                    let _ = write!(
                        receipt,
                        "\nCoding plan `{}`\n\nCargo image `{}`\n\nBaseline run `{}` exited {} with snapshot `{}`.\n\nStaged run `{}` passed with snapshot `{}`.\n",
                        coding.coding_plan_id,
                        coding.image,
                        coding.baseline_run_id,
                        coding.baseline_exit_code,
                        coding.baseline_snapshot_sha256,
                        coding.staged_run_id,
                        coding.staged_snapshot_sha256,
                    );
                }
                receipt.into_bytes()
            }
        };
        let sha256 = digest(&bytes);
        let relative = artifact_name(self.run_id, &sha256, format);
        let artifact = self.paths.root.join(&relative);
        let directories = artifact_directories(self.paths, self.run_id);
        for dir in &directories {
            if dir.symlink_metadata().is_ok() {
                check_state_directory(dir)?;
            }
        }
        Publication {
            run_id: self.run_id,
            sha256: &sha256,
            bytes: &bytes,
        }
        .apply(
            store,
            "artifact",
            &relative,
            &artifact,
            || {
                for dir in &directories {
                    ensure_state_directory(dir)?;
                }
                Ok(())
            },
            progress,
        )?;
        if !target
            .current()?
            .is_some_and(|observed| observed.hash == file.after_sha256)
        {
            return Err(file_conflict());
        }
        check_published(&artifact, &sha256)?;
        result.artifacts = vec![relative.clone()];
        store.complete_run(
            &result,
            StoredArtifact {
                path: &relative,
                sha256: &sha256,
                media_type: media_type(format),
            },
            None,
        )?;
        progress("Patch receipt committed");
        Ok(RunOutcome {
            plan_id: self.plan.id.clone(),
            artifact_path: artifact,
            artifact_sha256: sha256,
            export_path: None,
            result,
            review: None,
            task_route: None,
        })
    }
}

fn manifest_has_verification(plan: &TaskPlan) -> bool {
    plan.patch
        .as_ref()
        .is_some_and(|patch| patch.coding_verification.is_some())
}

fn patch_action(plan: &TaskPlan) -> Result<String, RunError> {
    json_digest(&(PATCH_TASK, &plan.project_id, &plan.id, &plan.source_digest))
}

fn validate_plan(plan: &TaskPlan) -> Result<&PatchManifest, RunError> {
    let patch = verified_patch(plan)?;
    let report = &plan.required_artifacts[0];
    if !matches!(report.as_str(), "report.json" | "report.md")
        || plan.repository.is_some()
        || json_digest(&patch_tasks(&patch.files, report))? != json_digest(&plan.tasks)?
        || plan.schema_version != 1
    {
        return Err(invalid_plan());
    }
    Ok(patch)
}
