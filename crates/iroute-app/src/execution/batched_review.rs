use std::{
    fmt::Write as _,
    path::Path,
    time::{Duration, Instant},
};

use iroute_core::{
    Budget, Config, OutputFormat, Position,
    report::{
        DRAFT_TASK, ModelExecutor, TaskResult, Usage, Verification, VerifiedDraft, report_tasks,
    },
};
use iroute_storage::{RecoverySpec, ReportCheckpoint, RunSnapshot, Store, StoredArtifact};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    ProjectPaths,
    execution_files::{MAX_ARTIFACT_BYTES, digest, inspect_output_path, lock_run, output_path},
    repository::{self, BatchedSources, Sources, display_path},
    routing::{self, Route, RouteOptions},
};

use super::{
    InferenceStage, MIN_OUTPUT_TOKENS, REPOSITORY_SYSTEM, ReportRun, RepositoryReviewRequest,
    ReviewPart, RunError, RunOutcome, draft_prompt, estimated_input_tokens, extension, json_digest,
    markdown, ms, now_ms, open_store, plan_snapshot, pretty_json, recovery, root_name,
    route_digest,
};

#[derive(Deserialize, Serialize)]
struct SavedPart {
    candidate_json: String,
    executor: ModelExecutor,
    usage: Usage,
}

struct VerifiedPart {
    recorded: SavedPart,
    draft: VerifiedDraft,
}

struct BatchPrompt {
    prompt: String,
    format: Value,
    budget: Budget,
}

pub(super) fn run(
    paths: &ProjectPaths,
    config: &Config,
    request: RepositoryReviewRequest<'_>,
    goal: &str,
    started: Instant,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let options = RouteOptions {
        allow_remote: request.allow_remote,
        ..Default::default()
    };
    Route::new(config, options)?;
    progress("Preparing repository review batches");
    let selected = repository::collect_batched(paths, config, request.path, request.focus)?;
    let prompts = prepare(config, &config.budget, goal, &selected)?;
    let format = format!("report.{}", extension(config.reporting.output_format));
    let tasks = report_tasks(
        selected.files.clone(),
        format.clone(),
        Position::Worker,
        false,
        None,
    );
    let mut plan = plan_snapshot(paths, config, goal, format, tasks, selected.fingerprint()?)?;
    plan.repository = Some(selected.scope.clone());

    let export = request
        .output
        .map(|path| output_path(paths, &config.security, path))
        .transpose()?;
    let saved = RecoverySpec {
        route_digest: route_digest(paths, config, Position::Worker, false, None, true, None)?,
        reporting_digest: recovery::reporting_digest(config)?,
        export_path: export
            .as_deref()
            .map(|path| recovery::relative_export(paths, path).map(str::to_owned))
            .transpose()?,
        started_at_ms: now_ms()?.saturating_sub(ms(started.elapsed())),
        remote_allowed: options.allow_remote
            && config.security.approval != iroute_core::Approval::Never,
        reuse: false,
        chatgpt_preview: None,
        review_batches: Some(selected.batches.len()),
    };
    let run_id = format!("run-{}", Uuid::new_v4());
    let run = ReportRun {
        paths,
        config,
        plan,
        export,
        sources: Sources::default(),
        budget: config.budget.clone(),
        run_id,
        started,
        elapsed_before: Duration::ZERO,
        chatgpt_preview: None,
    };
    run.time_remaining()?;
    let mut store = open_store(paths)?;
    let _lock = lock_run(paths, &run.run_id)?;
    store.begin_run(
        &run.run_id,
        &run.plan,
        root_name(paths)?,
        &run.budget,
        &saved,
    )?;
    progress(&format!(
        "Run {} with {} review batches",
        run.run_id,
        prompts.len()
    ));
    drive(
        &run, &mut store, &saved, &selected, prompts, options, progress,
    )
    .map_err(|error| error.with_run(&run.run_id))
}

pub(super) fn resume(
    paths: &ProjectPaths,
    config: &Config,
    store: &mut Store,
    run_id: &str,
    snapshot: RunSnapshot,
    allow_remote: bool,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let saved = snapshot.recovery.ok_or_else(recovery::invalid_checkpoint)?;
    let selected = recheck_snapshot(paths, config, &snapshot.plan)?;
    if saved.review_batches != Some(selected.batches.len()) {
        return Err(recovery::invalid_checkpoint());
    }
    let export = saved
        .export_path
        .as_deref()
        .map(|path| {
            if snapshot.completed.is_some() {
                inspect_output_path(paths, &config.security, Path::new(path))
            } else {
                crate::execution_files::authorized_output(
                    paths,
                    &config.security,
                    &paths.root.join(path),
                )
            }
        })
        .transpose()?;
    if let Some(completed) = snapshot.completed {
        return recovery::completed_outcome(
            paths,
            run_id,
            snapshot.plan.id,
            export,
            completed,
            None,
            DRAFT_TASK,
        );
    }
    if saved.reporting_digest != recovery::reporting_digest(config)? {
        return Err(RunError::recovery(
            "stale_config",
            "Reporting settings changed since this review started. Restore the settings or start a new run.",
        ));
    }
    let budget = recovery::restricted_budget(snapshot.budget, &config.budget);
    let prompts = prepare(config, &budget, &snapshot.plan.goal, &selected)?;
    let run = ReportRun {
        paths,
        config,
        plan: snapshot.plan,
        export,
        sources: Sources::default(),
        budget,
        run_id: run_id.into(),
        started: Instant::now(),
        elapsed_before: Duration::from_millis(now_ms()?.saturating_sub(saved.started_at_ms)),
        chatgpt_preview: None,
    };
    let options = RouteOptions {
        allow_remote: allow_remote && saved.remote_allowed,
        ..Default::default()
    };
    drive(&run, store, &saved, &selected, prompts, options, progress)
}

fn recheck_snapshot(
    paths: &ProjectPaths,
    config: &Config,
    plan: &iroute_core::report::TaskPlan,
) -> Result<BatchedSources, RunError> {
    let scope = plan
        .repository
        .as_ref()
        .ok_or_else(recovery::invalid_checkpoint)?;
    let current =
        repository::collect_batched(paths, config, Some(Path::new(&scope.path)), scope.focus)
            .map_err(|error| match error.code {
                "invalid_review_path" | "no_review_sources" | "not_git_repository" => {
                    repository::stale_source()
                }
                _ => error,
            })?;
    if current.fingerprint()? != plan.source_digest {
        return Err(repository::stale_source());
    }
    Ok(current)
}

fn prepare(
    config: &Config,
    budget: &Budget,
    goal: &str,
    selected: &BatchedSources,
) -> Result<Vec<BatchPrompt>, RunError> {
    let calls = selected.batches.len() as u64;
    if calls > budget.max_model_calls {
        return Err(RunError::budget(
            "The review needs one model call per batch. Narrow the scope or raise budget.max_model_calls.",
        ));
    }
    let mut drafts = Vec::with_capacity(selected.batches.len());
    let mut total_input = 0;
    for batch in &selected.batches {
        let (system, prompt, format) = draft_prompt(goal, batch, config.reporting.redact_paths);
        let input = estimated_input_tokens(system, &prompt, &format);
        if input > config.context.max_context_tokens {
            return Err(RunError::budget(
                "A review batch exceeds context.max_context_tokens.",
            ));
        }
        total_input += input;
        drafts.push((prompt, format, input));
    }
    let output = (budget.max_total_tokens.saturating_sub(total_input) / calls)
        .min(routing::effort_output_limit(config.execution.effort));
    if output < MIN_OUTPUT_TOKENS {
        return Err(RunError::budget(
            "The review batches exceed budget.max_total_tokens. Narrow the scope or raise the budget.",
        ));
    }
    Ok(drafts
        .into_iter()
        .map(|(prompt, format, input)| BatchPrompt {
            prompt,
            format,
            budget: Budget {
                max_model_calls: 1,
                max_total_tokens: input + output,
                max_api_cost_usd: budget.max_api_cost_usd / calls as f64,
                max_wall_time_seconds: budget.max_wall_time_seconds,
            },
        })
        .collect())
}

fn drive(
    run: &ReportRun<'_>,
    store: &mut Store,
    saved: &RecoverySpec,
    selected: &BatchedSources,
    prompts: Vec<BatchPrompt>,
    options: RouteOptions,
    progress: &impl Fn(&str),
) -> Result<RunOutcome, RunError> {
    let mut parts = Vec::with_capacity(prompts.len());
    let mut can_dispatch = false;
    let checkpoint = store.load_checkpoint(&run.run_id)?;
    for (
        index,
        (
            sources,
            BatchPrompt {
                prompt,
                format,
                budget,
            },
        ),
    ) in selected.batches.iter().zip(prompts).enumerate()
    {
        let step = format!("review-part-{}", index + 1);
        let recorded = match store.step(&run.run_id, &step)? {
            Some(intent) if intent.state == "applied" => {
                let recorded: SavedPart = store
                    .review_part(&run.run_id, &step)?
                    .ok_or_else(recovery::invalid_checkpoint)?;
                if intent.result_digest.as_deref() != Some(json_digest(&recorded)?.as_str()) {
                    return Err(recovery::invalid_checkpoint());
                }
                recorded
            }
            Some(_) => {
                store.mark_uncertain(&run.run_id, &step)?;
                return Err(RunError::recovery(
                    "inference_uncertain",
                    "A review batch has an unconfirmed model call. Start a new review if you want to request inference again.",
                ));
            }
            None if checkpoint.is_some() => return Err(recovery::invalid_checkpoint()),
            None => {
                if !can_dispatch {
                    if saved.route_digest
                        != route_digest(
                            run.paths,
                            run.config,
                            options.position,
                            false,
                            None,
                            true,
                            None,
                        )?
                    {
                        return Err(RunError::recovery(
                            "stale_config",
                            "Review routing settings changed. Restore the settings or start a new run.",
                        ));
                    }
                    if saved.remote_allowed && !options.allow_remote {
                        return Err(RunError::denied(
                            "Use resume --allow-remote to reauthorize the remaining review batches.",
                        ));
                    }
                    can_dispatch = true;
                }
                let reply = run.dispatch(
                    store,
                    InferenceStage {
                        options,
                        system: REPOSITORY_SYSTEM,
                        prompt,
                        format,
                        review: false,
                        reuse: false,
                        part: Some(ReviewPart {
                            index,
                            step: &step,
                            budget: &budget,
                            sources,
                        }),
                        avoid: None,
                    },
                    progress,
                )?;
                let draft = sources.verify_candidate(&reply.content)?;
                let recorded = SavedPart {
                    candidate_json: reply.content,
                    executor: reply.executor,
                    usage: reply.usage,
                };
                check_usage(&recorded.usage, &budget)?;
                store.checkpoint_review_part(
                    &run.run_id,
                    &step,
                    &recorded,
                    &json_digest(&recorded)?,
                )?;
                progress(&format!(
                    "Verified review batch {} of {}",
                    index + 1,
                    selected.batches.len()
                ));
                parts.push(VerifiedPart { recorded, draft });
                continue;
            }
        };
        check_usage(&recorded.usage, &budget)?;
        let draft = sources.verify_candidate(&recorded.candidate_json)?;
        parts.push(VerifiedPart { recorded, draft });
    }
    recheck_snapshot(run.paths, run.config, &run.plan)?;
    let mut result = build_result(run, &parts, checkpoint.as_ref())?;
    let bytes = render(run, selected, &parts, &result)?;
    if bytes.len() > MAX_ARTIFACT_BYTES {
        return Err(RunError::budget(
            "The assembled review exceeds the report size limit.",
        ));
    }
    let sha256 = digest(&bytes);
    if let Some(checkpoint) = checkpoint {
        if checkpoint.sha256 != sha256 {
            return Err(recovery::invalid_checkpoint());
        }
    } else {
        let checkpoint = ReportCheckpoint {
            draft_json: String::new(),
            result,
            sha256,
            cache_admission: None,
        };
        store.checkpoint_combined_review(&checkpoint)?;
        result = checkpoint.result;
        progress("Verified all review batches and saved the final report checkpoint");
    }

    let (artifact_path, relative, artifact_sha256) =
        run.publish_files(store, &bytes, progress, || {
            recheck_snapshot(run.paths, run.config, &run.plan).map(|_| ())
        })?;
    result.artifacts = vec![relative.clone()];
    store.complete_run(
        &result,
        StoredArtifact {
            path: &relative,
            sha256: &artifact_sha256,
            media_type: recovery::media_type(run.config.reporting.output_format),
        },
        None,
    )?;
    progress("Report committed");
    Ok(RunOutcome {
        plan_id: run.plan.id.clone(),
        artifact_path,
        artifact_sha256,
        export_path: run.export.clone(),
        result,
        review: None,
        task_route: None,
    })
}

fn check_usage(usage: &Usage, budget: &Budget) -> Result<(), RunError> {
    let tokens = usage
        .input_tokens
        .unwrap_or(0)
        .saturating_add(usage.output_tokens.unwrap_or(0));
    if tokens > budget.max_total_tokens
        || (usage.billing_kind == "api"
            && usage
                .cost_usd
                .is_none_or(|cost| cost > budget.max_api_cost_usd))
    {
        return Err(RunError::budget(
            "A review batch exceeded its limits or its API usage could not be verified.",
        ));
    }
    Ok(())
}

fn build_result(
    run: &ReportRun<'_>,
    parts: &[VerifiedPart],
    checkpoint: Option<&ReportCheckpoint>,
) -> Result<TaskResult, RunError> {
    if let Some(saved) = checkpoint {
        recovery::validate_result(&saved.result, &run.run_id)?;
    }
    let first = parts.first().ok_or_else(recovery::invalid_checkpoint)?;
    let mut executor = first.recorded.executor.clone();
    if parts.iter().any(|part| {
        let current = &part.recorded.executor;
        current.provider != executor.provider || current.model != executor.model
    }) {
        executor.provider = "mixed".into();
        executor.model = "multiple".into();
    }
    let usages = || parts.iter().map(|part| &part.recorded.usage);
    let input = usages().try_fold(0_u64, |sum, usage| {
        Some(sum.saturating_add(usage.input_tokens?))
    });
    let output = usages().try_fold(0_u64, |sum, usage| {
        Some(sum.saturating_add(usage.output_tokens?))
    });
    let mut aggregate = if usages().any(|usage| usage.billing_kind == "api") {
        let paid_cost = usages()
            .filter(|usage| usage.billing_kind == "api")
            .try_fold(0.0, |sum, usage| Some(sum + usage.cost_usd?));
        Usage::api(input, output, paid_cost)
    } else {
        Usage::local(input, output)
    };
    if usages().any(|usage| usage.billing_kind != aggregate.billing_kind) {
        aggregate.billing_kind = "unknown".into();
    }
    Ok(TaskResult {
        schema_version: 1,
        run_id: run.run_id.clone(),
        task_id: DRAFT_TASK.into(),
        status: "completed".into(),
        artifacts: Vec::new(),
        verification: Verification {
            passed: true,
            checks: vec![
                "Every planned review batch has a verified checkpoint".into(),
                "All quotations match the cited lines in the recorded Git-tracked sources".into(),
            ],
            limitations: vec![
                "Factual accuracy and completeness of findings require human review.".into(),
                "The report covers the selected source ranges, including the limitations recorded in coverage.".into(),
            ],
        },
        executor,
        usage: aggregate,
        attempts: u8::try_from(parts.len()).map_err(|_| recovery::invalid_checkpoint())?,
        elapsed_ms: checkpoint.map_or_else(|| ms(run.elapsed()), |saved| saved.result.elapsed_ms),
        cache: None,
    })
}

fn render(
    run: &ReportRun<'_>,
    selected: &BatchedSources,
    parts: &[VerifiedPart],
    result: &TaskResult,
) -> Result<Vec<u8>, RunError> {
    let reporting = &run.config.reporting;
    let scope = &selected.scope;
    let omitted = scope.tracked_files.saturating_sub(scope.selected_files);
    let coverage = json!({
        "path": (!reporting.redact_paths).then_some(&scope.path),
        "focus": scope.focus,
        "tracked_files": scope.tracked_files,
        "selected_files": scope.selected_files,
        "omitted_files": omitted,
        "excerpted_files": scope.excerpted_files,
        "source_ranges": selected.range_count(),
        "batches": parts.len(),
    });
    let mut report = format!(
        "# iRoute repository review\n\n**Run** {}\n\n**Goal** {}\n\n## Coverage\n\nReviewed {} source ranges across {} Git-tracked files. Completed {} batches. Omitted {} files. Clipped long lines in {} files.\n",
        result.run_id,
        markdown(&run.plan.goal),
        selected.range_count(),
        scope.selected_files,
        parts.len(),
        omitted,
        scope.excerpted_files,
    );
    let mut rendered = Vec::new();
    for (index, (batch, part)) in selected.batches.iter().zip(parts).enumerate() {
        let citations = batch.citations(part.draft.evidence(), reporting.redact_paths)?;
        let findings = part.draft.points().iter().zip(citations);
        let ranges = batch.files.iter().enumerate().map(|(index, file)| {
            (
                display_path(index, &file.source, reporting.redact_paths),
                &file.source.sha256,
                file.first_line,
                file.first_line + file.text.lines().count() - 1,
            )
        });
        if reporting.output_format == OutputFormat::Json {
            rendered.push(json!({
                "batch": index + 1,
                "summary": part.draft.summary(),
                "ranges": ranges.map(|(path, sha256, first, last)| json!({
                    "path": path, "sha256": sha256, "first_line": first, "last_line": last,
                })).collect::<Vec<_>>(),
                "findings": findings.map(|(point, citation)| json!({"finding": point, "evidence": citation})).collect::<Vec<_>>(),
                "executor": part.recorded.executor,
                "usage": reporting.include_usage.then_some(&part.recorded.usage),
            }));
        } else {
            let _ = writeln!(
                report,
                "\n## Batch {} ({} source ranges)\n\n{}\n",
                index + 1,
                batch.files.len(),
                markdown(part.draft.summary())
            );
            if reporting.include_usage {
                let _ = writeln!(
                    report,
                    "Model {} / {}\n",
                    markdown(&part.recorded.executor.provider),
                    markdown(&part.recorded.executor.model)
                );
            }
            for (point, citation) in findings {
                let _ = writeln!(
                    report,
                    "- {}\n  {} · line {} · {}\n  SHA-256 {}",
                    markdown(point),
                    markdown(&citation.path),
                    citation.line,
                    markdown(citation.quote),
                    citation.sha256
                );
            }
            report.push_str("\n### Source ranges\n\n");
            for (path, sha256, first, last) in ranges {
                let _ = writeln!(
                    report,
                    "- {} · lines {first}–{last} · SHA-256 {sha256}",
                    markdown(&path)
                );
            }
        }
    }
    if reporting.output_format == OutputFormat::Json {
        return pretty_json(&json!({
            "schema_version": 1,
            "run_id": result.run_id,
            "plan_id": run.plan.id,
            "goal": run.plan.goal,
            "repository": coverage,
            "parts": rendered,
            "verification": result.verification,
            "executor": result.executor,
            "usage": reporting.include_usage.then_some(&result.usage),
        }));
    }
    report.push_str("\n## Verification\n\n");
    for check in &result.verification.checks {
        let _ = writeln!(report, "- {check}");
    }
    for limitation in &result.verification.limitations {
        let _ = writeln!(report, "\n{limitation}");
    }
    if reporting.include_usage {
        let token_count = |count: Option<u64>| {
            count.map_or_else(|| "unknown".to_owned(), |count| count.to_string())
        };
        let _ = writeln!(
            report,
            "\n## Usage\n\n{} model calls. Input tokens {}. Output tokens {}.",
            result.attempts,
            token_count(result.usage.input_tokens),
            token_count(result.usage.output_tokens)
        );
        if let Some(cost) = result.usage.cost_usd {
            let _ = writeln!(report, "Estimated API cost {cost:.6} USD.");
        }
    }
    Ok(report.into_bytes())
}
