use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use iroute_core::{
    Config,
    report::{CodingVerification, PatchManifest},
};
use serde::Serialize;

use crate::{
    ProjectPaths, coding,
    execution_files::{digest, output_path, write_once},
    sandbox::{self, Docker},
};

use super::{
    RunError, RunOutcome,
    cargo_test::{self, CargoTestPreview, Source},
    json_digest,
    patch::{apply_verified_patch, authorize_patch, read_coding_diff, resolve_coding_diff},
    recovery::reporting_digest,
    state_path,
};

const MAX_CHECK_SECONDS: u64 = 120;

#[derive(Serialize)]
pub struct CodingPatchPreview {
    pub coding_plan_id: String,
    pub coding_plan_sha256: String,
    pub goal: String,
    pub patch: PatchManifest,
    pub baseline: CargoTestPreview,
    pub staged: CargoTestPreview,
    pub approval_sha256: String,
}

pub struct VerifiedCodingPatch {
    preview: CodingPatchPreview,
    evidence: CodingVerification,
}

#[derive(Serialize)]
pub struct CodingPatchExport {
    pub output_path: PathBuf,
    pub patch_sha256: String,
    pub verification: CodingVerification,
}

impl VerifiedCodingPatch {
    pub fn evidence(&self) -> &CodingVerification {
        &self.evidence
    }
}

struct Prepared {
    preview: CodingPatchPreview,
    config: Config,
    baseline: Vec<Source>,
    staged: Vec<Source>,
}

pub fn preview(
    paths: &ProjectPaths,
    config: &Config,
    plan_id: Option<&str>,
    patch: &Path,
    image: &str,
) -> Result<CodingPatchPreview, RunError> {
    Ok(prepare(paths, config, plan_id, patch, image)?.preview)
}

pub fn verify(
    paths: &ProjectPaths,
    config: &Config,
    patch: &Path,
    approved: &CodingPatchPreview,
    progress: &impl Fn(&str),
) -> Result<VerifiedCodingPatch, RunError> {
    state_path(paths)?;
    let prepared = prepare(
        paths,
        config,
        Some(&approved.coding_plan_id),
        patch,
        &approved.baseline.image,
    )?;
    require_approved(&prepared.preview, approved)?;
    let docker = Docker::open()?;
    docker.inspect_image(&approved.baseline.image)?;
    let started = Instant::now();
    progress("Checking the baseline Rust snapshot");
    let baseline = cargo_test::run_snapshot(
        paths,
        &prepared.config,
        "Check the coding plan baseline",
        prepared.preview.baseline.clone(),
        &prepared.baseline,
        &docker,
        progress,
    )?;
    let baseline_exit = baseline.output.exit_code;
    if baseline.outcome.is_none() && !baseline.output.test_failed {
        return Err(RunError::new(
            5,
            "baseline_unverified",
            "The baseline did not pass or report a completed failing test suite.",
        )
        .with_run(&baseline.run_id));
    }
    let wall = prepared.preview.baseline.timeout_seconds + prepared.preview.staged.timeout_seconds;
    if started
        .elapsed()
        .as_secs()
        .saturating_add(prepared.preview.staged.timeout_seconds)
        > wall
    {
        return Err(RunError::budget(
            "The coding verification exhausted its shared wall-time budget.",
        ));
    }
    progress("Checking the staged Rust snapshot");
    let staged = cargo_test::run_snapshot(
        paths,
        &prepared.config,
        "Check the staged coding patch",
        prepared.preview.staged.clone(),
        &prepared.staged,
        &docker,
        progress,
    )?;
    if staged.outcome.is_none() {
        return Err(RunError::new(
            5,
            "staged_verification_failed",
            "The staged Rust snapshot did not pass its Cargo checks. The working tree is intact.",
        )
        .with_run(&staged.run_id));
    }
    let evidence = CodingVerification {
        coding_plan_id: approved.coding_plan_id.clone(),
        coding_plan_sha256: approved.coding_plan_sha256.clone(),
        image: approved.baseline.image.clone(),
        baseline_run_id: baseline.run_id,
        baseline_snapshot_sha256: approved.baseline.snapshot_sha256.clone(),
        baseline_exit_code: baseline_exit,
        staged_run_id: staged.run_id,
        staged_snapshot_sha256: approved.staged.snapshot_sha256.clone(),
    };
    Ok(VerifiedCodingPatch {
        preview: prepared.preview,
        evidence,
    })
}

pub fn apply(
    paths: &ProjectPaths,
    config: &Config,
    patch: &Path,
    verified: VerifiedCodingPatch,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let current = prepare(
        paths,
        config,
        Some(&verified.preview.coding_plan_id),
        patch,
        &verified.preview.baseline.image,
    )?;
    require_approved(&current.preview, &verified.preview)?;
    require_single_file(&current.preview)?;
    let mut manifest = current.preview.patch;
    manifest.coding_verification = Some(verified.evidence);
    apply_verified_patch(paths, config, &current.preview.goal, manifest, progress)
}

pub fn export_path(
    paths: &ProjectPaths,
    config: &Config,
    output: &Path,
) -> Result<PathBuf, RunError> {
    output_path(paths, &config.security, output)
}

pub fn require_single_file(preview: &CodingPatchPreview) -> Result<(), RunError> {
    if preview.patch.files.len() != 1 {
        return Err(RunError::invalid(
            "patch_requires_one_file",
            "Use --export to verify and export a multi-file patch.",
        ));
    }
    Ok(())
}

pub fn export(
    paths: &ProjectPaths,
    config: &Config,
    patch: &Path,
    output: &Path,
    verified: VerifiedCodingPatch,
) -> Result<CodingPatchExport, RunError> {
    let current = prepare(
        paths,
        config,
        Some(&verified.preview.coding_plan_id),
        patch,
        &verified.preview.baseline.image,
    )?;
    require_approved(&current.preview, &verified.preview)?;
    let output = export_path(paths, config, output)?;
    let diff = &current.preview.patch.diff;
    write_once(&output, diff.as_bytes())?;
    Ok(CodingPatchExport {
        output_path: output,
        patch_sha256: digest(diff.as_bytes()),
        verification: verified.evidence,
    })
}

fn prepare(
    paths: &ProjectPaths,
    config: &Config,
    plan_id: Option<&str>,
    patch: &Path,
    image: &str,
) -> Result<Prepared, RunError> {
    authorize_patch(config, None)?;
    if !sandbox::valid_image_id(image) {
        return Err(RunError::invalid(
            "invalid_sandbox_image",
            "Specify a trusted local Docker image by its full sha256 image ID.",
        ));
    }
    let (plan, mut effective, checksum) = coding::load_checked(paths, config, plan_id)?;
    if plan.task.scope.write_paths.is_empty() {
        return Err(RunError::denied(
            "The saved coding plan has an empty write scope.",
        ));
    }
    let diff = read_coding_diff(paths, patch, &config.security)?;
    let resolved = resolve_coding_diff(paths, &effective, &diff, &plan.task.scope.write_paths)?;
    let (baseline, excluded) = cargo_test::collect_sources(paths, &effective, true)?;
    if plan
        .verification_paths
        .iter()
        .any(|path| !baseline.iter().any(|source| &source.reference.path == path))
    {
        return Err(RunError::denied(
            "The approved Git-tracked Cargo snapshot omits a required verification path.",
        ));
    }
    let mut staged = baseline.clone();
    let mut files = Vec::with_capacity(resolved.len());
    for (file, replacement) in resolved {
        if !plan
            .context
            .ranges
            .iter()
            .any(|range| range.path == file.path && range.sha256 == file.before_sha256)
        {
            return Err(RunError::recovery(
                "stale_source",
                "A patch target changed after its saved coding plan.",
            ));
        }
        let target = staged
            .iter_mut()
            .find(|source| {
                source.reference.path == file.path && source.reference.sha256 == file.before_sha256
            })
            .ok_or_else(|| {
                RunError::denied("The target must be in the approved Git-tracked Cargo snapshot.")
            })?;
        target.bytes = replacement.into_bytes();
        target.reference.sha256.clone_from(&file.after_sha256);
        files.push(file);
    }
    let manifest = PatchManifest {
        diff,
        files,
        coding_verification: None,
    };
    if staged
        .iter()
        .map(|source| source.bytes.len())
        .sum::<usize>()
        > cargo_test::MAX_SOURCE_BYTES
    {
        return Err(RunError::budget(
            "The staged Rust snapshot exceeds the sandbox source limit.",
        ));
    }
    effective.budget.max_wall_time_seconds =
        (config.budget.max_wall_time_seconds / 2).min(MAX_CHECK_SECONDS);
    if effective.budget.max_wall_time_seconds == 0 {
        return Err(RunError::budget(
            "The coding verification needs time for two sandbox checks.",
        ));
    }
    let baseline_preview = cargo_test::preview(paths, &effective, image, &baseline, excluded)?;
    let staged_preview = cargo_test::preview(paths, &effective, image, &staged, excluded)?;
    let approval_sha256 = json_digest(&(
        "coding-patch-v1",
        &plan.task.task_id,
        &checksum,
        &manifest,
        &baseline_preview,
        &staged_preview,
        reporting_digest(config)?,
    ))?;
    let preview = CodingPatchPreview {
        coding_plan_id: plan.task.task_id,
        coding_plan_sha256: checksum,
        goal: plan.task.goal,
        patch: manifest,
        baseline: baseline_preview,
        staged: staged_preview,
        approval_sha256,
    };
    Ok(Prepared {
        preview,
        config: effective,
        baseline,
        staged,
    })
}

fn require_approved(
    current: &CodingPatchPreview,
    approved: &CodingPatchPreview,
) -> Result<(), RunError> {
    if current.approval_sha256 != approved.approval_sha256 {
        return Err(RunError::recovery(
            "stale_coding_patch",
            "The approved diff, source snapshot, or settings changed. Review another preview.",
        ));
    }
    Ok(())
}
