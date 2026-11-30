use iroute_core::Config;
use iroute_storage::{ChatGptPreview, Store};

use crate::routing::RouteOptions;

use super::{InferenceResult, InferenceStage, ReportRun, RunError};

pub(super) fn authorize(config: &Config, options: RouteOptions) -> Result<(), RunError> {
    use iroute_core::{Approval, Profile};

    if !options.allow_remote
        || options.approval == Some(Approval::Never)
        || config.security.approval == Approval::Never
        || config.execution.profile == Profile::LocalOnly
    {
        return Err(RunError::denied(
            "ChatGPT preview requires --allow-remote and an effective policy that permits remote inference.",
        ));
    }
    if !config.execution.reasoning.is_auto() {
        return Err(RunError::invalid(
            "unsupported_chatgpt_reasoning",
            "ChatGPT preview uses the selected model’s default reasoning setting.",
        ));
    }
    if !cfg!(target_os = "macos") {
        return Err(unavailable());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(super) fn dispatch(
    run: &ReportRun<'_>,
    store: &mut Store,
    preview: &ChatGptPreview,
    stage: InferenceStage<'_>,
    progress: &impl Fn(&str),
) -> Result<InferenceResult, RunError> {
    use iroute_core::report::{MAX_REPORT_BYTES, ModelExecutor, Usage};
    use iroute_providers::ChatRequest;
    use serde_json::json;

    use super::{cache, inference_budget, json_digest, recovery};

    authorize(run.config, stage.options)?;
    let budget = inference_budget(
        run.config,
        &run.budget,
        1,
        stage.system,
        &stage.prompt,
        &stage.format,
    )?;
    if budget.contains_secret {
        return Err(RunError::denied(
            "The task appears to contain credentials and cannot be sent to ChatGPT.",
        ));
    }
    progress("Checking the ChatGPT subscription connection");
    let connected = crate::chatgpt::connect(&preview.account, run.time_remaining()?)?;
    let model = connected.model(preview.model.as_deref())?;
    recovery::load_source(run.paths, run.config, &run.plan)?;
    let mut executor = ModelExecutor {
        kind: "model".into(),
        slot: stage.options.position.name().into(),
        provider: "chatgpt".into(),
        model,
    };
    let request = ChatRequest {
        model: &executor.model,
        system: stage.system,
        prompt: &stage.prompt,
        format: stage.format,
        context_tokens: budget.input_tokens.saturating_add(budget.output_tokens),
        max_output_tokens: budget.output_tokens,
        max_report_bytes: MAX_REPORT_BYTES,
        reasoning: None,
    };
    let action = json_digest(&(
        "chatgpt-preview-v1",
        preview,
        &executor,
        request.system,
        request.prompt,
        &request.format,
        budget.input_tokens,
        budget.output_tokens,
    ))?;
    let trace = json!({
        "reason": "chatgpt_subscription_preview",
        "estimated_input_tokens": budget.input_tokens,
        "local_output_token_allowance": budget.output_tokens,
        "server_output_cap": false,
        "session_refreshed": connected.refreshed,
    });
    run.time_remaining()?;
    store.start_model(&run.run_id, &executor, &action, &trace)?;
    progress("Generating a report with your ChatGPT subscription");
    let reply = connected.report(request)?;
    if let Some(model) = reply.actual_model {
        if !iroute_core::is_model_ref(&format!("chatgpt/{model}")) {
            return Err(RunError::incomplete(
                "ChatGPT reported an invalid model identity.",
            ));
        }
        executor.model = model;
    }
    let usage = Usage::subscription(reply.input_tokens, reply.output_tokens);
    store.record_model_usage(&run.run_id, &executor, &usage, false)?;
    let (Some(input), Some(output)) = (reply.input_tokens, reply.output_tokens) else {
        return Err(RunError::incomplete(
            "ChatGPT did not report enough usage to verify the run budget.",
        ));
    };
    if output > budget.output_tokens || input.saturating_add(output) > run.budget.max_total_tokens {
        return Err(RunError::budget(
            "Observed ChatGPT usage exceeded the preview’s local token allowance.",
        ));
    }
    Ok(InferenceResult {
        content: reply.content,
        executor,
        usage,
        cache: cache::UsageRecord::Fresh(None),
    })
}

#[cfg(not(target_os = "macos"))]
pub(super) fn dispatch(
    _: &ReportRun<'_>,
    _: &mut Store,
    _: &ChatGptPreview,
    _: InferenceStage<'_>,
    _: &impl Fn(&str),
) -> Result<InferenceResult, RunError> {
    Err(unavailable())
}

fn unavailable() -> RunError {
    RunError::new(
        8,
        "feature_disabled",
        "ChatGPT subscription preview is available in the macOS build.",
    )
}
