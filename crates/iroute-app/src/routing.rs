use std::{collections::BTreeSet, time::Duration};

use iroute_core::{
    Approval, Config, Effort, ModelPolicy, Position, Profile, Provider, is_model_ref,
};
use iroute_providers::{
    ANTHROPIC_ENDPOINT, Anthropic, Capabilities, CatalogEntry, ChatRequest, ModelReply,
    OPENAI_ENDPOINT, Ollama, OpenAi, ProviderError,
};
use serde::Serialize;

use crate::{
    ProjectPaths, configuration::user_providers, credentials, execution::RunError,
    isolated_model::IsolatedOllama, sandbox::valid_image_id,
};

const INSPECTION_TIMEOUT: Duration = Duration::from_secs(5);
pub const OLLAMA_ENDPOINT: &str = "http://127.0.0.1:11434";

pub enum Adapter {
    Ollama(Ollama),
    IsolatedOllama(IsolatedOllama),
    OpenAi(OpenAi),
    Anthropic(Anthropic),
}

impl Adapter {
    fn api_policy(&self, paths: &ProjectPaths, id: &str) -> Result<Option<Provider>, RunError> {
        match self {
            Self::Ollama(_) | Self::IsolatedOllama(_) => Ok(None),
            Self::OpenAi(_) => trusted_api(paths, id, "openai-api").map(Some),
            Self::Anthropic(_) => trusted_api(paths, id, "anthropic-api").map(Some),
        }
    }

    pub fn list(&self, timeout: Duration) -> Result<Vec<String>, RunError> {
        let models = match self {
            Self::Ollama(adapter) => adapter.list(timeout)?,
            Self::IsolatedOllama(adapter) => adapter.list(timeout)?,
            Self::OpenAi(adapter) => adapter.list(timeout)?,
            Self::Anthropic(adapter) => adapter.list(timeout)?,
        };
        Ok(models)
    }

    /// The provider's models with their size where it is known. Only local
    /// providers report one.
    pub(crate) fn catalog(&self, timeout: Duration) -> Result<Vec<CatalogEntry>, RunError> {
        let sized = match self {
            Self::Ollama(adapter) => adapter.catalog(timeout)?,
            Self::IsolatedOllama(adapter) => adapter.catalog(timeout)?,
            Self::OpenAi(_) | Self::Anthropic(_) => self
                .list(timeout)?
                .into_iter()
                .map(|name| CatalogEntry { name, size: None })
                .collect(),
        };
        Ok(sized)
    }

    fn model(&self, name: &str, timeout: Duration) -> Result<Capabilities, RunError> {
        match self {
            Self::Ollama(adapter) => Ok(adapter.model(name, timeout)?),
            Self::IsolatedOllama(adapter) => adapter.model(name, timeout),
            Self::OpenAi(adapter) => api_capabilities(adapter.check_model(name, timeout)),
            Self::Anthropic(adapter) => Ok(adapter.model(name, timeout)?),
        }
    }

    pub(crate) fn chat(
        &self,
        request: ChatRequest<'_>,
        timeout: Duration,
    ) -> Result<ModelReply, RunError> {
        match self {
            Self::Ollama(adapter) => Ok(adapter.chat(request, timeout)?),
            Self::IsolatedOllama(adapter) => adapter.chat(request, timeout),
            Self::OpenAi(adapter) => Ok(adapter.chat(request, timeout)?),
            Self::Anthropic(adapter) => Ok(adapter.chat(request, timeout)?),
        }
    }
}

fn api_capabilities(result: Result<(), ProviderError>) -> Result<Capabilities, RunError> {
    result?;
    Ok(Capabilities {
        source: "unknown",
        ..Capabilities::default()
    })
}

fn canonical_api(kind: &str) -> Option<&'static str> {
    match kind {
        "openai-api" => Some(OPENAI_ENDPOINT),
        "anthropic-api" => Some(ANTHROPIC_ENDPOINT),
        _ => None,
    }
}

pub fn is_api_provider(kind: &str) -> bool {
    canonical_api(kind).is_some()
}

pub fn validate_provider(provider: &Provider) -> Result<(), RunError> {
    if provider.kind != "ollama-isolated" && provider.image.is_some() {
        return Err(RunError::invalid(
            "invalid_provider",
            "Only isolated Ollama accepts a Docker image.",
        ));
    }
    match provider.kind.as_str() {
        "ollama" => {
            if provider.auth_ref.is_some() {
                return Err(unavailable(
                    "Ollama uses an unauthenticated loopback endpoint.",
                ));
            }
            Ollama::validate_endpoint(provider.endpoint.as_deref().unwrap_or(OLLAMA_ENDPOINT))?;
            Ok(())
        }
        "ollama-isolated" => {
            if provider.endpoint.is_some()
                || provider.auth_ref.is_some()
                || !provider.image.as_deref().is_some_and(valid_image_id)
            {
                return Err(RunError::invalid(
                    "invalid_provider",
                    "Isolated Ollama needs a full local sha256 image ID and uses no endpoint or API key.",
                ));
            }
            Ok(())
        }
        kind => match canonical_api(kind) {
            Some(official) => {
                if provider.endpoint.as_deref().is_none_or(|endpoint| {
                    endpoint
                        .strip_prefix(official)
                        .is_some_and(|path| matches!(path, "" | "/" | "/v1" | "/v1/"))
                }) {
                    Ok(())
                } else {
                    Err(RunError::denied(
                        "Provider credentials can only be used with the official API endpoint.",
                    ))
                }
            }
            None => Err(unavailable(
                "This provider adapter is not enabled in this build.",
            )),
        },
    }
}

pub fn open_provider(paths: &ProjectPaths, config: &Config, id: &str) -> Result<Adapter, RunError> {
    let provider = config
        .providers
        .get(id)
        .ok_or_else(|| unavailable("The provider is not configured."))?;
    validate_provider(provider)?;
    if config.execution.profile == Profile::LocalOnly && provider.kind != "ollama-isolated" {
        return Err(strict_model_required());
    }
    match provider.kind.as_str() {
        "ollama" => Ok(Adapter::Ollama(Ollama::new(
            provider.endpoint.as_deref().unwrap_or(OLLAMA_ENDPOINT),
        )?)),
        "ollama-isolated" => {
            let trusted = user_providers(paths)
                .map_err(|_| RunError::invalid("invalid_config", "Could not load the user provider configuration."))?
                .remove(id)
                .filter(|entry| entry.kind == "ollama-isolated" && entry.image == provider.image)
                .ok_or_else(|| RunError::denied("Pin the isolated model image in user configuration before using it in a project."))?;
            validate_provider(&trusted)?;
            let image = trusted.image.ok_or_else(strict_model_required)?;
            Ok(Adapter::IsolatedOllama(IsolatedOllama::new(image)))
        }
        kind if is_api_provider(kind) => {
            let trusted = trusted_api(paths, id, kind)?;
            let key = credentials::get(
                trusted
                    .auth_ref
                    .as_ref()
                    .map_or(id, |reference| reference.identifier()),
            )?;
            match kind {
                "openai-api" => Ok(Adapter::OpenAi(OpenAi::new(&key)?)),
                _ => Ok(Adapter::Anthropic(Anthropic::new(&key)?)),
            }
        }
        _ => Err(unavailable(
            "This provider adapter is not enabled in this build.",
        )),
    }
}

fn strict_model_required() -> RunError {
    RunError::denied("Strict local-only inference requires a user-pinned isolated Ollama runtime.")
}

fn trusted_api(paths: &ProjectPaths, id: &str, kind: &str) -> Result<Provider, RunError> {
    let provider = user_providers(paths)
        .map_err(|_| {
            RunError::invalid(
                "invalid_config",
                "Could not load the user provider configuration.",
            )
        })?
        .remove(id)
        .filter(|provider| is_api_provider(kind) && provider.kind == kind)
        .ok_or_else(|| {
            RunError::denied(
                "Register the API provider in user configuration before using it in a project.",
            )
        })?;
    validate_provider(&provider)?;
    Ok(provider)
}

pub fn credential_id(paths: &ProjectPaths, config: &Config, id: &str) -> Result<String, RunError> {
    let kind = match config.providers.get(id) {
        Some(provider) => provider.kind.as_str(),
        None if matches!(id, "openai" | "anthropic") => return Ok(id.to_owned()),
        None => {
            return Err(RunError::denied(
                "Register the API provider in user configuration before using it in a project.",
            ));
        }
    };
    let provider = trusted_api(paths, id, kind)?;
    Ok(provider
        .auth_ref
        .as_ref()
        .map_or(id, |reference| reference.identifier())
        .to_owned())
}

#[derive(Serialize)]
pub struct ModelInfo {
    pub id: String,
    pub provider: String,
    pub capabilities: Capabilities,
    pub policy: Option<ModelPolicy>,
}

pub fn show_model(
    paths: &ProjectPaths,
    config: &Config,
    reference: &str,
) -> Result<ModelInfo, RunError> {
    let (id, model) = qualified(reference)?;
    let adapter = open_provider(paths, config, id)?;
    describe(paths, id, model, &adapter, INSPECTION_TIMEOUT)
}

pub fn discovered_models(
    paths: &ProjectPaths,
    config: &Config,
    provider: &str,
    capability: Option<&str>,
) -> Result<Vec<ModelInfo>, RunError> {
    let adapter = open_provider(paths, config, provider)?;
    let trusted = adapter.api_policy(paths, provider)?;
    let mut models = Vec::new();
    let names: BTreeSet<_> = adapter.list(INSPECTION_TIMEOUT)?.into_iter().collect();
    for model in names {
        let reference = format!("{provider}/{model}");
        if !is_model_ref(&reference) {
            continue;
        }
        let policy = trusted
            .as_ref()
            .and_then(|provider| provider.models.iter().find(|policy| policy.id == model))
            .cloned();
        let capabilities = if let Some(policy) = &policy {
            declared(policy)
        } else if capability.is_some()
            && matches!(adapter, Adapter::Ollama(_) | Adapter::IsolatedOllama(_))
        {
            adapter.model(&model, INSPECTION_TIMEOUT)?
        } else {
            Capabilities {
                source: "unknown",
                ..Capabilities::default()
            }
        };
        if capability.is_none_or(|feature| capabilities.features.iter().any(|name| name == feature))
        {
            models.push(ModelInfo {
                id: reference,
                provider: provider.to_owned(),
                capabilities,
                policy,
            });
        }
    }
    Ok(models)
}

pub fn provider_model_count(
    paths: &ProjectPaths,
    config: &Config,
    provider: &str,
) -> Result<usize, RunError> {
    Ok(open_provider(paths, config, provider)?
        .list(INSPECTION_TIMEOUT)?
        .len())
}

fn declared(policy: &ModelPolicy) -> Capabilities {
    Capabilities {
        features: if policy.structured_output {
            vec!["completion".into(), "structured_output".into()]
        } else {
            vec![]
        },
        context_tokens: Some(policy.context_tokens),
        source: "declared",
    }
}

fn describe(
    paths: &ProjectPaths,
    provider: &str,
    model: &str,
    adapter: &Adapter,
    timeout: Duration,
) -> Result<ModelInfo, RunError> {
    let mut capabilities = adapter.model(model, timeout)?;
    let policy = adapter.api_policy(paths, provider)?.and_then(|provider| {
        provider
            .models
            .into_iter()
            .find(|policy| policy.id == model)
    });
    if let Some(policy) = &policy {
        capabilities = declared(policy);
    }
    Ok(ModelInfo {
        id: format!("{provider}/{model}"),
        provider: provider.to_owned(),
        capabilities,
        policy,
    })
}

#[derive(Clone, Copy, Default)]
pub struct RouteOptions {
    pub position: Position,
    pub allow_remote: bool,
    pub approval: Option<Approval>,
}

pub(crate) struct ReadyRoute {
    pub adapter: Adapter,
    pub provider: String,
    pub model: String,
    pub reasoning: Option<String>,
    pub policy: Option<ModelPolicy>,
    pub output_tokens: u64,
    pub rationale: &'static str,
    pub skipped: usize,
}

pub(crate) struct Route<'a> {
    pub profile: Profile,
    pub position: Position,
    pub references: Vec<String>,
    pub automatic: bool,
    pub reasoning: &'a str,
    pub remote_allowed: bool,
    /// A model to try only after every other candidate. A second-slot check
    /// sets this to the model that wrote the draft, so that a different model
    /// checks it whenever one is available.
    pub avoid: Option<String>,
}

/// A model an `auto` slot may choose, with what is known of its strength.
pub(crate) struct Candidate {
    pub reference: String,
    pub local: bool,
    pub price: f64,
    pub context: u64,
    pub size: u64,
}

/// Orders the candidates for one slot: the slot's pick first, then the rest,
/// nearest in strength first.
///
/// Strength runs from API models (by price, then context) to local models (by
/// size, then context). `architect` and `executor` take the strongest;
/// `worker` and `scout` stay on a local model whenever there is one, so that
/// simple work does not leave the machine or cost money.
pub(crate) fn rank(
    mut candidates: Vec<Candidate>,
    position: Position,
    profile: Profile,
) -> Vec<String> {
    candidates.sort_by(|left, right| {
        left.local
            .cmp(&right.local)
            .then(right.price.total_cmp(&left.price))
            .then(right.size.cmp(&left.size))
            .then(right.context.cmp(&left.context))
            .then_with(|| left.reference.cmp(&right.reference))
    });
    let count = candidates.len();
    if count == 0 {
        return Vec::new();
    }
    let locals: Vec<usize> = (0..count)
        .filter(|&index| candidates[index].local)
        .collect();
    let strongest_local = locals.first().copied();
    let middle_local = locals.get(locals.len() / 2).copied();
    let weakest_local = locals.last().copied();
    let pick = match (position, profile) {
        (Position::Scout, _) | (Position::Worker, Profile::Economy) => {
            weakest_local.unwrap_or(count - 1)
        }
        (Position::Worker, Profile::Performance) => 0,
        (Position::Worker, _) => middle_local.unwrap_or(count / 2),
        (Position::Architect | Position::Executor, Profile::Economy) => {
            strongest_local.unwrap_or(count / 2)
        }
        (Position::Architect | Position::Executor, _) => 0,
    };
    let mut order: Vec<usize> = (0..count).collect();
    order.sort_by_key(|&index| (index.abs_diff(pick), index));
    order
        .into_iter()
        .map(|index| candidates[index].reference.clone())
        .collect()
}

/// Whether two model names, with or without their provider, mean the same
/// model. Ollama reads a name without a tag as its `latest` tag, so a slot
/// bound to `big` and a listing of `big:latest` are one model.
pub fn same_model(left: &str, right: &str) -> bool {
    fn tagged(model: &str) -> String {
        let name = model.rsplit('/').next().unwrap_or(model);
        if name.contains(':') {
            model.to_owned()
        } else {
            format!("{model}:latest")
        }
    }
    tagged(left) == tagged(right)
}

/// The order in which a slot's models are tried: discovered ones, then the
/// slot's own bindings, with an avoided model moved to the end.
fn candidates(discovered: Vec<String>, pinned: &[String], avoid: Option<&str>) -> Vec<String> {
    let mut references: Vec<String> = discovered
        .into_iter()
        .filter(|reference| !pinned.contains(reference))
        .collect();
    references.extend(pinned.iter().cloned());
    if let Some(index) =
        avoid.and_then(|avoid| references.iter().position(|item| same_model(item, avoid)))
    {
        let avoided = references.remove(index);
        references.push(avoided);
    }
    references
}

impl<'a> Route<'a> {
    pub(crate) fn new(config: &'a Config, options: RouteOptions) -> Result<Self, RunError> {
        if config.execution.profile == Profile::LocalOnly
            && !config
                .providers
                .values()
                .any(|provider| provider.kind == "ollama-isolated")
        {
            return Err(strict_model_required());
        }
        if !config.providers.values().any(|provider| {
            matches!(provider.kind.as_str(), "ollama" | "ollama-isolated")
                || is_api_provider(&provider.kind)
        }) {
            return Err(unavailable(
                "Configure an Ollama, OpenAI, or Anthropic provider before running a task. Run 'iroute setup' to add one.",
            ));
        }
        let slot = options.position.slot(&config.slots);
        let manual = config.execution.profile == Profile::Manual;
        if manual && slot.model == "auto" {
            return Err(invalid_model(
                "Manual routing requires an explicit model in the selected slot.",
            ));
        }
        let mut references = Vec::new();
        if slot.model != "auto" {
            references.push(slot.model.clone());
        }
        if !manual {
            for fallback in &slot.fallback {
                if !references.contains(fallback) {
                    references.push(fallback.clone());
                }
            }
        }
        let reasoning = if !config.execution.reasoning.is_auto() {
            config.execution.reasoning.name()
        } else {
            slot.reasoning
                .as_ref()
                .map_or("auto", |reasoning| reasoning.name())
        };
        let remote_allowed = options.allow_remote
            && config.execution.profile != Profile::LocalOnly
            && config.security.approval != Approval::Never
            && options.approval != Some(Approval::Never);
        let route = Self {
            profile: config.execution.profile,
            position: options.position,
            references,
            automatic: slot.model == "auto",
            reasoning,
            remote_allowed,
            avoid: None,
        };
        if let [reference] = route.references.as_slice()
            && !route.automatic
        {
            let (id, _) = qualified(reference)?;
            let provider = config
                .providers
                .get(id)
                .ok_or_else(|| unavailable("The slot refers to an unregistered provider."))?;
            route.validate_candidate(provider)?;
        }
        Ok(route)
    }

    fn validate_candidate(&self, provider: &Provider) -> Result<(), RunError> {
        if self.profile == Profile::LocalOnly && provider.kind != "ollama-isolated" {
            return Err(strict_model_required());
        }
        validate_provider(provider)?;
        match provider.kind.as_str() {
            "ollama" | "ollama-isolated" if self.reasoning != "auto" => {
                Err(unsupported_reasoning())
            }
            kind if is_api_provider(kind) && !self.remote_allowed => Err(RunError::denied(
                "Remote inference requires --allow-remote and an approval policy that permits it.",
            )),
            _ => Ok(()),
        }
    }

    pub(crate) fn select(
        &self,
        paths: &ProjectPaths,
        config: &Config,
        budget: &RouteBudget,
        progress: &impl Fn(&str),
        remaining: impl Fn() -> Result<Duration, RunError>,
    ) -> Result<ReadyRoute, RunError> {
        let discovered = if self.automatic {
            self.discover(paths, config, budget, &remaining)?
        } else {
            Vec::new()
        };
        let references = candidates(discovered, &self.references, self.avoid.as_deref());
        let mut last = invalid_model("No eligible model was found for the selected slot.");
        for (index, reference) in references.iter().enumerate() {
            progress("Checking configured model");
            match self.check(paths, config, reference, budget, &remaining) {
                Ok(mut selected) => {
                    selected.skipped = index;
                    selected.rationale = if index > 0 {
                        "eligible_fallback"
                    } else if self.automatic {
                        "role_rank"
                    } else {
                        "slot_binding"
                    };
                    return Ok(selected);
                }
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    fn discover(
        &self,
        paths: &ProjectPaths,
        config: &Config,
        budget: &RouteBudget,
        remaining: &impl Fn() -> Result<Duration, RunError>,
    ) -> Result<Vec<String>, RunError> {
        let mut found = Vec::new();
        for (id, provider) in &config.providers {
            if self.validate_candidate(provider).is_err()
                || (is_api_provider(&provider.kind)
                    && (budget.usd == 0.0 || budget.contains_secret))
            {
                continue;
            }
            let Ok(adapter) = open_provider(paths, config, id) else {
                continue;
            };
            let Ok(models) = adapter.catalog(remaining()?.min(INSPECTION_TIMEOUT)) else {
                continue;
            };
            let policies = adapter.api_policy(paths, id)?;
            for model in models {
                let reference = format!("{id}/{}", model.name);
                if !is_model_ref(&reference) {
                    continue;
                }
                if let Some(policies) = &policies {
                    if let Some(policy) = policies
                        .models
                        .iter()
                        .find(|policy| policy.id == model.name && policy.structured_output)
                    {
                        found.push(Candidate {
                            reference,
                            local: false,
                            price: policy.estimated_cost(budget.input_tokens, budget.output_tokens),
                            context: policy.context_tokens,
                            size: 0,
                        });
                    }
                } else {
                    found.push(Candidate {
                        reference,
                        local: true,
                        price: 0.0,
                        context: 0,
                        size: model.size.unwrap_or(0),
                    });
                }
            }
        }
        Ok(rank(found, self.position, self.profile))
    }

    fn check(
        &self,
        paths: &ProjectPaths,
        config: &Config,
        reference: &str,
        budget: &RouteBudget,
        remaining: &impl Fn() -> Result<Duration, RunError>,
    ) -> Result<ReadyRoute, RunError> {
        let (id, model) = qualified(reference)?;
        let provider = config
            .providers
            .get(id)
            .ok_or_else(|| unavailable("The slot refers to an unregistered provider."))?;
        self.validate_candidate(provider)?;
        let mut policy = None;
        if is_api_provider(&provider.kind) {
            if budget.contains_secret {
                return Err(RunError::denied(
                    "The task appears to contain credentials and cannot be sent to a remote provider.",
                ));
            }
            if budget.usd == 0.0 {
                return Err(RunError::budget("The API spending ceiling is zero."));
            }
            let trusted = trusted_api(paths, id, &provider.kind)?;
            policy = trusted
                .models
                .into_iter()
                .find(|item| item.id == model && item.structured_output);
            let declared = policy.as_ref().ok_or_else(|| invalid_model("The API model needs structured-output capabilities and rates in user configuration."))?;
            if provider.kind == "anthropic-api"
                && !matches!(
                    self.reasoning,
                    "auto" | "low" | "medium" | "high" | "xhigh" | "max"
                )
            {
                return Err(unsupported_reasoning());
            }
            if self.reasoning != "auto"
                && !declared
                    .reasoning
                    .iter()
                    .any(|value| value.name() == self.reasoning)
            {
                return Err(unsupported_reasoning());
            }
            if declared.estimated_cost(budget.input_tokens, budget.output_tokens) > budget.usd {
                return Err(RunError::budget(
                    "The estimated API request would exceed the spending ceiling.",
                ));
            }
        }
        let adapter = open_provider(paths, config, id)?;
        let capabilities = adapter.model(model, remaining()?.min(INSPECTION_TIMEOUT))?;
        if matches!(adapter, Adapter::Anthropic(_))
            && capabilities.source == "discovered"
            && !capabilities
                .features
                .iter()
                .any(|feature| feature == "structured_output")
        {
            return Err(invalid_model(
                "The Anthropic model does not support structured output.",
            ));
        }
        if matches!(adapter, Adapter::Ollama(_) | Adapter::IsolatedOllama(_))
            && capabilities.source == "discovered"
            && !capabilities
                .features
                .iter()
                .any(|feature| feature == "completion")
        {
            return Err(invalid_model("The model does not support text completion."));
        }
        let declared_context = policy.as_ref().map(|metadata| metadata.context_tokens);
        let observed_context = capabilities.context_tokens;
        let context = declared_context
            .zip(observed_context)
            .map(|(declared, observed)| declared.min(observed))
            .or(declared_context)
            .or(observed_context);
        let output_tokens = context.map_or(budget.output_tokens, |context| {
            budget
                .output_tokens
                .min(context.saturating_sub(budget.input_tokens))
        });
        if output_tokens < 64 {
            return Err(RunError::budget(
                "The model context window is too small for this task.",
            ));
        }
        Ok(ReadyRoute {
            adapter,
            provider: id.to_owned(),
            model: model.to_owned(),
            reasoning: (self.reasoning != "auto").then(|| self.reasoning.to_owned()),
            policy,
            output_tokens,
            rationale: "slot_binding",
            skipped: 0,
        })
    }
}

pub(crate) struct RouteBudget {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub usd: f64,
    pub contains_secret: bool,
}

pub fn effort_output_limit(effort: Effort) -> u64 {
    match effort {
        Effort::Low => 512,
        Effort::Auto | Effort::Medium => 1024,
        Effort::High => 1536,
        Effort::Max => 2048,
    }
}

pub fn test_position(
    paths: &ProjectPaths,
    config: &Config,
    options: RouteOptions,
) -> Result<String, RunError> {
    let budget = RouteBudget {
        input_tokens: 256,
        output_tokens: 64.min(config.budget.max_total_tokens.saturating_sub(256)),
        usd: config.budget.max_api_cost_usd,
        contains_secret: false,
    };
    let start = std::time::Instant::now();
    let timeout =
        Duration::from_secs(config.budget.max_wall_time_seconds).min(Duration::from_secs(15));
    let route = Route::new(config, options)?.select(paths, config, &budget, &|_| {}, || {
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            Err(RunError::budget("The model check reached its deadline."))
        } else {
            Ok(remaining)
        }
    })?;
    Ok(format!("{}/{}", route.provider, route.model))
}

pub(crate) fn qualified(reference: &str) -> Result<(&str, &str), RunError> {
    if !is_model_ref(reference) {
        return Err(invalid_model("Use a provider-qualified model ID."));
    }
    reference
        .split_once('/')
        .ok_or_else(|| invalid_model("Use a provider-qualified model ID."))
}

fn invalid_model(message: &'static str) -> RunError {
    RunError::new(3, "invalid_model", message)
}

fn unsupported_reasoning() -> RunError {
    RunError::invalid(
        "unsupported_reasoning",
        "The selected model does not support the requested reasoning setting.",
    )
}

fn unavailable(message: &'static str) -> RunError {
    RunError::new(3, "provider_unavailable", message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Position::{Architect, Executor, Scout, Worker};
    use Profile::{Balanced, Economy, Performance};

    fn local(reference: &str, size: u64) -> Candidate {
        Candidate {
            reference: reference.into(),
            local: true,
            price: 0.0,
            context: 0,
            size,
        }
    }

    fn api(reference: &str, price: f64, context: u64) -> Candidate {
        Candidate {
            reference: reference.into(),
            local: false,
            price,
            context,
            size: 0,
        }
    }

    #[test]
    fn local_models_are_ranked_by_size_for_each_role() {
        let locals = || {
            vec![
                local("l/tiny", 1),
                local("l/big", 30),
                local("l/small", 3),
                local("l/mid", 14),
            ]
        };
        assert_eq!(
            rank(locals(), Architect, Balanced),
            ["l/big", "l/mid", "l/small", "l/tiny"]
        );
        assert_eq!(rank(locals(), Executor, Balanced)[0], "l/big");
        assert_eq!(
            rank(locals(), Worker, Balanced),
            ["l/small", "l/mid", "l/tiny", "l/big"]
        );
        assert_eq!(rank(locals(), Scout, Balanced)[0], "l/tiny");
        assert_eq!(rank(locals(), Worker, Performance)[0], "l/big");
        assert_eq!(rank(locals(), Worker, Economy)[0], "l/tiny");
        assert_eq!(rank(locals(), Architect, Economy)[0], "l/big");
    }

    #[test]
    fn simple_work_stays_local_when_local_and_api_models_mix() {
        let mixed = || {
            vec![
                local("l/small", 3),
                api("a/cheap", 0.5, 100_000),
                local("l/big", 30),
                api("a/best", 9.0, 200_000),
            ]
        };
        assert_eq!(rank(mixed(), Architect, Balanced)[0], "a/best");
        assert_eq!(rank(mixed(), Worker, Balanced)[0], "l/small");
        assert_eq!(rank(mixed(), Scout, Balanced)[0], "l/small");
        assert_eq!(rank(mixed(), Architect, Economy)[0], "l/big");
        assert_eq!(rank(mixed(), Worker, Performance)[0], "a/best");
    }

    #[test]
    fn api_only_models_are_ranked_by_price() {
        let apis = || vec![api("a/2", 2.0, 0), api("a/3", 1.0, 0), api("a/1", 3.0, 0)];
        assert_eq!(rank(apis(), Worker, Balanced)[0], "a/2");
        assert_eq!(rank(apis(), Scout, Balanced)[0], "a/3");
        assert_eq!(rank(apis(), Architect, Economy)[0], "a/2");
        assert_eq!(rank(apis(), Architect, Balanced), ["a/1", "a/2", "a/3"]);
    }

    #[test]
    fn ties_break_by_name_and_small_sets_work() {
        assert_eq!(
            rank(vec![local("l/b", 0), local("l/a", 0)], Architect, Balanced),
            ["l/a", "l/b"]
        );
        assert_eq!(rank(vec![local("l/only", 5)], Worker, Balanced), ["l/only"]);
        assert!(rank(vec![], Worker, Balanced).is_empty());
    }

    #[test]
    fn a_name_without_a_tag_is_the_latest_tag_of_that_model() {
        assert!(same_model("big", "big:latest"));
        assert!(same_model("ollama/big:latest", "ollama/big"));
        assert!(same_model("big:q4", "big:q4"));
        assert!(!same_model("big:q4", "big:latest"));
        assert!(!same_model("big", "bigger"));
        assert!(!same_model("ollama/big", "review/big"));
        // The draft's slot was bound without a tag; the provider lists the tag.
        assert_eq!(
            candidates(
                vec![
                    "ollama/big:latest".to_owned(),
                    "ollama/mid:latest".to_owned()
                ],
                &[],
                Some("ollama/big")
            ),
            ["ollama/mid:latest", "ollama/big:latest"]
        );
    }

    #[test]
    fn an_avoided_model_is_tried_last() {
        let pinned = ["p/x".to_owned()];
        let refs = |avoid| {
            candidates(
                vec!["a/1".to_owned(), "a/2".to_owned(), "p/x".to_owned()],
                &pinned,
                avoid,
            )
        };
        assert_eq!(refs(None), ["a/1", "a/2", "p/x"]);
        assert_eq!(refs(Some("a/1")), ["a/2", "p/x", "a/1"]);
        assert_eq!(refs(Some("p/x")), ["a/1", "a/2", "p/x"]);
        assert_eq!(refs(Some("z/none")), ["a/1", "a/2", "p/x"]);
        assert_eq!(
            candidates(vec!["a/1".to_owned()], &[], Some("a/1")),
            ["a/1"]
        );
    }
}
