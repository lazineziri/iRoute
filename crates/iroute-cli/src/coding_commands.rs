use std::fmt::Write;

use iroute_app::{
    EffectiveConfig, ProjectPaths,
    coding::{self, ContextRequest, PlanRequest},
    execution::{
        ChatGptPreview,
        coding_batch::{self, BatchPreview, BatchStatus},
        coding_evaluation::{self, EvaluationPreview},
        coding_patch::{self, CodingPatchPreview},
        coding_proposal::{self, ProposalRequest},
    },
};
use iroute_core::Config;

use crate::{
    Failure, Response,
    grammar::{CodeCommand, CodingContext, CodingGoal, ProposalOptions},
    json_value, report_response, terminal_confirmation,
};

pub fn goal(
    paths: &ProjectPaths,
    config: &Config,
    task: CodingGoal,
    progress: impl Fn(&str),
) -> Result<Response, Failure> {
    let goal = task
        .goal
        .as_deref()
        .ok_or_else(|| Failure::invalid_arguments("Provide a coding goal."))?;
    let target = task
        .target
        .as_deref()
        .ok_or_else(|| Failure::invalid_arguments("Provide a target."))?;
    let plan = coding::plan(
        paths,
        config,
        PlanRequest {
            goal,
            context: request(target, &task.context),
            write_scope: &task.write_scope,
            read_only: false,
            save: true,
        },
    )?;
    propose(
        paths,
        config,
        Some(&plan.task.task_id),
        task.proposal,
        progress,
    )
}

fn propose(
    paths: &ProjectPaths,
    config: &Config,
    plan_id: Option<&str>,
    proposal: ProposalOptions,
    progress: impl Fn(&str),
) -> Result<Response, Failure> {
    let result = coding_proposal::propose(
        paths,
        config,
        ProposalRequest {
            plan_id,
            output: proposal.output.as_deref(),
            allow_remote: proposal.allow_remote,
            chatgpt_preview: proposal.chatgpt_preview.map(|account| ChatGptPreview {
                account,
                model: proposal.chatgpt_model,
            }),
        },
        progress,
    )?;
    let mut text = format!(
        "Proposal for {}\nModel {} / {}\nPatch SHA-256 {}",
        result.coding_plan_id, result.executor.provider, result.executor.model, result.patch_sha256,
    );
    if let Some(output) = &result.output_path {
        let _ = write!(text, "\nSaved diff to {}", output.display());
    }
    let _ = write!(
        text,
        "\n\n{}\nUse 'iroute code apply --preview' to inspect the sandbox checks.",
        result.patch.diff
    );
    Ok(Response::new(
        json_value(result)?,
        crate::terminal_session::terminal_text(&text),
    ))
}

pub fn handle(
    command: CodeCommand,
    paths: &ProjectPaths,
    load: impl Fn() -> Result<EffectiveConfig, Failure>,
    non_interactive: bool,
    progress: impl Fn(&str) + Sync,
) -> Result<Response, Failure> {
    if let CodeCommand::BatchStatus { id, cancel } = command {
        return batch_status_response(coding_batch::status(paths, id.as_deref(), cancel)?);
    }
    let effective = load()?;
    let config = &effective.config;
    match command {
        CodeCommand::BatchStatus { .. } => unreachable!(),
        CodeCommand::Evaluate {
            suite,
            image,
            preview,
        } => {
            if !preview {
                terminal_confirmation::require_terminal(
                    non_interactive,
                    "Coding evaluation needs terminal approval. Use 'iroute code evaluate --preview' for inspection.",
                )?;
            }
            let proposal = coding_evaluation::preview(paths, config, &suite, &image)?;
            let display = evaluation_text(&proposal);
            if preview {
                return Ok(Response::new(json_value(proposal)?, display));
            }
            if !terminal_confirmation::confirm(
                &display,
                "Type 'test' to run public and hidden checks in offline Docker, or press Enter to cancel. ",
                "test",
            )? {
                return Err(Failure::new(
                    4,
                    "approval_declined",
                    "Coding evaluation approval declined.",
                ));
            }
            let result =
                coding_evaluation::run(paths, &load()?.config, &suite, &proposal, progress)?;
            let mut text = format!("Coding evaluation {}", result.report.id);
            for case in &result.report.results {
                let _ = write!(text, "\n\n{}", case.id);
                for (arm, candidate) in &case.candidates {
                    let _ = write!(
                        text,
                        "\n  {}  {} ({})",
                        arm.label(),
                        candidate.quality.label(),
                        candidate.reason.replace('_', " ")
                    );
                }
            }
            let _ = write!(text, "\n\nReport {}", result.artifact_path.display());
            Ok(Response::new(json_value(result)?, text))
        }
        CodeCommand::Batch {
            manifest,
            image,
            preview,
        } => {
            if !preview {
                terminal_confirmation::require_terminal(
                    non_interactive,
                    "Coding batches need terminal approval. Use 'iroute code batch --preview' for inspection.",
                )?;
            }
            let proposal = coding_batch::preview(paths, config, &manifest, &image)?;
            let display = batch_text(&proposal);
            if preview {
                return Ok(Response::new(json_value(proposal)?, display));
            }
            if !terminal_confirmation::confirm(
                &display,
                "Type 'test' to approve private worktrees and offline Cargo checks, or press Enter to cancel. ",
                "test",
            )? {
                return Err(Failure::new(
                    4,
                    "approval_declined",
                    "Batch verification approval declined.",
                ));
            }
            let verified =
                coding_batch::verify(paths, &load()?.config, &manifest, &proposal, &progress)?;
            let reviewed = format!(
                "{}\nBatch {} passed the worker checks and the combined Cargo check.\n",
                display,
                verified.id(),
            );
            if !terminal_confirmation::confirm(
                &reviewed,
                "Type 'export' to publish the verified combined diff, or press Enter to cancel. ",
                "export",
            )? {
                let id = verified.id().to_owned();
                coding_batch::decline(paths, verified)?;
                let mut failure =
                    Failure::new(4, "approval_declined", "Batch export approval declined.");
                failure.run_id = Some(id);
                return Err(failure);
            }
            batch_status_response(coding_batch::export(
                paths,
                &load()?.config,
                &manifest,
                verified,
                progress,
            )?)
        }
        CodeCommand::Propose { plan_id, proposal } => {
            propose(paths, config, plan_id.as_deref(), proposal, progress)
        }
        CodeCommand::Apply {
            plan_id,
            patch,
            image,
            export,
            preview,
        } => {
            if !preview {
                terminal_confirmation::require_terminal(
                    non_interactive,
                    "Verified coding edits need terminal approvals. Use 'iroute code apply --preview' for inspection.",
                )?;
            }
            let proposal =
                coding_patch::preview(paths, config, plan_id.as_deref(), &patch, &image)?;
            let mut display = proposal_text(&proposal);
            if let Some(path) = &export {
                let output = coding_patch::export_path(paths, config, path)?;
                let _ = write!(display, "\nExport destination {output:?}\n");
            } else if !preview {
                coding_patch::require_single_file(&proposal)?;
            }
            if preview {
                return Ok(Response::new(json_value(proposal)?, display));
            }
            if !terminal_confirmation::confirm(
                &display,
                "Type 'test' to approve both offline Cargo checks, or press Enter to cancel. ",
                "test",
            )? {
                return Err(Failure::new(
                    4,
                    "approval_declined",
                    "Coding verification approval declined.",
                ));
            }
            let verified =
                coding_patch::verify(paths, &load()?.config, &patch, &proposal, &progress)?;
            let evidence = verified.evidence();
            let final_preview = format!(
                "{}\nBaseline run {} exited {}.\nStaged run {} passed.\n",
                display,
                evidence.baseline_run_id,
                evidence.baseline_exit_code,
                evidence.staged_run_id,
            );
            if let Some(output) = &export {
                if !terminal_confirmation::confirm(
                    &final_preview,
                    "Type 'export' to save the verified diff, or press Enter to cancel. ",
                    "export",
                )? {
                    return Err(Failure::new(
                        4,
                        "approval_declined",
                        "Verified patch export approval declined.",
                    ));
                }
                let result =
                    coding_patch::export(paths, &load()?.config, &patch, output, verified)?;
                let text = format!("Exported verified diff to {:?}", result.output_path);
                return Ok(Response::new(json_value(result)?, text));
            }
            if !terminal_confirmation::confirm(
                &final_preview,
                "Type 'apply' to approve the verified file replacement, or press Enter to cancel. ",
                "apply",
            )? {
                return Err(Failure::new(
                    4,
                    "approval_declined",
                    "Verified patch approval declined.",
                ));
            }
            report_response(coding_patch::apply(
                paths,
                &load()?.config,
                &patch,
                verified,
                progress,
            )?)
        }
        CodeCommand::Explain { target, context } => {
            let result = coding::explain(paths, config, request(&target, &context))?;
            let mut text = format!(
                "{} {} ({})",
                result.target.kind, result.target.name, result.target.path
            );
            for excerpt in &result.excerpts {
                let range = &excerpt.range;
                let _ = write!(
                    text,
                    "\n\n{}:{}–{}",
                    range.path, range.start_line, range.end_line
                );
                for (offset, line) in excerpt.text.lines().enumerate() {
                    let _ = write!(
                        text,
                        "\n  {:>4}  {}",
                        range.start_line + offset,
                        line.escape_debug()
                    );
                }
            }
            for link in &result.links {
                let _ = write!(
                    text,
                    "\n{} {} {} [{}]",
                    link.from.name,
                    link.relation.label(),
                    link.to.name,
                    link.confidence
                );
            }
            if result.unknown_dependencies > 0 {
                let _ = write!(
                    text,
                    "\n{} unresolved dependencies",
                    result.unknown_dependencies
                );
            }
            if result.context.truncated {
                let _ = write!(text, "\nContext reached its output limits.");
            }
            Ok(Response::new(json_value(result)?, text))
        }
        CodeCommand::Plan {
            check: true,
            plan_id,
            ..
        } => {
            let result = coding::check(paths, config, plan_id.as_deref())?;
            let text = format!(
                "Coding plan {:?} is current for {:?}",
                result.plan_id, result.target
            );
            Ok(Response::new(json_value(result)?, text))
        }
        CodeCommand::Plan {
            goal,
            target,
            write_scope,
            read_only,
            save,
            context,
            ..
        } => {
            let goal = goal
                .as_deref()
                .ok_or_else(|| Failure::invalid_arguments("Provide a coding goal."))?;
            let target = target
                .as_deref()
                .ok_or_else(|| Failure::invalid_arguments("Provide a target."))?;
            let result = coding::plan(
                paths,
                config,
                PlanRequest {
                    goal,
                    context: request(target, &context),
                    write_scope: &write_scope,
                    read_only,
                    save,
                },
            )?;
            let task = &result.task;
            let mut text = format!(
                "Coding plan {} ({})\nTarget  {}\nRead context  {} files, {} bytes\nVerification  {}\nBaseline checks  {}",
                task.task_id,
                if save { "saved" } else { "preview" },
                task.target.path,
                task.scope.read_paths.len(),
                result.context.source_bytes,
                task.verification.level,
                result.baseline.checks,
            );
            if task.scope.write_paths.is_empty() {
                let _ = write!(text, "\nProposed write scope  empty");
            } else {
                let _ = write!(
                    text,
                    "\nProposed write scope  {}",
                    task.scope.write_paths.join(", ")
                );
            }
            for step in &result.steps {
                let _ = write!(text, "\n  {}", step.title);
            }
            Ok(Response::new(json_value(result)?, text))
        }
    }
}

fn evaluation_text(preview: &EvaluationPreview) -> String {
    let mut text = format!(
        "Base commit {}\nApproval SHA-256 {}\nImage {}\nPublic command {}\nHidden command {}\nUp to {} seconds per check",
        preview.base_commit,
        preview.approval_sha256,
        preview.image,
        preview.public_command.join(" "),
        preview.hidden_command.join(" "),
        preview.timeout_seconds,
    );
    for case in &preview.cases {
        let _ = write!(
            text,
            "\n\n{}  {}  {}\n  Baseline {}\n  Hidden fixture {:?} {}\n  {} sandbox source files",
            case.id,
            case.target.escape_debug(),
            case.verification_level,
            case.baseline_sha256,
            case.hidden_fixture.path,
            case.hidden_fixture.sha256,
            case.sources.len(),
        );
        for (arm, candidate) in &case.candidates {
            let value = candidate
                .evidence
                .as_ref()
                .map(|evidence| evidence.patch_sha256.as_str())
                .or(candidate.error)
                .unwrap_or("unavailable");
            let _ = write!(text, "\n  {}  {}", arm.label(), value);
        }
    }
    text
}

fn batch_text(preview: &BatchPreview) -> String {
    let mut text = format!(
        "Base commit {}\nApproval SHA-256 {}\nImage {}\nCommand {}\nBaseline snapshot {}\nCombined snapshot {}\nUp to {} concurrent workers, {} seconds per check",
        preview.base_commit,
        preview.approval_sha256,
        preview.baseline.image,
        preview.baseline.command.join(" "),
        preview.baseline.snapshot_sha256,
        preview.integrated.snapshot_sha256,
        preview.max_parallel,
        preview.baseline.timeout_seconds,
    );
    let _ = write!(
        text,
        "\nCombined sandbox files ({} excluded)",
        preview.baseline.excluded_files
    );
    for file in &preview.baseline.files {
        let _ = write!(text, "\n  {}", file.path);
    }
    for worker in &preview.workers {
        let _ = write!(
            text,
            "\n\nWorker {} edits {}\n  Before {}\n  After  {}\n  Snapshot {}",
            worker.id,
            worker.target.path,
            worker.target.before_sha256,
            worker.target.after_sha256,
            worker.check.snapshot_sha256
        );
        if !worker.depends_on.is_empty() {
            let _ = write!(text, "\n  Depends on {}", worker.depends_on.join(", "));
        }
    }
    let _ = write!(text, "\n\n{}", preview.combined_diff);
    text
}

fn batch_status_response(status: BatchStatus) -> Result<Response, Failure> {
    let mut text = format!("Coding batch {} {}", status.record.id, status.record.status);
    for event in &status.record.events {
        if event["event"] == "check_finished" {
            let _ = write!(
                text,
                "\n  {} {}  {}  Exit {}",
                event["phase"].as_str().unwrap_or_default(),
                event["label"].as_str().unwrap_or_default(),
                event["run_id"].as_str().unwrap_or_default(),
                event["exit_code"]
            );
        }
    }
    if let Some(path) = &status.export_path {
        let _ = write!(text, "\nCombined diff {path}");
    }
    Ok(Response::new(json_value(status)?, text))
}

fn proposal_text(preview: &CodingPatchPreview) -> String {
    let mut text = format!(
        "Coding plan {}\nGoal {:?}\nApproval SHA-256 {}\nImage {}\nCommand {}\nBaseline snapshot {}\nStaged snapshot {}\nPer-check timeout {} seconds\nSandbox files ({} excluded)",
        preview.coding_plan_id,
        preview.goal,
        preview.approval_sha256,
        preview.baseline.image,
        preview.baseline.command.join(" "),
        preview.baseline.snapshot_sha256,
        preview.staged.snapshot_sha256,
        preview.baseline.timeout_seconds,
        preview.baseline.excluded_files,
    );
    for file in &preview.baseline.files {
        let _ = write!(text, "\n  {}", file.path);
    }
    for file in &preview.patch.files {
        let _ = write!(
            text,
            "\n{}\n  Before {}\n  After  {}",
            file.path, file.before_sha256, file.after_sha256
        );
    }
    let _ = write!(text, "\n\n{}", preview.patch.diff);
    text
}

fn request<'a>(target: &'a str, context: &'a CodingContext) -> ContextRequest<'a> {
    ContextRequest {
        target,
        read_scope: &context.read_scope,
        impact_depth: context.impact_depth,
        max_context_tokens: context.max_context_tokens,
    }
}
