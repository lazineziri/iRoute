use std::{
    fs,
    path::{Path, PathBuf},
    time::Instant,
};

use iroute_core::{
    Approval, Config, OutputFormat,
    report::{
        CARGO_TEST_STEP, CargoTestManifest, DRAFT_TASK, ModelExecutor, PlanTask, REPORT_TASK,
        SourceRef, TaskPlan, TaskResult, Usage, Verification,
    },
};
use iroute_storage::{RecoverySpec, ReportCheckpoint, RunSnapshot, Store, StoredArtifact};
use serde::Serialize;
use serde_json::json;
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{check_state_directory, digest, ensure_state_directory, lock_run},
    sandbox::{self, CARGO_ARGS, CargoOutput, Docker},
};

use super::{
    RunError, RunOutcome, extension, json_digest, ms, now_ms, open_store, plan_snapshot,
    pretty_json,
    recovery::{Publication, artifact_directories, artifact_name, check_published, media_type},
    root_name,
};

const MAX_SECONDS: u64 = 120;
const MAX_FILES: u64 = 512;
pub(super) const MAX_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Eq, PartialEq, Serialize)]
pub struct CargoTestPreview {
    pub project_id: String,
    pub image: String,
    pub files: Vec<SourceRef>,
    pub snapshot_sha256: String,
    pub excluded_files: usize,
    pub timeout_seconds: u64,
    pub command: &'static [&'static str],
}

pub fn prepare_cargo_test(
    paths: &ProjectPaths,
    config: &Config,
    image: &str,
) -> Result<CargoTestPreview, RunError> {
    Docker::open()?.inspect_image(image)?;
    let (sources, excluded) = collect_sources(paths, config, false)?;
    preview(paths, config, image, &sources, excluded)
}

#[derive(Clone)]
pub(super) struct Source {
    pub reference: SourceRef,
    pub bytes: Vec<u8>,
}

pub(super) struct SandboxSource {
    _temp: tempfile::TempDir,
    pub path: PathBuf,
}

impl SandboxSource {
    pub fn new(sources: &[Source]) -> Result<Self, RunError> {
        let temp = tempfile::Builder::new()
            .prefix("iroute-cargo-source-")
            .tempdir()
            .map_err(|_| RunError::io("Could not create a private sandbox snapshot."))?;
        let path = temp
            .path()
            .canonicalize()
            .map_err(|_| RunError::io("Could not locate the sandbox snapshot."))?
            .join("source");
        fs::create_dir(&path)
            .map_err(|_| RunError::io("Could not create the sandbox source directory."))?;
        for source in sources {
            sandbox::stage_file(&path, &source.reference.path, &source.bytes)?;
        }
        Ok(Self { _temp: temp, path })
    }
}

pub(super) fn preview(
    paths: &ProjectPaths,
    config: &Config,
    image: &str,
    sources: &[Source],
    excluded: usize,
) -> Result<CargoTestPreview, RunError> {
    let files = sources
        .iter()
        .map(|source| source.reference.clone())
        .collect::<Vec<_>>();
    Ok(CargoTestPreview {
        project_id: digest(root_name(paths)?.as_bytes()),
        image: image.into(),
        snapshot_sha256: json_digest(&files)?,
        files,
        excluded_files: excluded,
        timeout_seconds: config.budget.max_wall_time_seconds.min(MAX_SECONDS),
        command: CARGO_ARGS,
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn collect_sources(
    paths: &ProjectPaths,
    config: &Config,
    protect_content: bool,
) -> Result<(Vec<Source>, usize), RunError> {
    collect_sources_except(paths, config, protect_content, |_| false)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn collect_sources_except(
    paths: &ProjectPaths,
    config: &Config,
    protect_content: bool,
    exclude: impl Fn(&str) -> bool,
) -> Result<(Vec<Source>, usize), RunError> {
    let tracked = crate::repository::tracked_paths(paths, ".")?;
    let count = tracked.len();
    let mut total = 0;
    let mut sources = Vec::new();
    for name in tracked {
        if exclude(&name)
            || name.len() > 240
            || name.chars().any(|character| {
                character.is_control()
                    || matches!(character, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
            || name.split('/').any(|part| {
                ["credentials", "credentials.toml"]
                    .iter()
                    .any(|name| part.eq_ignore_ascii_case(name))
            })
        {
            continue;
        }
        let Some((reference, bytes)) = crate::execution_files::snapshot_file(
            paths,
            &config.security,
            Path::new(&name),
            MAX_FILE_BYTES,
        )?
        else {
            continue;
        };
        if protect_content && std::str::from_utf8(&bytes).is_ok_and(super::likely_secret) {
            continue;
        }
        total += bytes.len();
        if total > MAX_SOURCE_BYTES
            || sources.len() as u64 >= config.context.max_input_files.min(MAX_FILES)
        {
            return Err(RunError::budget(
                "The tracked project exceeds the sandbox snapshot limits.",
            ));
        }
        sources.push(Source { reference, bytes });
    }
    if ["Cargo.toml", "Cargo.lock"]
        .iter()
        .any(|name| !sources.iter().any(|file| file.reference.path == *name))
    {
        return Err(RunError::invalid(
            "incomplete_cargo_workspace",
            "The sandbox needs an eligible Git-tracked Cargo.toml and Cargo.lock at the project root.",
        ));
    }
    let excluded = count - sources.len();
    Ok((sources, excluded))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) fn collect_sources(
    _: &ProjectPaths,
    _: &Config,
    _: bool,
) -> Result<(Vec<Source>, usize), RunError> {
    Err(RunError::new(
        8,
        "sandbox_unavailable",
        "The Cargo sandbox adapter is unavailable on this platform.",
    ))
}

pub fn run_cargo_test(
    paths: &ProjectPaths,
    config: &Config,
    goal: &str,
    approved: &CargoTestPreview,
    approval: Option<Approval>,
    progress: impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    if config.security.approval == Approval::Never || approval == Some(Approval::Never) {
        return Err(RunError::denied(
            "The current policy disallows approving Cargo sandbox execution.",
        ));
    }
    let docker = Docker::open()?;
    docker.inspect_image(&approved.image)?;
    let (sources, excluded) = collect_sources(paths, config, false)?;
    let current = preview(paths, config, &approved.image, &sources, excluded)?;
    if current.snapshot_sha256 != approved.snapshot_sha256
        || current.project_id != approved.project_id
        || current.timeout_seconds != approved.timeout_seconds
        || current.excluded_files != approved.excluded_files
        || current.files != approved.files
        || current.command != approved.command
    {
        return Err(RunError::new(
            4,
            "stale_sandbox",
            "The selected sources or sandbox limits changed. Review a new preview.",
        ));
    }
    let check = run_snapshot(paths, config, goal, current, &sources, &docker, &progress)?;
    check.passed()
}

pub(super) struct SnapshotCheck {
    pub run_id: String,
    pub output: CargoOutput,
    pub outcome: Option<RunOutcome>,
}

impl SnapshotCheck {
    pub fn passed(self) -> Result<RunOutcome, RunError> {
        self.outcome
            .ok_or_else(|| command_failure(self.output.exit_code).with_run(&self.run_id))
    }
}

pub(super) fn run_snapshot(
    paths: &ProjectPaths,
    config: &Config,
    goal: &str,
    current: CargoTestPreview,
    sources: &[Source],
    docker: &Docker,
    progress: &impl Fn(&str),
) -> Result<SnapshotCheck, RunError> {
    run_snapshot_controlled(
        paths,
        config,
        goal,
        current,
        sources,
        CheckControl {
            docker,
            progress,
            cancelled: &|| false,
            on_start: &|_| Ok(()),
        },
    )
}

pub(super) struct CheckControl<'a> {
    pub docker: &'a Docker,
    pub progress: &'a dyn Fn(&str),
    pub cancelled: &'a dyn Fn() -> bool,
    pub on_start: &'a dyn Fn(&str) -> Result<(), RunError>,
}

pub(super) fn run_snapshot_controlled(
    paths: &ProjectPaths,
    config: &Config,
    goal: &str,
    current: CargoTestPreview,
    sources: &[Source],
    control: CheckControl<'_>,
) -> Result<SnapshotCheck, RunError> {
    let CheckControl {
        docker,
        progress,
        cancelled,
        on_start,
    } = control;
    let format = config.reporting.output_format;
    let report = format!("report.{}", extension(format));
    let tasks = cargo_tasks(current.files, &report);
    let manifest = CargoTestManifest {
        image: current.image,
        snapshot_sha256: current.snapshot_sha256,
        timeout_seconds: current.timeout_seconds,
    };
    let action = action_digest(&manifest)?;
    let mut plan = plan_snapshot(paths, config, goal, report, tasks, action.clone())?;
    plan.cargo_test = Some(manifest);
    let manifest = plan.cargo_test.as_ref().ok_or_else(invalid_checkpoint)?;
    let started = Instant::now();
    let run_id = format!("run-{}", Uuid::new_v4());
    let mut store = open_store(paths)?;
    let _lock = lock_run(paths, &run_id)?;
    let recovery = RecoverySpec {
        route_digest: action,
        reporting_digest: extension(format).into(),
        export_path: None,
        started_at_ms: now_ms()?,
        remote_allowed: false,
        reuse: false,
        chatgpt_preview: None,
        review_batches: None,
    };

    let stage = SandboxSource::new(sources)?;
    store.begin_run(&run_id, &plan, root_name(paths)?, &config.budget, &recovery)?;
    (|| {
        on_start(&run_id)?;
        progress(&format!("Run {run_id}"));
        store.start_cargo_test(&run_id, &recovery.route_digest)?;
        progress("Cargo sandbox intent recorded");
        let output = match docker.test(
            &manifest.image,
            &stage.path,
            &format!("iroute-{run_id}"),
            manifest.timeout_seconds,
            cancelled,
        ) {
            Err(error) if error.code == "batch_cancelled" => {
                store.fail_run(&run_id, error.code)?;
                return Err(error);
            }
            result => result?,
        };
        store.record_cargo_exit(&run_id, json!(&output))?;
        progress(&format!("Sandbox exited with status {}", output.exit_code));
        if output.exit_code != 0 {
            let error = command_failure(output.exit_code);
            store.fail_run(&run_id, error.code)?;
            return Ok(SnapshotCheck {
                run_id: run_id.clone(),
                output,
                outcome: None,
            });
        }
        let checkpoint = receipt(
            &plan,
            manifest,
            &output,
            format,
            &run_id,
            ms(started.elapsed()),
        )?;
        store.checkpoint_cargo_test(&checkpoint)?;
        progress("Cargo sandbox result verified");
        let outcome = publish(paths, &plan, &run_id, &mut store, checkpoint, progress)?;
        Ok(SnapshotCheck {
            run_id: run_id.clone(),
            output,
            outcome: Some(outcome),
        })
    })()
    .map_err(|error: RunError| error.with_run(&run_id))
}

pub(super) fn resume_cargo_test(
    paths: &ProjectPaths,
    run_id: &str,
    snapshot: RunSnapshot,
    store: &mut Store,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let request = snapshot.recovery.ok_or_else(invalid_checkpoint)?;
    let manifest = snapshot
        .plan
        .cargo_test
        .as_ref()
        .ok_or_else(invalid_checkpoint)?;
    if request.route_digest != action_digest(manifest)?
        || request.route_digest != snapshot.plan.source_digest
        || request.remote_allowed
        || request.export_path.is_some()
    {
        return Err(invalid_checkpoint());
    }
    let Some(checkpoint) = store.load_checkpoint(run_id)? else {
        if store.step(run_id, CARGO_TEST_STEP)?.is_some() {
            store.mark_uncertain(run_id, CARGO_TEST_STEP)?;
        }
        let error = RunError::recovery(
            "sandbox_interrupted",
            "The Cargo run was interrupted before a verified result was saved. Review a new run to retry.",
        );
        store.fail_run(run_id, error.code)?;
        return Err(error);
    };
    let step = store
        .step(run_id, CARGO_TEST_STEP)?
        .ok_or_else(invalid_checkpoint)?;
    if step.state != "applied" || step.action_digest != request.route_digest {
        return Err(invalid_checkpoint());
    }
    publish(paths, &snapshot.plan, run_id, store, checkpoint, progress)
}

fn command_failure(code: i32) -> RunError {
    match code {
        124 => RunError::budget("The Cargo sandbox reached its time limit."),
        125 => RunError::new(
            8,
            "sandbox_unavailable",
            "Docker refused the sandbox invocation.",
        ),
        _ => RunError::new(
            5,
            "cargo_test_failed",
            "Cargo did not complete successfully inside the sandbox.",
        ),
    }
}

fn action_digest(manifest: &CargoTestManifest) -> Result<String, RunError> {
    json_digest(&("cargo-test-docker-v1", CARGO_ARGS, manifest))
}

fn cargo_tasks(files: Vec<SourceRef>, report: &str) -> Vec<PlanTask> {
    vec![
        PlanTask {
            id: DRAFT_TASK.into(),
            title: "Build and test the approved Rust snapshot".into(),
            kind: "tool".into(),
            dependencies: vec![],
            preferred_slot: None,
            complexity: 2,
            risk: "medium".into(),
            capabilities: vec![CARGO_TEST_STEP.into()],
            inputs: files,
            outputs: vec!["cargo-exit".into()],
            acceptance: vec!["Cargo reports exit status zero in the restricted container".into()],
            requires_approval: true,
        },
        PlanTask {
            id: REPORT_TASK.into(),
            title: "Publish the verified Cargo result".into(),
            kind: "report".into(),
            dependencies: vec![DRAFT_TASK.into()],
            preferred_slot: None,
            complexity: 1,
            risk: "low".into(),
            capabilities: vec![],
            inputs: vec![],
            outputs: vec![report.into()],
            acceptance: vec!["Persist the source, image and output fingerprints".into()],
            requires_approval: false,
        },
    ]
}

fn receipt(
    plan: &TaskPlan,
    manifest: &CargoTestManifest,
    output: &CargoOutput,
    format: OutputFormat,
    run_id: &str,
    elapsed_ms: u64,
) -> Result<ReportCheckpoint, RunError> {
    let result = TaskResult {
        schema_version: 1, run_id: run_id.into(), task_id: DRAFT_TASK.into(), status: "completed".into(), artifacts: vec![],
        verification: Verification { passed: true, checks: vec!["Observed Cargo exit status zero in the isolated container".into()], limitations: vec!["Verification covers the approved snapshot and records hashes of bounded output captures.".into()] },
        executor: ModelExecutor { kind: "tool".into(), slot: "".into(), provider: "builtin".into(), model: CARGO_TEST_STEP.into() },
        usage: Usage::local(Some(0), Some(0)), attempts: 1, elapsed_ms, cache: None,
    };
    let bytes = match format {
        OutputFormat::Json => pretty_json(&json!({
            "schema_version": 1,
            "run_id": run_id,
            "plan_id": plan.id,
            "sandbox": manifest,
            "command": CARGO_ARGS,
            "cargo": output,
            "files": plan.tasks[0].inputs.len(),
        }))?,
        OutputFormat::Md => format!(
            concat!(
                "# Cargo test passed\n\nRun {}\n\nCommand `{}`\n\nImage `{}`\n\n",
                "Source SHA-256 `{}` across {} files\n\nExit status {}\n\n",
                "Captured stdout SHA-256 `{}` across {} bytes (truncated {})\n\n",
                "Captured stderr SHA-256 `{}` across {} bytes (truncated {})\n",
            ),
            run_id,
            CARGO_ARGS.join(" "),
            manifest.image,
            manifest.snapshot_sha256,
            plan.tasks[0].inputs.len(),
            output.exit_code,
            output.stdout.sha256,
            output.stdout.captured_bytes,
            output.stdout.truncated,
            output.stderr.sha256,
            output.stderr.captured_bytes,
            output.stderr.truncated,
        )
        .into_bytes(),
    };
    Ok(ReportCheckpoint {
        sha256: digest(&bytes),
        draft_json: String::from_utf8(bytes).map_err(|_| invalid_checkpoint())?,
        result,
        cache_admission: None,
    })
}

fn publish(
    paths: &ProjectPaths,
    plan: &TaskPlan,
    run_id: &str,
    store: &mut Store,
    checkpoint: ReportCheckpoint,
    progress: &dyn Fn(&str),
) -> Result<RunOutcome, RunError> {
    let mut result = checkpoint.result;
    if result.run_id != run_id
        || result.task_id != DRAFT_TASK
        || result.status != "completed"
        || !result.verification.passed
        || result.executor.model != CARGO_TEST_STEP
        || digest(checkpoint.draft_json.as_bytes()) != checkpoint.sha256
    {
        return Err(invalid_checkpoint());
    }
    let format = match plan.required_artifacts[0].as_str() {
        "report.md" => OutputFormat::Md,
        "report.json" => OutputFormat::Json,
        _ => return Err(invalid_checkpoint()),
    };
    let relative = artifact_name(run_id, &checkpoint.sha256, format);
    let path = paths.root.join(&relative);
    let directories = artifact_directories(paths, run_id);
    for dir in &directories {
        if dir.symlink_metadata().is_ok() {
            check_state_directory(dir)?;
        }
    }
    Publication {
        run_id,
        sha256: &checkpoint.sha256,
        bytes: checkpoint.draft_json.as_bytes(),
    }
    .apply(
        store,
        "artifact",
        &relative,
        &path,
        || {
            for dir in &directories {
                ensure_state_directory(dir)?;
            }
            Ok(())
        },
        progress,
    )?;
    check_published(&path, &checkpoint.sha256)?;
    result.artifacts = vec![relative.clone()];
    store.complete_run(
        &result,
        StoredArtifact {
            path: &relative,
            sha256: &checkpoint.sha256,
            media_type: media_type(format),
        },
        None,
    )?;
    Ok(RunOutcome {
        plan_id: plan.id.clone(),
        artifact_path: path,
        artifact_sha256: checkpoint.sha256,
        export_path: None,
        result,
        review: None,
        task_route: None,
    })
}

fn invalid_checkpoint() -> RunError {
    RunError::recovery(
        "sandbox_checkpoint_invalid",
        "The Cargo result does not match the saved sandbox action.",
    )
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::{os::unix::fs::symlink, process::Command};

    use iroute_core::PolicyCeiling;

    use crate::{ConfigOverrides, EffectiveConfig};

    use super::*;

    #[test]
    fn snapshot_uses_tracked_working_files_and_omits_protected_data_and_links() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        fs::write(root.join("untracked.txt"), "untracked").unwrap();
        fs::write(root.join(".env"), "fixture_secret").unwrap();
        symlink(root.join(".env"), root.join("linked.txt")).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "Cargo.toml", "Cargo.lock", ".env", "linked.txt"],
        ] {
            let result = Command::new("/usr/bin/git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let paths = ProjectPaths::new(root.canonicalize().unwrap(), None);
        let effective = EffectiveConfig::load(
            &paths,
            ConfigOverrides::default(),
            &PolicyCeiling::default(),
        )
        .unwrap();
        fs::write(root.join("Cargo.toml"), "[workspace]\n# working copy\n").unwrap();
        let (sources, excluded) = collect_sources(&paths, &effective.config, false).unwrap();
        assert_eq!(
            sources
                .iter()
                .map(|source| source.reference.path.as_str())
                .collect::<Vec<_>>(),
            ["Cargo.lock", "Cargo.toml"]
        );
        assert_eq!(sources[1].bytes, b"[workspace]\n# working copy\n");
        assert_eq!(excluded, 2);
    }

    #[test]
    fn recovery_never_dispatches_a_pending_sandbox_command() {
        let temp = tempfile::tempdir().unwrap();
        let paths = ProjectPaths::new(temp.path().canonicalize().unwrap(), None);
        crate::init(&paths, false).unwrap();
        let effective = EffectiveConfig::load(
            &paths,
            ConfigOverrides::default(),
            &PolicyCeiling::default(),
        )
        .unwrap();
        let config = &effective.config;
        let manifest = CargoTestManifest {
            image: format!("sha256:{}", "a".repeat(64)),
            snapshot_sha256: "b".repeat(64),
            timeout_seconds: 10,
        };
        let action = action_digest(&manifest).unwrap();
        let report = "report.md";
        let mut plan = plan_snapshot(
            &paths,
            config,
            "Test fixture",
            report.into(),
            cargo_tasks(vec![], report),
            action.clone(),
        )
        .unwrap();
        plan.cargo_test = Some(manifest);
        let run_id = format!("run-{}", Uuid::new_v4());
        let mut store = open_store(&paths).unwrap();
        let request = RecoverySpec {
            route_digest: action,
            reporting_digest: "md".into(),
            export_path: None,
            started_at_ms: 1,
            remote_allowed: false,
            reuse: false,
            chatgpt_preview: None,
            review_batches: None,
        };
        store
            .begin_run(
                &run_id,
                &plan,
                root_name(&paths).unwrap(),
                &config.budget,
                &request,
            )
            .unwrap();
        store
            .start_cargo_test(&run_id, &request.route_digest)
            .unwrap();
        let error =
            super::super::resume(&paths, config, &run_id, false, |_| panic!("must not run"))
                .err()
                .unwrap();
        assert_eq!(error.code, "sandbox_interrupted");
        assert_eq!(
            store.step(&run_id, CARGO_TEST_STEP).unwrap().unwrap().state,
            "uncertain"
        );
        assert_eq!(store.load_run(&run_id).unwrap().unwrap().status, "failed");
    }
}
