use std::io::{self, IsTerminal};

use iroute_app::{
    ProjectPaths, SettingsScope, credentials,
    execution::{self, RunRequest},
    routing::{self, RouteOptions},
    settings,
};
use iroute_core::{Approval as ApprovalPolicy, Config, Position as Slot, Profile, is_model_ref};
use serde_json::{Value, json};

use crate::{
    Failure, Response, chatgpt_auth,
    grammar::{
        Approval, Auth, EffortCommand, Models, Position, Profiles, Providers, ResetPosition,
        SharedScope, Slots, Tools,
    },
    json_value, report_response,
};

impl From<SharedScope> for SettingsScope {
    fn from(scope: SharedScope) -> Self {
        match scope {
            SharedScope::User => Self::User,
            SharedScope::Project => Self::Project,
        }
    }
}

impl From<Position> for Slot {
    fn from(position: Position) -> Self {
        match position {
            Position::Architect => Self::Architect,
            Position::Executor => Self::Executor,
            Position::Worker => Self::Worker,
            Position::Scout => Self::Scout,
        }
    }
}

impl From<Approval> for ApprovalPolicy {
    fn from(approval: Approval) -> Self {
        match approval {
            Approval::OnRequest => Self::OnRequest,
            Approval::Never => Self::Never,
            Approval::Always => Self::Always,
        }
    }
}

pub fn auth(
    command: Auth,
    paths: &ProjectPaths,
    config: &Config,
    non_interactive: bool,
) -> Result<Response, Failure> {
    match command {
        Auth::List
        | Auth::Status {
            provider: None,
            account: None,
        } => {
            let mut statuses = Vec::new();
            for (id, provider) in &config.providers {
                if routing::is_api_provider(&provider.kind) {
                    let status = credential_status(paths, config, id)
                        .unwrap_or_else(|_| json!({"provider": id, "status": "unavailable"}));
                    statuses.push(status);
                }
            }
            report(json!({"credentials": statuses}))
        }
        Auth::Status {
            provider: Some(provider),
            account,
        } if provider == "chatgpt" => chatgpt_auth::status(account.as_deref().unwrap_or("default")),
        Auth::Status {
            provider: Some(provider),
            account: None,
        } => report(credential_status(paths, config, &provider)?),
        Auth::Status { .. } => Err(Failure::invalid_arguments(
            "The --account flag applies to ChatGPT sign-in.",
        )),
        Auth::SetKey { provider } => {
            let id = routing::credential_id(paths, config, &provider)?;
            if non_interactive || !io::stdin().is_terminal() || !io::stderr().is_terminal() {
                return Err(Failure::invalid_arguments(
                    "Setting an API key requires an interactive terminal.",
                ));
            }
            let key = rpassword::prompt_password("API key (hidden) ")
                .map_err(|_| Failure::new(8, "io_error", "Could not read the API key."))?;
            credentials::put(&id, key)?;
            Ok(Response::new(
                json!({"provider": provider, "stored": true}),
                "API key stored in the OS credential store.",
            ))
        }
        Auth::Logout { provider, account } if provider == "chatgpt" => {
            chatgpt_auth::logout(account.as_deref().unwrap_or("default"))
        }
        Auth::Logout {
            account: Some(_), ..
        } => Err(Failure::invalid_arguments(
            "The --account flag applies to ChatGPT sign-in.",
        )),
        Auth::Logout { provider, .. } | Auth::RemoveKey { provider } => {
            let id = routing::credential_id(paths, config, &provider)?;
            credentials::remove(&id)?;
            Ok(Response::new(
                json!({"provider": provider, "stored": false}),
                "API key removed from the OS credential store.",
            ))
        }
        Auth::Login {
            account, consent, ..
        } => chatgpt_auth::login(&account, consent, non_interactive),
        Auth::Test { account, model, .. } => {
            if config.security.approval == ApprovalPolicy::Never
                || config.execution.profile == Profile::LocalOnly
                || config.budget.max_model_calls == 0
            {
                return Err(Failure::new(
                    4,
                    "policy_denied",
                    "The current policy disallows the ChatGPT test request.",
                ));
            }
            chatgpt_auth::verify(
                &account,
                model.as_deref(),
                config.budget.max_wall_time_seconds,
            )
        }
    }
}

fn credential_status(
    paths: &ProjectPaths,
    config: &Config,
    provider: &str,
) -> Result<Value, Failure> {
    let id = routing::credential_id(paths, config, provider)?;
    let stored = credentials::configured(&id)?;
    Ok(json!({"provider": provider, "status": if stored { "stored" } else { "missing" }}))
}

pub fn providers(
    command: Providers,
    paths: &ProjectPaths,
    config: &Config,
) -> Result<Response, Failure> {
    match command {
        Providers::List => report(
            json!({"providers": config.providers.iter().map(|(id, provider)| {
            json!({"id": id, "type": provider.kind, "endpoint": provider.endpoint, "status": "unchecked"})
        }).collect::<Vec<_>>() }),
        ),
        Providers::Show { provider_id } => {
            let provider = config.providers.get(&provider_id).ok_or_else(|| {
                Failure::new(3, "provider_unavailable", "The provider is not configured.")
            })?;
            report(json!({"id": provider_id, "configuration": provider, "status": "unchecked"}))
        }
        Providers::Add {
            provider,
            id,
            auth,
            endpoint,
            image,
            scope,
        } => {
            let kind = match provider.as_str() {
                "ollama" if auth.is_none() => "ollama",
                "ollama-isolated" if auth.is_none() && !matches!(scope, SharedScope::Project) => {
                    "ollama-isolated"
                }
                "ollama-isolated" => {
                    return Err(Failure::invalid_arguments(
                        "Register isolated Ollama in user scope without authentication.",
                    ));
                }
                "openai" | "openai-api" if !matches!(scope, SharedScope::Project) => "openai-api",
                "anthropic" | "anthropic-api" if !matches!(scope, SharedScope::Project) => {
                    "anthropic-api"
                }
                "openai" | "openai-api" | "anthropic" | "anthropic-api" => {
                    return Err(Failure::invalid_arguments(
                        "Register API providers in user scope.",
                    ));
                }
                "ollama" => {
                    return Err(Failure::invalid_arguments(
                        "Ollama uses an unauthenticated endpoint.",
                    ));
                }
                "claude-code" => {
                    return Err(Failure::new(
                        8,
                        "feature_disabled",
                        "Claude Code delegation is conditional on product eligibility and validated tool permissions. Use 'anthropic' for direct API inference.",
                    ));
                }
                _ => {
                    return Err(Failure::new(
                        3,
                        "provider_unavailable",
                        "Use ollama, ollama-isolated, openai, or anthropic.",
                    ));
                }
            };
            let id = id.as_deref().unwrap_or(&provider);
            settings::register(
                paths,
                scope.into(),
                id,
                kind,
                endpoint.as_deref(),
                image.as_deref(),
            )?;
            report(json!({"id": id, "type": kind, "status": "not_ready"}))
        }
        Providers::Remove { provider_id, scope } => {
            settings::unregister(paths, scope.into(), &provider_id)?;
            report(json!({"id": provider_id, "removed": true}))
        }
        Providers::Test {
            provider_id,
            model,
            allow_remote,
        } => {
            if let Some(model) = model {
                model_test(
                    paths,
                    config,
                    &format!("{provider_id}/{model}"),
                    allow_remote,
                )
            } else {
                let count = routing::provider_model_count(paths, config, &provider_id)?;
                report(json!({"id": provider_id, "reachable": true, "models": count}))
            }
        }
    }
}

pub fn models(command: Models, paths: &ProjectPaths, config: &Config) -> Result<Response, Failure> {
    match command {
        Models::List {
            provider: Some(provider),
            capability,
        } => report(
            json!({"models": routing::discovered_models(paths, config, &provider, capability.as_deref())?}),
        ),
        Models::List {
            provider: None,
            capability,
        } => {
            let mut models = Vec::new();
            let mut unavailable = Vec::new();
            for provider in config.providers.keys() {
                match routing::discovered_models(paths, config, provider, capability.as_deref()) {
                    Ok(catalog) => models.extend(catalog),
                    Err(error) => {
                        unavailable.push(json!({"provider": provider, "code": error.code}))
                    }
                }
            }
            report(json!({"models": models, "unavailable": unavailable}))
        }
        Models::Show { model } => report(json_value(routing::show_model(paths, config, &model)?)?),
        Models::Test {
            model,
            task,
            allow_remote,
        } => {
            if !matches!(task.as_deref(), None | Some("smoke")) {
                return Err(Failure::invalid_arguments(
                    "The available model fixture is 'smoke'.",
                ));
            }
            model_test(paths, config, &model, allow_remote)
        }
    }
}

fn model_test(
    paths: &ProjectPaths,
    config: &Config,
    model: &str,
    allow_remote: bool,
) -> Result<Response, Failure> {
    if !is_model_ref(model) {
        return Err(Failure::invalid_arguments(
            "Use a provider-qualified model ID.",
        ));
    }
    let mut config = config.clone();
    if config.execution.profile != Profile::LocalOnly {
        config.execution.profile = Profile::Manual;
    }
    config.slots.worker.model = model.to_owned();
    config.slots.worker.fallback.clear();
    let result = execution::run(
        paths,
        &config,
        RunRequest {
            goal: "Write a one-point report about the value of keeping clear project notes.",
            input: None,
            output: None,
            budget_usd: None,
            route: RouteOptions {
                allow_remote,
                ..RouteOptions::default()
            },
            source_summary: false,
            verify_with: None,
            reuse: false,
            chatgpt_preview: None,
            auto_route: false,
        },
        |_| {},
    )?;
    report_response(result)
}

pub fn slots(command: Slots, paths: &ProjectPaths, config: &Config) -> Result<Response, Failure> {
    match command {
        Slots::List => report(json!({"slots": config.slots})),
        Slots::Set {
            position,
            model,
            fallback,
            scope,
        } => {
            let position = Slot::from(position);
            settings::bind(paths, scope.into(), position, &model, &fallback)?;
            report(json!({"position": position, "model": model, "fallback": fallback}))
        }
        Slots::Reset { position, scope } => {
            let positions = match position {
                ResetPosition::All => Slot::ALL.to_vec(),
                ResetPosition::Architect => vec![Slot::Architect],
                ResetPosition::Executor => vec![Slot::Executor],
                ResetPosition::Worker => vec![Slot::Worker],
                ResetPosition::Scout => vec![Slot::Scout],
            };
            settings::reset(paths, scope.into(), &positions)?;
            report(json!({"reset": positions}))
        }
        Slots::Test {
            position: Some(position),
            allow_remote,
        } => {
            let position = Slot::from(position);
            let model = routing::test_position(
                paths,
                config,
                RouteOptions {
                    position,
                    allow_remote,
                    approval: None,
                },
            )?;
            report(json!({"position": position, "eligible_model": model}))
        }
        Slots::Test {
            position: None,
            allow_remote,
        } => {
            let results: Vec<_> = Slot::ALL
                .into_iter()
                .map(|position| {
                    match routing::test_position(
                        paths,
                        config,
                        RouteOptions {
                            position,
                            allow_remote,
                            approval: None,
                        },
                    ) {
                        Ok(model) => json!({"position": position, "eligible_model": model}),
                        Err(error) => json!({"position": position, "error": error.code}),
                    }
                })
                .collect();
            report(json!({"slots": results}))
        }
    }
}

pub fn profiles(
    command: Profiles,
    paths: &ProjectPaths,
    config: &Config,
) -> Result<Response, Failure> {
    match command {
        Profiles::List => {
            let profiles = [
                Profile::Balanced,
                Profile::Economy,
                Profile::Performance,
                Profile::LocalOnly,
                Profile::Manual,
            ];
            report(json!({"active": config.execution.profile, "profiles": profiles}))
        }
        Profiles::Show { profile } => {
            let policy = match profile {
                Profile::Balanced => {
                    "Prefer low-cost eligible models and break ties by known context capacity."
                }
                Profile::Economy => "Prefer local and lower-cost eligible models.",
                Profile::Performance => {
                    "Prefer larger known context windows, then lower estimated cost."
                }
                Profile::LocalOnly => {
                    "Deny remote requests and require isolated local inference or a deterministic tool."
                }
                Profile::Manual => "Require an explicit slot binding and disable fallback.",
            };
            Ok(Response::new(
                json!({"profile": profile, "policy": policy}),
                policy,
            ))
        }
        Profiles::Use { profile, scope } => {
            settings::use_profile(paths, scope.into(), profile)?;
            report(json!({"selected": profile}))
        }
    }
}

pub fn effort(
    command: EffortCommand,
    paths: &ProjectPaths,
    config: &Config,
) -> Result<Response, Failure> {
    let effort = match command {
        EffortCommand::Show => config.execution.effort,
        EffortCommand::Set { level, scope } => {
            settings::set_effort(paths, scope.into(), level)?;
            level
        }
    };
    if effort == iroute_core::Effort::Auto {
        // `auto` has no limit of its own: each task picks a level.
        let limit = routing::effort_output_limit;
        return report(json!({
            "effort": effort,
            "max_output_tokens": null,
            "follows_task": {
                "low": limit(iroute_core::Effort::Low),
                "medium": limit(iroute_core::Effort::Medium),
                "high": limit(iroute_core::Effort::High),
                "max": limit(iroute_core::Effort::Max),
            },
        }));
    }
    report(json!({"effort": effort, "max_output_tokens": routing::effort_output_limit(effort)}))
}

pub fn tools(command: Tools) -> Result<Response, Failure> {
    let tool = json!({"id": "source-summary", "description": "Count input lines and bytes and verify a source excerpt.", "model_calls": 0});
    let cargo = json!({"id": "cargo-test", "description": "Build and test a Git-tracked Rust snapshot in a local Docker container.", "model_calls": 0, "requires_approval": true});
    match command {
        Tools::List => report(json!({"tools": [tool, cargo]})),
        Tools::Show { tool_id } if tool_id == "source-summary" => report(tool),
        Tools::Show { tool_id } if tool_id == "cargo-test" => report(cargo),
        Tools::Test {
            tool_id,
            image: None,
            ..
        } if tool_id == "source-summary" => {
            report(json!({"tool": tool, "dry_run": true, "valid": true}))
        }
        _ => Err(Failure::invalid_arguments("The tool is not registered.")),
    }
}

fn report(data: Value) -> Result<Response, Failure> {
    let text = serde_json::to_string_pretty(&data)
        .map_err(|_| Failure::internal("Could not render the response."))?;
    Ok(Response::new(data, text))
}
