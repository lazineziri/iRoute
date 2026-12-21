mod results;
mod suite;

pub use results::{Aggregate, BenchmarkComparison, BenchmarkOutcome, compare};

use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

use iroute_core::{
    Config, Effort, OutputFormat, Profile, SensitivePolicy, is_model_ref,
    report::{MAX_REPORT_BYTES, VerifiedDraft},
};
use iroute_providers::ChatRequest;
use serde_json::{Value, json};

use crate::{
    ProjectPaths,
    execution_files::{Input, digest, report_bytes},
    repository::Sources,
    routing::{self, Adapter, Route, RouteOptions},
};

use super::{
    RunError, RunRequest, draft_prompt, inference_budget, json_digest, ms, now_ms, root_name,
    state_path,
};
use results::{BenchmarkReport, Sample, Trial};
use suite::Case;

const MAX_PAIRED_TRIALS: usize = 24;
const TRIAL_SECONDS: u64 = 30;
const SOURCE_NAME: &str = "fixture.txt";

pub struct BenchmarkRequest<'a> {
    pub suite: &'a str,
    pub profiles: &'a [Profile],
    pub repetitions: u8,
    pub model: Option<&'a str>,
}

pub fn run(
    paths: &ProjectPaths,
    config: &Config,
    request: BenchmarkRequest<'_>,
    progress: impl Fn(&str),
) -> Result<BenchmarkOutcome, RunError> {
    state_path(paths)?;
    if config.execution.profile == Profile::LocalOnly
        || request.profiles.contains(&Profile::LocalOnly)
    {
        return Err(RunError::denied(
            "Strict local-only policy requires an isolated Ollama process.",
        ));
    }
    if !config.cache.enabled
        || config.cache.ttl_seconds == 0
        || matches!(config.cache.sensitive_policy, SensitivePolicy::Disabled)
    {
        return Err(RunError::denied(
            "This suite includes a warm-cache trial. Enable project report reuse to run it.",
        ));
    }
    let (cases, suite_sha256) = suite::load(paths, config, request.suite)?;
    let profiles = effective_profiles(config.execution.profile, request.profiles)?;
    let count = cases.len() * profiles.len() * usize::from(request.repetitions);
    if !(1..=5).contains(&request.repetitions) || count > MAX_PAIRED_TRIALS {
        return Err(RunError::budget(
            "Use up to five repetitions and 24 total paired trials.",
        ));
    }
    let model = request.model.unwrap_or(&config.slots.worker.model);
    let (provider, model_name) = model
        .split_once('/')
        .filter(|_| is_model_ref(model))
        .ok_or_else(|| {
            RunError::invalid(
                "benchmark_model_required",
                "Select an installed Ollama model through the worker slot or --model.",
            )
        })?;
    if !config
        .providers
        .get(provider)
        .is_some_and(|provider| provider.kind == "ollama")
    {
        return Err(RunError::denied(
            "This benchmark uses a registered loopback Ollama model.",
        ));
    }
    let adapter = routing::open_provider(paths, config, provider)?;
    let Adapter::Ollama(ollama) = &adapter else {
        return Err(RunError::denied(
            "This benchmark uses a registered loopback Ollama model.",
        ));
    };
    let revision = || {
        ollama
            .revision(model_name, Duration::from_secs(3))
            .ok()
            .flatten()
    };
    let model_revision = revision().ok_or_else(|| {
        RunError::new(
            3,
            "benchmark_revision_unavailable",
            "The installed Ollama model must report a stable revision digest.",
        )
    })?;

    let mut trial_config = config.clone();
    trial_config.providers.retain(|id, _| id == provider);
    // `auto` would let the routed trials follow the task while the direct
    // ones do not. A fixed level keeps the two requests identical, and it is
    // the level the report records.
    if trial_config.execution.effort == Effort::Auto {
        trial_config.execution.effort = Effort::Medium;
    }
    trial_config.slots.worker.model = model.into();
    trial_config.slots.worker.fallback.clear();
    trial_config.security.allowed_paths = vec![SOURCE_NAME.into()];
    trial_config.reporting.output_format = OutputFormat::Json;
    trial_config.budget.max_model_calls = 1;
    trial_config.budget.max_api_cost_usd = 0.0;
    trial_config.budget.max_wall_time_seconds =
        trial_config.budget.max_wall_time_seconds.min(TRIAL_SECONDS);
    let configuration_sha256 = json_digest(&(
        "ollama-direct-cold-warm-v1",
        super::SYSTEM,
        iroute_core::report::draft_schema(true),
        &trial_config.execution.effort,
        &trial_config.execution.reasoning,
        &trial_config.slots.worker,
        &trial_config.budget,
        &trial_config.context,
        &trial_config.cache,
        &trial_config.security,
        &trial_config.reporting,
        &trial_config.providers,
    ))?;
    let id = results::report_id(now_ms()?);
    let mut trials = Vec::with_capacity(count);
    for profile in &profiles {
        trial_config.execution.profile = *profile;
        Route::new(&trial_config, RouteOptions::default())?;
        for repetition in 1..=request.repetitions {
            for (index, case) in cases.iter().enumerate() {
                progress(&format!("Benchmark {} repetition {repetition}", case.id));
                let direct_first = (index + usize::from(repetition - 1)).is_multiple_of(2);
                trials.push(trial(case, &trial_config, repetition, direct_first)?);
            }
        }
    }
    let revision_stable = revision().as_deref() == Some(model_revision.as_str());
    results::publish(
        paths,
        BenchmarkReport {
            schema_version: 1,
            id,
            project_id: digest(root_name(paths)?.as_bytes()),
            suite_sha256,
            configuration_sha256,
            model: model.into(),
            model_revision,
            revision_stable,
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            effort: trial_config.execution.effort,
            profiles,
            repetitions: request.repetitions,
            trials,
        },
    )
}

fn effective_profiles(default: Profile, profiles: &[Profile]) -> Result<Vec<Profile>, RunError> {
    let supplied = if profiles.is_empty() {
        std::slice::from_ref(&default)
    } else {
        profiles
    };
    let mut result = Vec::new();
    for profile in supplied {
        if result.contains(profile) {
            return Err(RunError::invalid(
                "duplicate_benchmark_profile",
                "Select each benchmark profile at most once.",
            ));
        }
        result.push(*profile);
    }
    Ok(result)
}

fn trial(
    case: &Case,
    config: &Config,
    repetition: u8,
    direct_first: bool,
) -> Result<Trial, RunError> {
    let temp = tempfile::Builder::new()
        .prefix("iroute-benchmark-")
        .tempdir()
        .map_err(|_| RunError::io("Could not create a private benchmark workspace."))?;
    let root = temp
        .path()
        .canonicalize()
        .map_err(|_| RunError::io("Could not locate the benchmark workspace."))?;
    let paths = ProjectPaths::new(root.clone(), None);
    crate::init(&paths, false)
        .map_err(|_| RunError::io("Could not initialize the benchmark workspace."))?;
    fs::write(root.join(SOURCE_NAME), case.source.text.as_bytes())
        .map_err(|_| RunError::io("Could not stage the benchmark input."))?;

    let direct_call = || direct(case, &paths, config);
    let cold_run = || routed(case, &paths, config, false);
    let (direct, cold) = if direct_first {
        (direct_call(), cold_run())
    } else {
        let cold = cold_run();
        (direct_call(), cold)
    };
    let warm =
        if cold.error.is_none() && super::cache::stats(&paths, config)?.stats.active_entries == 1 {
            routed(case, &paths, config, true)
        } else {
            Sample {
                inference_calls: Some(0),
                input_tokens: Some(0),
                output_tokens: Some(0),
                error: Some("cache_seed_unavailable".into()),
                ..Sample::default()
            }
        };
    Ok(Trial {
        case_id: case.id.clone(),
        source_sha256: case.source.source.sha256.clone(),
        profile: config.execution.profile,
        repetition,
        direct_first,
        direct,
        cold,
        warm,
    })
}

fn direct(case: &Case, paths: &ProjectPaths, config: &Config) -> Sample {
    let sources = Sources {
        files: vec![Input {
            source: case.source.source.clone(),
            text: case.source.text.clone(),
            first_line: 1,
        }],
        repository: None,
    };
    let (system, prompt, format) =
        draft_prompt(&case.goal, &sources, config.reporting.redact_paths);
    let timeout = Duration::from_secs(config.budget.max_wall_time_seconds);
    let prepare = || {
        let budget = inference_budget(config, &config.budget, 1, system, &prompt, &format)?;
        let selected = Route::new(config, RouteOptions::default())?.select(
            paths,
            config,
            &budget,
            &|_| {},
            || Ok(timeout),
        )?;
        Ok::<_, RunError>((budget, selected))
    };
    let (budget, selected) = match prepare() {
        Ok(ready) => ready,
        Err(error) => {
            return Sample {
                inference_calls: Some(0),
                error: Some(error.code.into()),
                ..Sample::default()
            };
        }
    };
    let request = ChatRequest {
        model: &selected.model,
        system,
        prompt: &prompt,
        format,
        context_tokens: budget.input_tokens + selected.output_tokens,
        max_output_tokens: selected.output_tokens,
        max_report_bytes: MAX_REPORT_BYTES,
        reasoning: selected.reasoning.as_deref(),
    };
    let started = Instant::now();
    let response = match selected.adapter.chat(request, timeout) {
        Ok(reply) => reply,
        Err(error) => return failure(started, error),
    };
    let input_tokens = response.input_tokens;
    let output_tokens = response.output_tokens;
    let limit_exceeded = input_tokens
        .unwrap_or(0)
        .saturating_add(output_tokens.unwrap_or(0))
        > config.budget.max_total_tokens
        || output_tokens.is_some_and(|tokens| tokens > selected.output_tokens);
    let grade = if limit_exceeded {
        Err(RunError::budget(
            "Observed usage exceeded the direct benchmark limits.",
        ))
    } else {
        sources
            .verify_candidate(&response.content)
            .map(|draft| case.grade(&draft))
    };
    let (grade, error) = match grade {
        Ok(grade) => (Some(grade), None),
        Err(error) => (None, Some(error.code.into())),
    };
    Sample {
        elapsed_ms: Some(ms(started.elapsed())),
        inference_calls: Some(1),
        input_tokens,
        output_tokens,
        grade,
        error,
    }
}

fn routed(case: &Case, paths: &ProjectPaths, config: &Config, warm: bool) -> Sample {
    let started = Instant::now();
    let outcome = match super::run(
        paths,
        config,
        RunRequest {
            goal: &case.goal,
            input: Some(Path::new(SOURCE_NAME)),
            output: None,
            budget_usd: None,
            route: RouteOptions::default(),
            source_summary: false,
            verify_with: None,
            reuse: true,
            chatgpt_preview: None,
            auto_route: false,
        },
        |_| {},
    ) {
        Ok(run) => run,
        Err(error) => return failure(started, error),
    };
    let grade = verify_artifact(&outcome, case);
    let resolved = format!(
        "{}/{}",
        outcome.result.executor.provider, outcome.result.executor.model
    );
    let worker = &config.slots.worker.model;
    let error =
        if (warm && outcome.result.cache.is_none()) || (!warm && outcome.result.cache.is_some()) {
            Some(if warm {
                "cache_miss".into()
            } else {
                "unexpected_cache_hit".into()
            })
        } else if resolved != *worker && resolved != format!("{worker}:latest") {
            Some("benchmark_model_changed".into())
        } else if grade.is_none() {
            Some("invalid_benchmark_artifact".into())
        } else {
            None
        };
    Sample {
        elapsed_ms: Some(ms(started.elapsed())),
        inference_calls: Some(outcome.result.attempts),
        input_tokens: outcome.result.usage.input_tokens,
        output_tokens: outcome.result.usage.output_tokens,
        grade,
        error,
    }
}

fn verify_artifact(outcome: &super::RunOutcome, case: &Case) -> Option<suite::Grade> {
    let bytes = report_bytes(&outcome.artifact_path).ok().flatten()?;
    if digest(&bytes) != outcome.artifact_sha256 || !outcome.result.verification.passed {
        return None;
    }
    let report: Value = serde_json::from_slice(&bytes).ok()?;
    if report["source"]["sha256"] != case.source.source.sha256 {
        return None;
    }
    let draft = json!({ "summary": report["summary"], "points": report["points"], "evidence": report["evidence"] }).to_string();
    VerifiedDraft::check(&draft, Some(&case.source.text))
        .ok()
        .map(|draft| case.grade(&draft))
}

fn failure(started: Instant, error: RunError) -> Sample {
    Sample {
        elapsed_ms: Some(ms(started.elapsed())),
        error: Some(error.code.into()),
        ..Sample::default()
    }
}
